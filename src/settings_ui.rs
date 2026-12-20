//! Full-screen Ratatui settings editor.
//!
//! The editor owns only presentation and draft manipulation. The coordinator
//! handles the event loop, loading, persistence and external screens through
//! the returned [`Action`]. In demo mode saves are simulated locally and
//! external operations are blocked; dirty drafts also block external screens.

use crate::{
    dashboard::theme::{Theme, is_action_key},
    learning::Setting,
    prevention::Mode as PreventionMode,
    settings::{Snapshot, Values},
};
use crossterm::event::{KeyCode, KeyEvent, KeyModifiers};
use ratatui::{
    Frame,
    layout::{Alignment, Constraint, Layout, Rect},
    style::Style,
    text::{Line, Span},
    widgets::{Block, BorderType, Borders, Paragraph, Wrap},
};

const ROWS: [Row; 10] = [
    Row::Mode,
    Row::MaxActive,
    Row::CpuHigh,
    Row::CpuLow,
    Row::Backfill,
    Row::Bypasses,
    Row::Learning,
    Row::Prevention,
    Row::Integrations,
    Row::Updates,
];

/// Result of a key press for the coordinator to handle.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Action {
    None,
    Close,
    Save,
    Reload,
    Integrations,
    Updates,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Row {
    Mode,
    MaxActive,
    CpuHigh,
    CpuLow,
    Backfill,
    Bypasses,
    Learning,
    Prevention,
    Integrations,
    Updates,
}

impl Row {
    fn title(self) -> &'static str {
        match self {
            Row::Mode => "Mode",
            Row::MaxActive => "Max active",
            Row::CpuHigh => "CPU high",
            Row::CpuLow => "CPU low",
            Row::Backfill => "Backfill",
            Row::Bypasses => "Bypasses",
            Row::Learning => "Learning",
            Row::Prevention => "Prevention",
            Row::Integrations => "Integrations",
            Row::Updates => "Automatic updates",
        }
    }

    fn description(self) -> &'static str {
        match self {
            Row::Mode => {
                "Serial admits one job at a time. Adaptive admits up to eight jobs with CPU-gated backfill."
            }
            Row::MaxActive => {
                "Concurrent jobs allowed in Adaptive mode. Fixed at 1 while Serial is selected."
            }
            Row::CpuHigh => {
                "CPU utilisation that closes the admission gate. Must stay above CPU low."
            }
            Row::CpuLow => "Recovery requires three calm seconds at or below this threshold.",
            Row::Backfill => {
                "Largest waiting request allowed to pass a memory-blocked job, in MiB."
            }
            Row::Bypasses => "Maximum passes per waiting job. Zero disables backfill.",
            Row::Learning => {
                "Observe records peaks. Apply only raises reservations. Reduce permits guarded project reductions."
            }
            Row::Prevention => {
                "Observe never holds grants. Guard pauses grants for confirmed external builds or sustained pressure and cools repeated failures."
            }
            Row::Integrations => {
                "Review coverage and open setup. Requires a clean draft and live mode."
            }
            Row::Updates => {
                "Configure automatic update checks. Requires a clean draft and live mode."
            }
        }
    }

    fn detail_hint(self) -> &'static str {
        match self {
            Row::Mode => "Adaptive defaults to max 2.",
            Row::MaxActive => "Range 2–8 · Enter cycles · ←/→ adjust.",
            Row::CpuHigh => "Range low+5 – 100% · step 5%.",
            Row::CpuLow => "Range 0 – high-5% · step 5%.",
            Row::Backfill => "Range 0–4096 MiB · step 64 MiB.",
            Row::Bypasses => "Range 0–8 · Enter cycles forward.",
            Row::Learning => "Off → Observe → Apply → Reduce.",
            Row::Prevention => "Enter or ←/→ toggles Observe ↔ Guard.",
            Row::Integrations => "Blocked in DEMO or while unsaved changes exist.",
            Row::Updates => "Blocked in DEMO or while unsaved changes exist.",
        }
    }
}

#[derive(Clone, Debug)]
struct Notice {
    text: String,
    error: bool,
}

/// Interactive settings editor for the coordinator-owned settings snapshot.
pub(crate) struct Editor {
    pub original: Snapshot,
    pub draft: Values,
    demo: bool,
    color: bool,
    selected: usize,
    confirming: bool,
    notice: Option<Notice>,
}

impl Editor {
    pub fn new(snapshot: Snapshot, demo: bool, color: bool) -> Self {
        Self {
            draft: snapshot.values.clone(),
            original: snapshot,
            demo,
            color,
            selected: 0,
            confirming: false,
            notice: None,
        }
    }

    pub fn render(&mut self, frame: &mut Frame) {
        let area = frame.area();
        if area.width == 0 || area.height == 0 {
            return;
        }
        let theme = Theme::new(self.color);
        frame.render_widget(Block::default().style(theme.backdrop()), area);
        let (pad_x, pad_y) = if area.width >= 40 && area.height >= 12 {
            (1u16, 1u16)
        } else {
            (0u16, 0u16)
        };
        let outer = Rect {
            x: area.x.saturating_add(pad_x),
            y: area.y.saturating_add(pad_y),
            width: area.width.saturating_sub(pad_x.saturating_mul(2)),
            height: area.height.saturating_sub(pad_y.saturating_mul(2)),
        };
        if outer.width == 0 || outer.height == 0 {
            return;
        }
        let header_h = outer.height.min(2);
        let bottom_h = outer.height.saturating_sub(header_h).min(4);
        let body_h = outer
            .height
            .saturating_sub(header_h)
            .saturating_sub(bottom_h);
        let chunks = Layout::vertical([
            Constraint::Length(header_h),
            Constraint::Length(body_h),
            Constraint::Length(bottom_h),
        ])
        .split(outer);
        self.render_header(frame, chunks[0], theme);
        if chunks[1].height > 0 {
            self.render_body(frame, chunks[1], theme);
        }
        if chunks[2].height > 0 {
            self.render_bottom(frame, chunks[2], theme);
        }
    }

    pub fn key(&mut self, key: KeyEvent) -> Action {
        if !is_action_key(&key) {
            return Action::None;
        }
        if key.code == KeyCode::Char('c') && key.modifiers.contains(KeyModifiers::CONTROL) {
            return Action::Close;
        }
        if self.confirming {
            return match key.code {
                KeyCode::Enter => {
                    self.confirming = false;
                    if self.demo {
                        self.original.values = self.draft.clone();
                        self.notice = Some(Notice {
                            text: "DEMO · Save simulated; no settings were written.".into(),
                            error: false,
                        });
                        Action::None
                    } else {
                        self.notice = Some(Notice {
                            text: "Saving settings…".into(),
                            error: false,
                        });
                        Action::Save
                    }
                }
                KeyCode::Esc => {
                    self.confirming = false;
                    self.notice = Some(Notice {
                        text: "Save cancelled — still editing.".into(),
                        error: false,
                    });
                    Action::None
                }
                _ => Action::None,
            };
        }
        match key.code {
            KeyCode::Esc => Action::Close,
            KeyCode::Char('S') => self.request_save(),
            KeyCode::Char('r') | KeyCode::Char('R') => {
                self.notice = Some(Notice {
                    text: "Reloading settings…".into(),
                    error: false,
                });
                Action::Reload
            }
            KeyCode::Up => {
                self.move_selection(-1);
                Action::None
            }
            KeyCode::Down => {
                self.move_selection(1);
                Action::None
            }
            KeyCode::Left => {
                self.adjust(-1, false);
                Action::None
            }
            KeyCode::Right => {
                self.adjust(1, false);
                Action::None
            }
            KeyCode::Enter => self.activate(),
            _ => Action::None,
        }
    }

    pub fn message(&mut self, text: String, error: bool) {
        self.notice = Some(Notice { text, error });
    }

    fn selected_row(&self) -> Row {
        ROWS[self.selected.min(ROWS.len() - 1)]
    }

    fn dirty(&self) -> bool {
        self.draft != self.original.values
    }

    fn changed_count(&self) -> usize {
        ROWS.iter()
            .filter(|&&row| Self::value(&self.original.values, row) != self.row_value(row))
            .count()
    }

    fn move_selection(&mut self, delta: isize) {
        self.selected = (self.selected as isize + delta).rem_euclid(ROWS.len() as isize) as usize;
    }

    fn adjust(&mut self, dir: i32, cycle: bool) {
        match self.selected_row() {
            Row::Mode => {
                if dir > 0 {
                    self.set_adaptive(true);
                } else if dir < 0 {
                    self.set_adaptive(false);
                }
            }
            Row::MaxActive => self.step_max_active(dir, cycle),
            Row::CpuHigh => self.step_cpu_high(dir, cycle),
            Row::CpuLow => self.step_cpu_low(dir, cycle),
            Row::Backfill => self.step_backfill(dir, cycle),
            Row::Bypasses => self.step_bypasses(dir, cycle),
            Row::Learning => self.cycle_learning(dir),
            Row::Prevention => {
                if dir != 0 {
                    self.toggle_prevention();
                }
            }
            Row::Integrations | Row::Updates => {}
        }
    }

    fn activate(&mut self) -> Action {
        match self.selected_row() {
            Row::Mode => {
                let next = !self.draft.policy.adaptive;
                self.set_adaptive(next);
                Action::None
            }
            Row::MaxActive => {
                self.step_max_active(1, true);
                Action::None
            }
            Row::CpuHigh => {
                self.step_cpu_high(1, true);
                Action::None
            }
            Row::CpuLow => {
                self.step_cpu_low(1, true);
                Action::None
            }
            Row::Backfill => {
                self.step_backfill(1, true);
                Action::None
            }
            Row::Bypasses => {
                self.step_bypasses(1, true);
                Action::None
            }
            Row::Learning => {
                self.cycle_learning(1);
                Action::None
            }
            Row::Prevention => {
                self.toggle_prevention();
                Action::None
            }
            Row::Integrations => self.external(Action::Integrations, "Integrations"),
            Row::Updates => self.external(Action::Updates, "automatic updates"),
        }
    }

    fn request_save(&mut self) -> Action {
        match self.draft.policy.validate() {
            Ok(()) => {
                self.notice = None;
                self.confirming = true;
                Action::None
            }
            Err(error) => {
                self.confirming = false;
                self.notice = Some(Notice {
                    text: format!("Cannot save — {error}"),
                    error: true,
                });
                Action::None
            }
        }
    }

    fn external(&mut self, action: Action, label: &str) -> Action {
        if self.demo {
            self.notice = Some(Notice {
                text: format!("DEMO · {label} unavailable while saves are simulated."),
                error: true,
            });
            return Action::None;
        }
        if self.dirty() {
            self.notice = Some(Notice {
                text: format!(
                    "Unsaved changes — press S to review and save or Esc to discard before opening {label}."
                ),
                error: true,
            });
            return Action::None;
        }
        self.notice = None;
        action
    }

    fn set_adaptive(&mut self, adaptive: bool) {
        if self.draft.policy.adaptive == adaptive {
            return;
        }
        self.draft.policy.adaptive = adaptive;
        if adaptive {
            if !(2..=8).contains(&self.draft.policy.max_active) {
                self.draft.policy.max_active = 2;
            }
        } else {
            self.draft.policy.max_active = 1;
        }
        self.notice = None;
    }

    fn step_max_active(&mut self, dir: i32, cycle: bool) {
        if !self.draft.policy.adaptive {
            self.notice = Some(Notice {
                text: "Max active is fixed at 1 in Serial mode — switch Mode to Adaptive first."
                    .into(),
                error: false,
            });
            return;
        }
        let current = self.draft.policy.max_active.clamp(2, 8);
        let next = if cycle {
            if dir >= 0 {
                if current >= 8 { 2 } else { current + 1 }
            } else if current <= 2 {
                8
            } else {
                current - 1
            }
        } else {
            (current as i32 + dir).clamp(2, 8) as usize
        };
        self.draft.policy.max_active = next;
        self.notice = None;
    }

    fn step_cpu_high(&mut self, dir: i32, cycle: bool) {
        let low = self.draft.policy.cpu_low.min(100);
        let min = ((low / 5) * 5 + 5).clamp(5, 100);
        let current = self.draft.policy.cpu_high.clamp(min, 100);
        let next = if dir > 0 {
            if cycle && current >= 100 {
                min
            } else {
                (current + 5).min(100)
            }
        } else if dir < 0 {
            if cycle && current <= min {
                100
            } else {
                current.saturating_sub(5).max(min)
            }
        } else {
            current
        };
        self.draft.policy.cpu_high = next;
        self.notice = None;
    }

    fn step_cpu_low(&mut self, dir: i32, cycle: bool) {
        let high = self.draft.policy.cpu_high.min(100);
        let max = if high == 0 {
            0
        } else {
            (((high - 1) / 5) * 5).min(95)
        };
        let current = self.draft.policy.cpu_low.min(max);
        let next = if dir > 0 {
            if cycle && current >= max {
                0
            } else {
                (current + 5).min(max)
            }
        } else if dir < 0 {
            if cycle && current == 0 {
                max
            } else {
                current.saturating_sub(5)
            }
        } else {
            current
        };
        self.draft.policy.cpu_low = next;
        self.notice = None;
    }

    fn step_backfill(&mut self, dir: i32, cycle: bool) {
        let max = crate::adaptive::MAX_BACKFILL_MIB;
        let current = self.draft.policy.backfill_mib.min(max);
        let next = if dir > 0 {
            if cycle && current >= max {
                0
            } else {
                (current + 64).min(max)
            }
        } else if dir < 0 {
            if cycle && current == 0 {
                max
            } else {
                current.saturating_sub(64)
            }
        } else {
            current
        };
        self.draft.policy.backfill_mib = next;
        self.notice = None;
    }

    fn step_bypasses(&mut self, dir: i32, cycle: bool) {
        let current = self.draft.policy.max_bypasses.min(8);
        let next = if dir > 0 {
            if cycle && current >= 8 {
                0
            } else {
                (current + 1).min(8)
            }
        } else if dir < 0 {
            if cycle && current == 0 {
                8
            } else {
                current.saturating_sub(1)
            }
        } else {
            current
        };
        self.draft.policy.max_bypasses = next;
        self.notice = None;
    }

    fn cycle_learning(&mut self, dir: i32) {
        let order = [
            Setting::Off,
            Setting::Observe,
            Setting::Apply,
            Setting::Reduce,
        ];
        let index = order
            .iter()
            .position(|setting| *setting == self.draft.learning)
            .unwrap_or(1);
        let delta = if dir >= 0 { 1 } else { -1 };
        let next = (index as i32 + delta).rem_euclid(order.len() as i32) as usize;
        self.draft.learning = order[next];
        self.notice = None;
    }

    fn toggle_prevention(&mut self) {
        self.draft.prevention = match self.draft.prevention {
            PreventionMode::Observe => PreventionMode::Guard,
            PreventionMode::Guard => PreventionMode::Observe,
        };
        self.notice = None;
    }

    fn row_value(&self, row: Row) -> String {
        Self::value(&self.draft, row)
    }
    fn value(v: &Values, row: Row) -> String {
        match row {
            Row::Mode => {
                if v.policy.adaptive {
                    "Adaptive".into()
                } else {
                    "Serial".into()
                }
            }
            Row::MaxActive => {
                if v.policy.adaptive {
                    format!("{}", v.policy.max_active)
                } else {
                    "1 (serial)".into()
                }
            }
            Row::CpuHigh => format!("{}%", v.policy.cpu_high),
            Row::CpuLow => format!("{}%", v.policy.cpu_low),
            Row::Backfill => format!("{} MiB", v.policy.backfill_mib),
            Row::Bypasses => format!("{}", v.policy.max_bypasses),
            Row::Learning => match v.learning {
                Setting::Off => "Off".into(),
                Setting::Observe => "Observe".into(),
                Setting::Apply => "Apply".into(),
                Setting::Reduce => "Reduce".into(),
            },
            Row::Prevention => match v.prevention {
                PreventionMode::Observe => "Observe".into(),
                PreventionMode::Guard => "Guard".into(),
            },
            Row::Integrations | Row::Updates => "Open  →".into(),
        }
    }

    fn context_hint(&self) -> String {
        match self.selected_row() {
            Row::Mode => {
                "Mode: Enter or ←/→ switches Serial ↔ Adaptive (Adaptive starts at max 2).".into()
            }
            Row::MaxActive => {
                if self.draft.policy.adaptive {
                    "Max active: ←/→ adjusts 2–8; Enter cycles forward.".into()
                } else {
                    "Max active: fixed at 1 in Serial mode — switch Mode to Adaptive to adjust."
                        .into()
                }
            }
            Row::CpuHigh => {
                "CPU high: ←/→ adjusts by 5%; must stay above CPU low and ≤ 100%.".into()
            }
            Row::CpuLow => "CPU low: ←/→ adjusts by 5%; must stay below CPU high and ≥ 0%.".into(),
            Row::Backfill => {
                "Backfill: ←/→ adjusts by 64 MiB (0–4096); Enter cycles from the top.".into()
            }
            Row::Bypasses => "Bypasses: ←/→ adjusts 0–8; Enter cycles forward.".into(),
            Row::Learning => "Learning: Enter or ←/→ cycles Off → Observe → Apply → Reduce.".into(),
            Row::Prevention => {
                "Observe never holds grants. Guard can pause new work and cool retries.".into()
            }
            Row::Integrations => {
                if self.demo {
                    "Blocked: integrations unavailable in DEMO mode (simulated saves only).".into()
                } else if self.dirty() {
                    "Blocked: save or discard unsaved changes before opening Integrations.".into()
                } else {
                    "Integrations: Enter opens the external integrations manager.".into()
                }
            }
            Row::Updates => {
                if self.demo {
                    "Blocked: automatic updates unavailable in DEMO mode (simulated saves only)."
                        .into()
                } else if self.dirty() {
                    "Blocked: save or discard unsaved changes before opening automatic updates."
                        .into()
                } else {
                    "Automatic updates: Enter opens update preferences.".into()
                }
            }
        }
    }

    fn render_header(&self, frame: &mut Frame, area: Rect, theme: Theme) {
        if area.height == 0 {
            return;
        }
        let row1 = Rect {
            x: area.x,
            y: area.y,
            width: area.width,
            height: 1,
        };
        let left1 = vec![
            Span::styled("▂▄▆█", theme.mint_bold()),
            Span::styled("  ", theme.muted()),
            Span::styled(crate::brand::NAME, theme.cyan_bold()),
            Span::styled("  ·  ", theme.muted()),
            Span::styled("Settings", theme.text_bold()),
        ];
        let mut right1: Vec<Span<'static>> = vec![
            Span::styled(
                format!("{} active", self.original.active),
                if self.original.active > 0 {
                    theme.mint()
                } else {
                    theme.muted()
                },
            ),
            Span::styled(" · ", theme.muted()),
        ];
        if self.original.draining {
            right1.push(Span::styled("draining", theme.amber_bold()));
        } else {
            right1.push(Span::styled("accepting", theme.mint()));
        }
        right1.push(Span::styled("  ", theme.muted()));
        if self.dirty() {
            right1.push(Span::styled("● unsaved", theme.amber_bold()));
        } else {
            right1.push(Span::styled("✓ saved", theme.mint_bold()));
        }
        if self.demo {
            right1.push(Span::raw("  "));
            right1.push(Span::styled(" DEMO ", theme.badge()));
        }
        render_left_right(frame, row1, left1, right1);
        if area.height >= 2 {
            let row2 = Rect {
                x: area.x,
                y: area.y + 1,
                width: area.width,
                height: 1,
            };
            let left2 = vec![
                Span::styled(
                    format!(
                        "host {}",
                        clean(&self.original.host)
                            .chars()
                            .take(8)
                            .collect::<String>()
                    ),
                    theme.text(),
                ),
                Span::styled(" · rev ", theme.muted()),
                Span::styled(
                    clean(&self.original.revision)
                        .chars()
                        .take(8)
                        .collect::<String>(),
                    theme.cyan(),
                ),
            ];
            let right2 = vec![
                Span::styled("Memory margin ", theme.muted()),
                Span::styled(human_bytes(self.original.margin_bytes), theme.mint_bold()),
                Span::styled(" · immutable", theme.muted()),
            ];
            render_left_right(frame, row2, left2, right2);
        }
    }

    fn render_body(&self, frame: &mut Frame, area: Rect, theme: Theme) {
        if area.width >= 100 {
            let sidebar_w = ((area.width as u32 * 36 / 100) as u16).clamp(30, 46);
            let gap = if area.width >= 112 { 1 } else { 0 };
            let main_w = area.width.saturating_sub(sidebar_w + gap);
            let main_area = Rect {
                x: area.x,
                y: area.y,
                width: main_w,
                height: area.height,
            };
            let side_area = Rect {
                x: area.x + main_w + gap,
                y: area.y,
                width: sidebar_w.min(area.width.saturating_sub(main_w + gap)),
                height: area.height,
            };
            self.render_list(frame, main_area, theme);
            if side_area.width > 0 {
                self.render_sidebar(frame, side_area, theme);
            }
        } else {
            self.render_list(frame, area, theme);
        }
    }

    fn render_list(&self, frame: &mut Frame, area: Rect, theme: Theme) {
        if area.width < 2 || area.height < 2 {
            return;
        }
        let block = panel_block(" Settings ", theme.cyan_bold(), theme.border(), theme);
        let inner = block.inner(area);
        frame.render_widget(block, area);
        if inner.width == 0 || inner.height == 0 {
            return;
        }
        let width = inner.width;
        let selected = self.selected_row();
        let mut lines: Vec<Line<'static>> = Vec::new();
        let mut selected_line = 0usize;
        let roomy = inner.height >= 15;
        if inner.height >= 17 {
            lines.push(Line::from(""));
        }
        let sections: [(&str, &[Row]); 3] = [
            ("ADMISSION", &ROWS[0..6]),
            ("LEARNING & PREVENTION", &ROWS[6..8]),
            ("OPERATIONS", &ROWS[8..10]),
        ];
        for (index, (heading, rows)) in sections.iter().enumerate() {
            if index > 0 && roomy {
                lines.push(Line::from(""));
            }
            lines.push(Line::from(vec![Span::styled(
                format!("  {heading}"),
                theme.cyan_bold(),
            )]));
            for &row in *rows {
                if row == selected {
                    selected_line = lines.len();
                }
                let mut value = self.row_value(row);
                let before = Self::value(&self.original.values, row);
                if value != before {
                    value = if self.confirming {
                        format!("{before}  →  {value}")
                    } else {
                        format!("● {value}")
                    };
                }
                let enabled = row != Row::MaxActive || self.draft.policy.adaptive;
                lines.push(list_row(
                    theme,
                    row.title(),
                    &value,
                    row == selected,
                    enabled,
                    width,
                ));
            }
        }
        let inner_h = inner.height as usize;
        let total = lines.len();
        let mut scroll = 0usize;
        if inner_h > 0 && total > inner_h {
            if selected_line >= inner_h {
                scroll = selected_line + 1 - inner_h;
            }
            let max_scroll = total - inner_h;
            if scroll > max_scroll {
                scroll = max_scroll;
            }
        }
        let paragraph = Paragraph::new(lines).scroll((scroll as u16, 0));
        frame.render_widget(paragraph, inner);
    }

    fn render_sidebar(&self, frame: &mut Frame, area: Rect, theme: Theme) {
        if area.width < 16 || area.height < 3 {
            return;
        }
        let runtime_h = if area.height >= 13 { 6 } else { 0 };
        let chunks =
            Layout::vertical([Constraint::Min(0), Constraint::Length(runtime_h)]).split(area);
        self.render_details(frame, chunks[0], theme);
        if runtime_h > 0 {
            self.render_runtime(frame, chunks[1], theme);
        }
    }

    fn render_details(&self, frame: &mut Frame, area: Rect, theme: Theme) {
        let row = self.selected_row();
        let block = sidebar_block("Selected", theme);
        let inner = block.inner(area);
        frame.render_widget(block, area);
        if inner.width == 0 || inner.height == 0 {
            return;
        }
        let lines = vec![
            Line::from(vec![
                Span::styled(row.title(), theme.text_bold()),
                Span::styled("  ·  ", theme.muted()),
                Span::styled(self.row_value(row), theme.cyan_bold()),
            ]),
            Line::from(Span::styled(row.description(), theme.text())),
            Line::from(Span::styled(row.detail_hint(), theme.muted())),
        ];
        frame.render_widget(Paragraph::new(lines).wrap(Wrap { trim: true }), inner);
    }

    fn render_runtime(&self, frame: &mut Frame, area: Rect, theme: Theme) {
        let block = sidebar_block("Runtime", theme);
        let inner = block.inner(area);
        frame.render_widget(block, area);
        let limit = self.draft.policy.max_active;
        let headroom = limit.saturating_sub(self.original.active);
        let note = if self.original.draining {
            "Drain holds all new grants."
        } else if headroom == 0 {
            "Waiting for current jobs to finish."
        } else {
            "Pressure checks still apply."
        };
        let lines = vec![
            Line::from(Span::styled(
                format!("{} active  /  {} proposed", self.original.active, limit),
                theme.mint_bold(),
            )),
            Line::from(Span::styled(note, theme.text())),
            Line::from(Span::styled(
                "Running jobs keep their slots.",
                theme.muted(),
            )),
            Line::from(Span::styled("No restart required.", theme.muted())),
        ];
        frame.render_widget(Paragraph::new(lines), inner);
    }

    fn render_bottom(&self, frame: &mut Frame, area: Rect, theme: Theme) {
        if area.width == 0 || area.height == 0 {
            return;
        }
        if self.confirming {
            self.render_confirm(frame, area, theme);
            return;
        }
        let status_h = area.height.min(2);
        let footer_h = area.height.saturating_sub(status_h);
        let status_area = Rect {
            x: area.x,
            y: area.y,
            width: area.width,
            height: status_h,
        };
        let status = if let Some(notice) = &self.notice {
            let style = if notice.error {
                theme.amber_bold()
            } else {
                theme.mint()
            };
            Line::from(vec![
                Span::styled(if notice.error { " ! " } else { " ✓ " }, style),
                Span::styled(clean(&notice.text), style),
            ])
        } else if let Err(error) = self.draft.policy.validate() {
            Line::from(vec![
                Span::styled(" ! Validation: ", theme.amber_bold()),
                Span::styled(error.to_string(), theme.amber_bold()),
            ])
        } else if self.demo {
            Line::from(Span::styled(
                " DEMO · saves are simulated and external actions are blocked.",
                theme.amber_bold(),
            ))
        } else if self.dirty() {
            Line::from(Span::styled(
                format!(
                    " ● Unsaved changes ({} modified) — S to review, Esc to discard.",
                    self.changed_count()
                ),
                theme.amber_bold(),
            ))
        } else {
            Line::from(Span::styled(" ✓ No unsaved changes", theme.mint()))
        };
        frame.render_widget(
            Paragraph::new(status).wrap(Wrap { trim: true }),
            status_area,
        );
        if footer_h == 0 {
            return;
        }
        let footer_area = Rect {
            x: area.x,
            y: area.y + status_h,
            width: area.width,
            height: footer_h,
        };
        if footer_h >= 2 {
            let hint = Line::from(vec![
                Span::styled(" ", theme.muted()),
                Span::styled(self.context_hint(), theme.muted()),
            ]);
            frame.render_widget(Paragraph::new(vec![hint, key_hints(theme)]), footer_area);
        } else {
            frame.render_widget(Paragraph::new(key_hints(theme)), footer_area);
        }
    }

    fn render_confirm(&self, frame: &mut Frame, area: Rect, theme: Theme) {
        let title = if self.demo {
            " Confirm simulated save "
        } else {
            " Confirm save "
        };
        let block = Block::default()
            .borders(Borders::ALL)
            .border_type(BorderType::Rounded)
            .border_style(theme.amber_bold())
            .style(theme.panel())
            .title(Line::from(Span::styled(title, theme.amber_bold())));
        let inner = block.inner(area);
        frame.render_widget(block, area);
        if inner.width == 0 || inner.height == 0 {
            return;
        }
        let count = self.changed_count();
        let summary = if self.demo {
            if count == 0 {
                "DEMO · Simulate save? No changes are pending; nothing will be written.".to_owned()
            } else {
                format!("DEMO · Simulate save of {count} change(s)? No files will be written.")
            }
        } else if count == 0 {
            "Save current settings? The saved snapshot is unchanged.".to_owned()
        } else {
            "Apply changes now? Running jobs will continue.".to_owned()
        };
        let keys = Line::from(vec![
            Span::styled("Enter", theme.cyan_bold()),
            Span::styled(
                if self.demo {
                    " simulate & continue editing"
                } else {
                    " save & return to editing"
                },
                theme.muted(),
            ),
            Span::styled("    ", theme.muted()),
            Span::styled("Esc", theme.cyan_bold()),
            Span::styled(" cancel", theme.muted()),
        ]);
        let lines = vec![Line::from(Span::styled(summary, theme.text())), keys];
        frame.render_widget(Paragraph::new(lines), inner);
    }
}

fn panel_block<'a>(
    title: &'a str,
    title_style: Style,
    border_style: Style,
    theme: Theme,
) -> Block<'a> {
    Block::default()
        .borders(Borders::ALL)
        .border_type(BorderType::Rounded)
        .border_style(border_style)
        .style(theme.panel())
        .title(Line::from(Span::styled(title, title_style)))
}

fn sidebar_block(title: &'static str, theme: Theme) -> Block<'static> {
    Block::default()
        .borders(Borders::ALL)
        .border_type(BorderType::Rounded)
        .border_style(theme.border())
        .style(theme.panel())
        .title(Line::from(Span::styled(
            format!(" {title} "),
            theme.cyan_bold(),
        )))
}

fn list_row(
    theme: Theme,
    label: &str,
    value: &str,
    selected: bool,
    enabled: bool,
    width: u16,
) -> Line<'static> {
    let marker = if selected { "▸" } else { " " };
    let left = format!("{marker} {label}");
    let right = value.to_owned();
    let used = left.chars().count() + right.chars().count();
    let gap = (width as usize).saturating_sub(used).max(1);
    if selected {
        Line::from(Span::styled(
            format!("{left}{}{right}", " ".repeat(gap)),
            theme.selected(),
        ))
    } else {
        let label_style = if enabled { theme.text() } else { theme.muted() };
        let value_style = if enabled { theme.cyan() } else { theme.muted() };
        Line::from(vec![
            Span::styled(format!("{left}{}", " ".repeat(gap)), label_style),
            Span::styled(right, value_style),
        ])
    }
}

fn render_left_right(
    frame: &mut Frame,
    area: Rect,
    left: Vec<Span<'static>>,
    right: Vec<Span<'static>>,
) {
    if area.height == 0 || area.width == 0 {
        return;
    }
    let row = Rect {
        x: area.x,
        y: area.y,
        width: area.width,
        height: 1,
    };
    let right_w = spans_width(&right).min(row.width);
    let left_w = row.width.saturating_sub(right_w);
    let left_area = Rect {
        width: left_w,
        ..row
    };
    let right_area = Rect {
        x: row.x + left_w,
        width: right_w,
        ..row
    };
    if left_w > 0 {
        frame.render_widget(Paragraph::new(Line::from(left)), left_area);
    }
    if right_w > 0 {
        frame.render_widget(
            Paragraph::new(Line::from(right)).alignment(Alignment::Right),
            right_area,
        );
    }
}

fn spans_width(spans: &[Span<'_>]) -> u16 {
    spans
        .iter()
        .map(|span| span.content.chars().count())
        .sum::<usize>() as u16
}

fn key_hints(theme: Theme) -> Line<'static> {
    let pairs = [
        ("↑↓", "move"),
        ("←→", "adjust"),
        ("Enter", "toggle/open"),
        ("S", "Review"),
        ("r", "reload"),
        ("Esc", "close"),
    ];
    let mut spans = vec![Span::styled(" ", theme.muted())];
    for (index, (key, label)) in pairs.iter().enumerate() {
        if index > 0 {
            spans.push(Span::styled("  ", theme.muted()));
        }
        spans.push(Span::styled(*key, theme.cyan_bold()));
        spans.push(Span::styled(format!(" {label}"), theme.muted()));
    }
    Line::from(spans)
}

fn clean(text: &str) -> String {
    text.chars()
        .map(|character| {
            if character.is_control() {
                ' '
            } else {
                character
            }
        })
        .collect()
}

fn human_bytes(bytes: u64) -> String {
    const KIB: u64 = 1024;
    const MIB: u64 = KIB * 1024;
    const GIB: u64 = MIB * 1024;
    if bytes >= GIB {
        let whole = bytes / GIB;
        let remainder = (bytes % GIB) * 100 / GIB;
        if remainder == 0 {
            format!("{whole}.00 GiB")
        } else {
            format!("{whole}.{remainder:02} GiB")
        }
    } else if bytes >= MIB {
        let whole = bytes / MIB;
        let remainder = (bytes % MIB) * 100 / MIB;
        if remainder == 0 {
            format!("{whole}.00 MiB")
        } else {
            format!("{whole}.{remainder:02} MiB")
        }
    } else if bytes >= KIB {
        format!("{}.{:02} KiB", bytes / KIB, (bytes % KIB) * 100 / KIB)
    } else {
        format!("{bytes} B")
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::settings::{Snapshot, Values};
    use crossterm::event::{KeyCode, KeyEvent, KeyModifiers};
    use ratatui::{Terminal, backend::TestBackend, style::Color};

    fn snapshot() -> Snapshot {
        Snapshot {
            host: "synthetic-host".into(),
            revision: "rev-abc123".into(),
            margin_bytes: 2 * 1024 * 1024 * 1024,
            active: 1,
            draining: false,
            values: Values::default(),
        }
    }

    fn press(editor: &mut Editor, code: KeyCode) -> Action {
        editor.key(KeyEvent::new(code, KeyModifiers::NONE))
    }

    fn render_text(editor: &mut Editor, width: u16, height: u16) -> String {
        let backend = TestBackend::new(width, height);
        let mut terminal = Terminal::new(backend).expect("synthetic test terminal");
        terminal
            .draw(|frame| editor.render(frame))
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

    fn has_color(editor: &mut Editor, width: u16, height: u16) -> bool {
        let backend = TestBackend::new(width, height);
        let mut terminal = Terminal::new(backend).expect("synthetic test terminal");
        terminal
            .draw(|frame| editor.render(frame))
            .expect("synthetic draw");
        let buffer = terminal.backend().buffer();
        for y in 0..height {
            for x in 0..width {
                let cell = &buffer[(x, y)];
                if cell.fg != Color::Reset || cell.bg != Color::Reset {
                    return true;
                }
            }
        }
        false
    }

    #[test]
    fn real_identifiers_leave_a_gap_and_errors_fit() {
        let mut s = snapshot();
        s.host = "abcdef12".repeat(4);
        s.revision = "01234567".repeat(8);
        let mut editor = Editor::new(s, false, true);
        editor.message(
            "Settings changed. Press r to reload before editing.".into(),
            true,
        );
        for (w, h) in [(80, 24), (120, 36)] {
            let frame = render_text(&mut editor, w, h);
            assert!(frame.contains("host abcdef12 · rev 01234567  "), "{frame}");
            assert!(frame.contains("Settings changed. Press r to reload before editing."));
            assert_eq!(frame.matches("Memory margin").count(), 1);
            assert!(!frame.contains("012345670"));
        }
    }

    #[test]
    fn initial_view_shows_title_rows_margin_and_serial_defaults() {
        let mut editor = Editor::new(snapshot(), false, false);
        assert_eq!(editor.selected_row(), Row::Mode);
        assert_eq!(editor.draft, Values::default());
        assert!(!editor.dirty());
        let text = render_text(&mut editor, 80, 24);
        assert!(text.contains("Settings"));
        assert!(text.contains("host syntheti"));
        assert!(text.contains("rev-abc1"));
        assert!(text.contains("Memory margin 2.00 GiB"));
        assert!(text.contains("immutable"));
        assert!(text.contains("ADMISSION"));
        assert!(text.contains("Mode"));
        assert!(text.contains("Serial"));
        assert!(text.contains("Max active"));
        assert!(text.contains("CPU high"));
        assert!(text.contains("85%"));
        assert!(text.contains("CPU low"));
        assert!(text.contains("65%"));
        assert!(text.contains("Backfill"));
        assert!(text.contains("256 MiB"));
        assert!(text.contains("Bypasses"));
        assert!(text.contains("Learning"));
        assert!(text.contains("Observe"));
        assert!(text.contains("Prevention"));
        assert!(text.contains("Integrations"));
        assert!(text.contains("Automatic updates"));
        assert!(text.contains("Enter"));
        assert!(text.contains("Review"));
        assert!(text.contains("Esc"));
        assert!(!text.contains("Confirm save"));
    }

    #[test]
    fn right_left_and_enter_toggle_serial_and_adaptive_default_two() {
        let mut editor = Editor::new(snapshot(), false, false);
        assert_eq!(press(&mut editor, KeyCode::Right), Action::None);
        assert!(editor.draft.policy.adaptive);
        assert_eq!(editor.draft.policy.max_active, 2);
        assert!(editor.dirty());

        assert_eq!(press(&mut editor, KeyCode::Enter), Action::None);
        assert!(!editor.draft.policy.adaptive);
        assert_eq!(editor.draft.policy.max_active, 1);
        assert!(!editor.dirty());

        assert_eq!(press(&mut editor, KeyCode::Enter), Action::None);
        assert!(editor.draft.policy.adaptive);
        assert_eq!(editor.draft.policy.max_active, 2);

        assert_eq!(press(&mut editor, KeyCode::Left), Action::None);
        assert!(!editor.draft.policy.adaptive);
        assert_eq!(editor.draft.policy.max_active, 1);

        assert_eq!(press(&mut editor, KeyCode::Left), Action::None);
        assert!(!editor.draft.policy.adaptive);
        assert_eq!(editor.draft.policy.max_active, 1);
    }

    #[test]
    fn navigation_and_row_adjustments_follow_bounds_and_cycles() {
        let mut editor = Editor::new(snapshot(), false, false);
        press(&mut editor, KeyCode::Right);
        assert!(editor.draft.policy.adaptive);

        press(&mut editor, KeyCode::Down);
        assert_eq!(editor.selected_row(), Row::MaxActive);
        press(&mut editor, KeyCode::Right);
        assert_eq!(editor.draft.policy.max_active, 3);
        press(&mut editor, KeyCode::Left);
        assert_eq!(editor.draft.policy.max_active, 2);
        press(&mut editor, KeyCode::Left);
        assert_eq!(editor.draft.policy.max_active, 2);
        press(&mut editor, KeyCode::Enter);
        assert_eq!(editor.draft.policy.max_active, 3);

        press(&mut editor, KeyCode::Down);
        assert_eq!(editor.selected_row(), Row::CpuHigh);
        press(&mut editor, KeyCode::Right);
        assert_eq!(editor.draft.policy.cpu_high, 90);
        press(&mut editor, KeyCode::Left);
        assert_eq!(editor.draft.policy.cpu_high, 85);
        press(&mut editor, KeyCode::Enter);
        assert_eq!(editor.draft.policy.cpu_high, 90);

        press(&mut editor, KeyCode::Down);
        assert_eq!(editor.selected_row(), Row::CpuLow);
        press(&mut editor, KeyCode::Left);
        assert_eq!(editor.draft.policy.cpu_low, 60);
        press(&mut editor, KeyCode::Right);
        assert_eq!(editor.draft.policy.cpu_low, 65);
        press(&mut editor, KeyCode::Enter);
        assert_eq!(editor.draft.policy.cpu_low, 70);

        press(&mut editor, KeyCode::Down);
        assert_eq!(editor.selected_row(), Row::Backfill);
        press(&mut editor, KeyCode::Right);
        assert_eq!(editor.draft.policy.backfill_mib, 320);
        press(&mut editor, KeyCode::Left);
        assert_eq!(editor.draft.policy.backfill_mib, 256);
        press(&mut editor, KeyCode::Enter);
        assert_eq!(editor.draft.policy.backfill_mib, 320);

        press(&mut editor, KeyCode::Down);
        assert_eq!(editor.selected_row(), Row::Bypasses);
        press(&mut editor, KeyCode::Right);
        assert_eq!(editor.draft.policy.max_bypasses, 3);
        press(&mut editor, KeyCode::Left);
        assert_eq!(editor.draft.policy.max_bypasses, 2);
        press(&mut editor, KeyCode::Enter);
        assert_eq!(editor.draft.policy.max_bypasses, 3);

        press(&mut editor, KeyCode::Down);
        assert_eq!(editor.selected_row(), Row::Learning);
        assert_eq!(editor.draft.learning, Setting::Observe);
        press(&mut editor, KeyCode::Enter);
        assert_eq!(editor.draft.learning, Setting::Apply);
        press(&mut editor, KeyCode::Enter);
        assert_eq!(editor.draft.learning, Setting::Reduce);
        press(&mut editor, KeyCode::Enter);
        assert_eq!(editor.draft.learning, Setting::Off);
        press(&mut editor, KeyCode::Right);
        assert_eq!(editor.draft.learning, Setting::Observe);
        press(&mut editor, KeyCode::Left);
        assert_eq!(editor.draft.learning, Setting::Off);
        press(&mut editor, KeyCode::Left);
        assert_eq!(editor.draft.learning, Setting::Reduce);

        press(&mut editor, KeyCode::Down);
        assert_eq!(editor.selected_row(), Row::Prevention);
        assert_eq!(editor.draft.prevention, PreventionMode::Observe);
        press(&mut editor, KeyCode::Enter);
        assert_eq!(editor.draft.prevention, PreventionMode::Guard);
        press(&mut editor, KeyCode::Enter);
        assert_eq!(editor.draft.prevention, PreventionMode::Observe);
        press(&mut editor, KeyCode::Right);
        assert_eq!(editor.draft.prevention, PreventionMode::Guard);
        press(&mut editor, KeyCode::Left);
        assert_eq!(editor.draft.prevention, PreventionMode::Observe);

        press(&mut editor, KeyCode::Down);
        assert_eq!(editor.selected_row(), Row::Integrations);
        press(&mut editor, KeyCode::Down);
        assert_eq!(editor.selected_row(), Row::Updates);
        press(&mut editor, KeyCode::Down);
        assert_eq!(editor.selected_row(), Row::Mode);
        press(&mut editor, KeyCode::Up);
        assert_eq!(editor.selected_row(), Row::Updates);
    }

    #[test]
    fn numeric_controls_wrap_on_enter_and_never_leave_valid_bounds() {
        let mut editor = Editor::new(snapshot(), false, false);
        press(&mut editor, KeyCode::Right);
        press(&mut editor, KeyCode::Down);
        for _ in 0..10 {
            press(&mut editor, KeyCode::Right);
        }
        assert_eq!(editor.draft.policy.max_active, 8);
        press(&mut editor, KeyCode::Enter);
        assert_eq!(editor.draft.policy.max_active, 2);

        press(&mut editor, KeyCode::Down);
        press(&mut editor, KeyCode::Down);
        for _ in 0..20 {
            press(&mut editor, KeyCode::Left);
        }
        assert_eq!(editor.draft.policy.cpu_low, 0);
        assert!(editor.draft.policy.cpu_low < editor.draft.policy.cpu_high);
        for _ in 0..30 {
            press(&mut editor, KeyCode::Right);
        }
        assert!(editor.draft.policy.cpu_low < editor.draft.policy.cpu_high);
        assert!(editor.draft.policy.cpu_high <= 100);

        press(&mut editor, KeyCode::Down);
        for _ in 0..70 {
            press(&mut editor, KeyCode::Right);
        }
        assert_eq!(
            editor.draft.policy.backfill_mib,
            crate::adaptive::MAX_BACKFILL_MIB
        );
        press(&mut editor, KeyCode::Enter);
        assert_eq!(editor.draft.policy.backfill_mib, 0);

        press(&mut editor, KeyCode::Down);
        for _ in 0..20 {
            press(&mut editor, KeyCode::Right);
        }
        assert_eq!(editor.draft.policy.max_bypasses, 8);
        press(&mut editor, KeyCode::Enter);
        assert_eq!(editor.draft.policy.max_bypasses, 0);
    }

    #[test]
    fn serial_blocks_max_active_changes_with_a_hint() {
        let mut editor = Editor::new(snapshot(), false, false);
        press(&mut editor, KeyCode::Down);
        assert_eq!(editor.selected_row(), Row::MaxActive);
        assert_eq!(press(&mut editor, KeyCode::Right), Action::None);
        assert_eq!(editor.draft.policy.max_active, 1);
        assert!(!editor.dirty());
        let notice = editor.notice.as_ref().expect("hint notice");
        assert!(!notice.error);
        assert!(notice.text.contains("Serial mode"));
        let text = render_text(&mut editor, 80, 24);
        assert!(text.contains("Serial mode"));
    }

    #[test]
    fn unrelated_save_preserves_fairness_and_limits() {
        let mut s = snapshot();
        let fair = Some(crate::adaptive::Fairness {
            max_passes: 0,
            aging_seconds: 9,
        });
        s.values.policy.fairness = fair;
        let mut editor = Editor::new(s, false, false);
        press(&mut editor, KeyCode::Right);
        press(&mut editor, KeyCode::Down);
        press(&mut editor, KeyCode::Right);
        press(&mut editor, KeyCode::Char('S'));
        assert_eq!(press(&mut editor, KeyCode::Enter), Action::Save);
        assert_eq!(editor.draft.policy.max_active, 3);
        assert_eq!(editor.draft.policy.fairness, fair);
    }
    #[test]
    fn save_validates_shows_confirm_and_enter_returns_to_editing() {
        let mut editor = Editor::new(snapshot(), false, false);
        press(&mut editor, KeyCode::Right);
        assert_eq!(press(&mut editor, KeyCode::Char('S')), Action::None);
        assert!(editor.confirming);
        let text = render_text(&mut editor, 80, 24);
        assert!(text.contains("Confirm"));
        assert!(text.contains("Confirm save"));
        assert!(text.contains("Serial  →  Adaptive"));
        assert!(text.contains("1 (serial)  →  2"));
        assert!(text.contains("enter") || text.contains("Enter"));
        assert_eq!(press(&mut editor, KeyCode::Enter), Action::Save);
        assert!(!editor.confirming);
        assert!(editor.dirty());
        assert_eq!(press(&mut editor, KeyCode::Left), Action::None);
        assert!(!editor.draft.policy.adaptive);
        assert_eq!(editor.selected_row(), Row::Mode);
    }

    #[test]
    fn validation_errors_block_confirmation_and_render() {
        let mut editor = Editor::new(snapshot(), false, false);
        editor.draft.policy.cpu_low = 95;
        editor.draft.policy.cpu_high = 90;
        assert_eq!(press(&mut editor, KeyCode::Char('S')), Action::None);
        assert!(!editor.confirming);
        let notice = editor.notice.as_ref().expect("validation notice");
        assert!(notice.error);
        assert!(notice.text.contains("Cannot save"));
        assert!(notice.text.contains("CPU thresholds"));
        let text = render_text(&mut editor, 80, 24);
        assert!(text.contains("CPU thresholds"));
        assert!(text.contains("low < high"));
        assert!(!text.contains("Confirm save"));
    }

    #[test]
    fn escape_cancels_confirmation_or_closes_discarding_edits() {
        let mut editor = Editor::new(snapshot(), false, false);
        press(&mut editor, KeyCode::Right);
        assert!(editor.dirty());
        press(&mut editor, KeyCode::Char('S'));
        assert!(editor.confirming);
        assert_eq!(press(&mut editor, KeyCode::Esc), Action::None);
        assert!(!editor.confirming);
        assert!(editor.dirty());
        assert!(editor.draft.policy.adaptive);
        let text = render_text(&mut editor, 80, 24);
        assert!(!text.contains("Confirm save"));
        assert!(text.contains("Save cancelled"));
        assert_eq!(press(&mut editor, KeyCode::Esc), Action::Close);
    }

    #[test]
    fn demo_marks_view_simulates_saves_and_blocks_external_operations() {
        let mut editor = Editor::new(snapshot(), true, true);
        let text = render_text(&mut editor, 80, 24);
        assert!(text.contains("DEMO"));
        assert!(text.contains("Settings"));

        for _ in 0..8 {
            press(&mut editor, KeyCode::Down);
        }
        assert_eq!(editor.selected_row(), Row::Integrations);
        assert_eq!(press(&mut editor, KeyCode::Enter), Action::None);
        let notice = editor.notice.as_ref().expect("demo block notice");
        assert!(notice.error);
        assert!(notice.text.contains("DEMO"));
        assert_eq!(editor.draft, editor.original.values);

        press(&mut editor, KeyCode::Down);
        assert_eq!(editor.selected_row(), Row::Updates);
        assert_eq!(press(&mut editor, KeyCode::Enter), Action::None);
        assert!(editor.notice.as_ref().is_some_and(|notice| notice.error));

        press(&mut editor, KeyCode::Down);
        assert_eq!(editor.selected_row(), Row::Mode);
        press(&mut editor, KeyCode::Right);
        assert!(editor.dirty());
        assert!(render_text(&mut editor, 80, 24).contains("unsaved"));

        assert_eq!(press(&mut editor, KeyCode::Char('S')), Action::None);
        assert!(editor.confirming);
        let confirm = render_text(&mut editor, 80, 24);
        assert!(confirm.contains("Confirm"));
        assert!(confirm.contains("DEMO"));
        assert_eq!(press(&mut editor, KeyCode::Enter), Action::None);
        assert!(!editor.confirming);
        assert_eq!(editor.original.values, editor.draft);
        assert!(!editor.dirty());
        let saved = render_text(&mut editor, 80, 24);
        assert!(saved.contains("simulated"));

        for _ in 0..8 {
            press(&mut editor, KeyCode::Down);
        }
        assert_eq!(editor.selected_row(), Row::Integrations);
        assert_eq!(press(&mut editor, KeyCode::Enter), Action::None);
        assert!(editor.notice.as_ref().is_some_and(|notice| notice.error));
    }

    #[test]
    fn dirty_draft_blocks_external_operations_until_coordinator_syncs() {
        let mut editor = Editor::new(snapshot(), false, false);
        for _ in 0..8 {
            press(&mut editor, KeyCode::Down);
        }
        assert_eq!(editor.selected_row(), Row::Integrations);
        assert_eq!(press(&mut editor, KeyCode::Enter), Action::Integrations);
        assert!(editor.notice.is_none());

        press(&mut editor, KeyCode::Down);
        press(&mut editor, KeyCode::Down);
        assert_eq!(editor.selected_row(), Row::Mode);
        press(&mut editor, KeyCode::Right);
        assert!(editor.dirty());
        for _ in 0..8 {
            press(&mut editor, KeyCode::Down);
        }
        assert_eq!(editor.selected_row(), Row::Integrations);
        assert_eq!(press(&mut editor, KeyCode::Enter), Action::None);
        let notice = editor.notice.as_ref().expect("dirty block notice");
        assert!(notice.error);
        assert!(notice.text.contains("Unsaved changes"));
        assert!(notice.text.contains("save"));
        let text = render_text(&mut editor, 80, 24);
        assert!(text.contains("Unsaved changes"));

        press(&mut editor, KeyCode::Down);
        assert_eq!(editor.selected_row(), Row::Updates);
        assert_eq!(press(&mut editor, KeyCode::Enter), Action::None);
        assert!(editor.notice.as_ref().is_some_and(|notice| notice.error));

        press(&mut editor, KeyCode::Char('S'));
        assert_eq!(press(&mut editor, KeyCode::Enter), Action::Save);
        assert!(editor.dirty());
        editor.original.values = editor.draft.clone();
        assert!(!editor.dirty());
        assert_eq!(press(&mut editor, KeyCode::Enter), Action::Updates);
    }

    #[test]
    fn reload_message_and_close_actions() {
        let mut editor = Editor::new(snapshot(), false, true);
        assert_eq!(press(&mut editor, KeyCode::Char('r')), Action::Reload);
        editor.message("Saved to disk".into(), false);
        let text = render_text(&mut editor, 80, 24);
        assert!(text.contains("Saved to disk"));
        assert!(editor.notice.as_ref().is_some_and(|notice| !notice.error));

        editor.message("Disk full".into(), true);
        let text = render_text(&mut editor, 80, 24);
        assert!(text.contains("Disk full"));
        assert!(editor.notice.as_ref().is_some_and(|notice| notice.error));

        assert_eq!(press(&mut editor, KeyCode::Esc), Action::Close);
        assert_eq!(press(&mut editor, KeyCode::Char('S')), Action::None);
        assert!(editor.confirming);
    }

    #[test]
    fn no_color_emits_no_colors_while_themed_mode_uses_palette() {
        let mut plain = Editor::new(snapshot(), false, false);
        let plain_text = render_text(&mut plain, 80, 24);
        assert!(plain_text.contains("Settings"));
        assert!(!has_color(&mut plain, 80, 24));

        let mut themed = Editor::new(snapshot(), true, true);
        assert!(has_color(&mut themed, 80, 24));
        let mut draining = snapshot();
        draining.draining = true;
        let mut amber = Editor::new(draining, false, true);
        let text = render_text(&mut amber, 80, 24);
        assert!(text.contains("draining"));
        assert!(has_color(&mut amber, 80, 24));
    }

    #[test]
    fn responsive_layouts_render_compact_and_wide_sidebars() {
        let mut editor = Editor::new(snapshot(), false, true);
        let wide = render_text(&mut editor, 120, 40);
        assert!(wide.contains("Settings"));
        assert!(wide.contains("Selected"));
        assert_eq!(wide.matches("Memory margin").count(), 1);
        assert!(wide.contains("Runtime"));
        assert!(wide.contains("Running jobs keep their slots"));
        assert!(!wide.contains("2147483648 bytes"));
        assert!(wide.contains("host syntheti"));
        assert!(wide.contains("rev-abc1"));
        assert!(wide.contains("Range 2–8") || wide.contains("Adaptive defaults to max 2"));

        let compact = render_text(&mut editor, 80, 24);
        assert!(compact.contains("Settings"));
        assert!(compact.contains("Memory margin"));
        assert!(compact.contains("immutable"));
        assert!(compact.contains("Automatic updates"));
        assert!(!compact.contains("Immutable"));
        assert!(!compact.contains("Fixed by host"));

        press(&mut editor, KeyCode::Right);
        press(&mut editor, KeyCode::Down);
        let wide_adaptive = render_text(&mut editor, 120, 40);
        assert!(wide_adaptive.contains("Adaptive"));
        assert!(wide_adaptive.contains("Range 2–8"));

        let _ = render_text(&mut editor, 40, 12);
        let _ = render_text(&mut editor, 12, 4);
        let _ = render_text(&mut editor, 100, 24);
    }

    #[test]
    fn small_terminal_scrolls_to_keep_selection_visible() {
        let mut editor = Editor::new(snapshot(), false, false);
        for _ in 0..9 {
            press(&mut editor, KeyCode::Down);
        }
        assert_eq!(editor.selected_row(), Row::Updates);
        let text = render_text(&mut editor, 80, 14);
        assert!(text.contains("Automatic updates"));
        assert!(text.contains("▸ Automatic updates") || text.contains("Automatic updates"));
    }

    #[test]
    fn formatting_helpers_cover_margins_and_control_characters() {
        assert_eq!(human_bytes(0), "0 B");
        assert_eq!(human_bytes(1536), "1.50 KiB");
        assert_eq!(human_bytes(512 * 1024 * 1024), "512.00 MiB");
        assert_eq!(human_bytes(3 * 1024 * 1024 * 1024 / 2), "1.50 GiB");
        assert_eq!(clean("a\nb\tc"), "a b c");
    }
}
