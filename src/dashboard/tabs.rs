//! Pure navigation state and one-row adaptive tab strip for the dashboard.

use ratatui::{
    style::Style,
    text::{Line, Span},
};

use super::Theme;

const ALL: [Tab; 6] = [
    Tab::Overview,
    Tab::Jobs,
    Tab::Agents,
    Tab::Learning,
    Tab::History,
    Tab::Settings,
];
const FULL_LABELS: [&str; 6] = [
    "Overview", "Jobs", "Agents", "Learning", "History", "Settings",
];
const COMPACT_LABELS: [&str; 6] = ["Over", "Jobs", "Agents", "Learn", "Hist", "Set"];
const INITIALS: [&str; 6] = ["O", "J", "A", "L", "H", "S"];
const HINT: &str = "Tab next";
/// Width at which every full label and the hint fit with one space between.
const FULL_WIDTH: u16 = 80;
/// Width at which every compact padded label fits with single-space gaps.
const COMPACT_WIDTH: u16 = 43;
/// Width at which every padded initial fits with single-space gaps.
const PADDED_NARROW_WIDTH: u16 = 23;
/// Width of six single-letter initials separated by single spaces.
const INITIALS_WIDTH: usize = 11;

/// Top-level dashboard views in navigation order.
#[derive(Copy, Clone, Debug, Default, PartialEq, Eq)]
pub(super) enum Tab {
    #[default]
    Overview,
    Jobs,
    Agents,
    Learning,
    History,
    Settings,
}

impl Tab {
    /// Move to the next tab, or the previous one in reverse, wrapping at ends.
    pub(super) fn step(self, reverse: bool) -> Self {
        let index = ALL.iter().position(|tab| *tab == self).unwrap_or(0);
        if reverse {
            ALL[(index + ALL.len() - 1) % ALL.len()]
        } else {
            ALL[(index + 1) % ALL.len()]
        }
    }

    /// Render one row of tabs that adapts to the available terminal width.
    pub(super) fn line(self, theme: Theme, width: u16) -> Line<'static> {
        let width = usize::from(width);
        if width == 0 {
            return Line::default();
        }
        if width < INITIALS_WIDTH {
            return narrow_window(self, theme, width);
        }
        let active = ALL.iter().position(|tab| *tab == self).unwrap_or(0);
        let (labels, padded) = if width >= usize::from(FULL_WIDTH) {
            (&FULL_LABELS, true)
        } else if width >= usize::from(COMPACT_WIDTH) {
            (&COMPACT_LABELS, true)
        } else if width >= usize::from(PADDED_NARROW_WIDTH) {
            (&INITIALS, true)
        } else {
            (&INITIALS, false)
        };
        let mut spans = Vec::new();
        let mut used = 0usize;
        for (index, label) in labels.iter().enumerate() {
            if index > 0 {
                spans.push(Span::raw(" "));
                used += 1;
            }
            let text = if padded {
                format!(" {label} ")
            } else {
                (*label).to_owned()
            };
            used += label.len() + usize::from(padded) * 2;
            let style = if index == active {
                theme.selected()
            } else {
                theme.muted()
            };
            spans.push(Span::styled(text, style));
        }
        if width >= usize::from(FULL_WIDTH) {
            let hint_width = Span::raw(HINT).width();
            if used + 1 + hint_width <= width {
                let gap = width - used - hint_width;
                spans.push(Span::raw(" ".repeat(gap)));
                spans.push(Span::styled("Tab", theme.cyan_bold()));
                spans.push(Span::styled(" next", theme.muted()));
                used = width;
            }
        }
        if used > width {
            spans = clip(spans, width);
        }
        Line::from(spans)
    }
}

/// For terminals narrower than the collapsed initials, keep a small window
/// around the active tab so its selected style stays visible.
fn narrow_window(active: Tab, theme: Theme, width: usize) -> Line<'static> {
    let active_index = ALL.iter().position(|tab| *tab == active).unwrap_or(0);
    let mut cells: Vec<(char, Style)> = Vec::with_capacity(INITIALS_WIDTH);
    let mut active_pos = 0;
    for (index, label) in INITIALS.iter().enumerate() {
        if index > 0 {
            cells.push((' ', Style::default()));
        }
        if index == active_index {
            active_pos = cells.len();
        }
        let style = if index == active_index {
            theme.selected()
        } else {
            theme.muted()
        };
        if let Some(ch) = label.chars().next() {
            cells.push((ch, style));
        }
    }
    let half = width / 2;
    let mut start = active_pos
        .saturating_sub(half)
        .min(cells.len().saturating_sub(width));
    let mut end = (start + width).min(cells.len());
    while start < end && cells[start].0 == ' ' {
        start += 1;
    }
    while end > start && cells[end - 1].0 == ' ' {
        end -= 1;
    }
    let mut spans: Vec<Span<'static>> = Vec::new();
    for &(ch, style) in &cells[start..end] {
        if let Some(last) = spans.last_mut()
            && last.style == style
        {
            last.content.to_mut().push(ch);
        } else {
            spans.push(Span::styled(ch.to_string(), style));
        }
    }
    Line::from(spans)
}

/// Trim spans at a terminal-cell boundary without splitting characters.
fn clip(spans: Vec<Span<'static>>, width: usize) -> Vec<Span<'static>> {
    let mut clipped = Vec::new();
    let mut remaining = width;
    for span in spans {
        if remaining == 0 {
            break;
        }
        let mut text = String::new();
        let mut exhausted = false;
        for ch in span.content.chars() {
            let mut buffer = [0u8; 4];
            let cell = Span::raw(&*ch.encode_utf8(&mut buffer)).width();
            if cell > remaining {
                exhausted = true;
                break;
            }
            remaining -= cell;
            text.push(ch);
        }
        if !text.is_empty() {
            clipped.push(Span::styled(text, span.style));
        }
        if exhausted || remaining == 0 {
            break;
        }
    }
    clipped
}

#[cfg(test)]
mod tests {
    use super::*;
    use ratatui::style::Modifier;

    fn text(line: &Line<'_>) -> String {
        line.spans
            .iter()
            .map(|span| span.content.as_ref())
            .collect()
    }

    fn span_style(line: &Line<'_>, content: &str) -> Style {
        line.spans
            .iter()
            .find(|span| span.content.as_ref() == content)
            .unwrap_or_else(|| panic!("missing span {content:?} in {:?}", text(line)))
            .style
    }

    #[test]
    fn overview_is_default_and_step_wraps_both_directions() {
        assert_eq!(Tab::default(), Tab::Overview);
        assert_eq!(Tab::Overview.step(false), Tab::Jobs);
        assert_eq!(Tab::Jobs.step(false), Tab::Agents);
        assert_eq!(Tab::Agents.step(false), Tab::Learning);
        assert_eq!(Tab::Learning.step(false), Tab::History);
        assert_eq!(Tab::History.step(false), Tab::Settings);
        assert_eq!(Tab::Settings.step(false), Tab::Overview);
        assert_eq!(Tab::Overview.step(true), Tab::Settings);
        assert_eq!(Tab::Settings.step(true), Tab::History);
        assert_eq!(Tab::History.step(true), Tab::Learning);
        assert_eq!(Tab::Learning.step(true), Tab::Agents);
        assert_eq!(Tab::Agents.step(true), Tab::Jobs);
        assert_eq!(Tab::Jobs.step(true), Tab::Overview);
    }

    #[test]
    fn full_layout_keeps_exact_labels_and_tab_hint_at_eighty_columns() {
        let line = Tab::Learning.line(Theme::plain(), 80);
        assert_eq!(line.width(), 80);
        let rendered = text(&line);
        for label in FULL_LABELS {
            let padded = format!(" {label} ");
            assert!(
                line.spans
                    .iter()
                    .any(|span| span.content.as_ref() == padded.as_str()),
                "missing full label {label}"
            );
        }
        assert!(rendered.contains("Tab next"));
        assert!(
            span_style(&line, "Tab")
                .add_modifier
                .contains(Modifier::BOLD)
        );

        let wide = Tab::Overview.line(Theme::plain(), 140);
        assert_eq!(wide.width(), 140);
        assert!(text(&wide).contains("Settings"));
        assert!(text(&wide).ends_with("Tab next"));
    }

    #[test]
    fn active_tab_is_distinct_without_colour() {
        let plain = Theme::plain();
        let line = Tab::Agents.line(plain, 100);
        let active = span_style(&line, " Agents ");
        assert!(active.add_modifier.contains(Modifier::REVERSED));
        assert!(active.add_modifier.contains(Modifier::BOLD));
        for label in [
            " Overview ",
            " Jobs ",
            " Learning ",
            " History ",
            " Settings ",
        ] {
            let inactive = span_style(&line, label);
            assert!(!inactive.add_modifier.contains(Modifier::REVERSED));
            assert!(!inactive.add_modifier.contains(Modifier::BOLD));
        }
        let next = Tab::Agents.step(false).line(plain, 100);
        assert!(
            span_style(&next, " Learning ")
                .add_modifier
                .contains(Modifier::REVERSED)
        );
    }

    #[test]
    fn colour_theme_uses_palette_for_active_and_muted_tabs() {
        let theme = Theme::default();
        let line = Tab::History.line(theme, 80);
        let active = span_style(&line, " History ");
        let inactive = span_style(&line, " Overview ");
        assert!(active.bg.is_some());
        assert!(active.fg.is_some());
        assert!(active.add_modifier.contains(Modifier::BOLD));
        assert!(inactive.bg.is_none());
        assert!(inactive.fg.is_some());
        assert!(span_style(&line, "Tab").fg.is_some());
    }

    #[test]
    fn compact_layout_abbreviates_labels_below_eighty_columns() {
        let line = Tab::Settings.line(Theme::plain(), 60);
        assert!(line.width() <= 60);
        let rendered = text(&line);
        for label in COMPACT_LABELS {
            assert!(rendered.contains(label), "missing compact label {label}");
        }
        assert!(!rendered.contains("Settings"));
        assert!(!rendered.contains("Tab"));
        let active = span_style(&line, " Set ");
        assert!(active.add_modifier.contains(Modifier::REVERSED));

        let exactly = Tab::Overview.line(Theme::plain(), COMPACT_WIDTH);
        assert_eq!(exactly.width(), 43);
        assert_eq!(
            text(&exactly),
            " Over   Jobs   Agents   Learn   Hist   Set "
        );
    }

    #[test]
    fn narrow_layouts_fit_and_keep_active_visible() {
        let exactly = Tab::Settings.line(Theme::plain(), PADDED_NARROW_WIDTH);
        assert_eq!(exactly.width(), 23);
        assert!(
            span_style(&exactly, " S ")
                .add_modifier
                .contains(Modifier::REVERSED)
        );

        let initials = Tab::Jobs.line(Theme::plain(), 15);
        assert!(initials.width() <= 15);
        assert_eq!(text(&initials), "O J A L H S");
        assert!(
            span_style(&initials, "J")
                .add_modifier
                .contains(Modifier::REVERSED)
        );

        for width in 1..=PADDED_NARROW_WIDTH {
            for tab in ALL {
                let line = tab.line(Theme::plain(), width);
                assert!(
                    line.width() <= usize::from(width),
                    "{tab:?} overflowed width {width}"
                );
                assert!(
                    line.spans
                        .iter()
                        .any(|span| { span.style.add_modifier.contains(Modifier::REVERSED) }),
                    "{tab:?} lost active style at width {width}"
                );
            }
        }
        let empty = Tab::Settings.line(Theme::plain(), 0);
        assert_eq!(empty.width(), 0);
        assert!(empty.spans.is_empty());
    }

    #[test]
    fn every_tab_fits_every_sampled_width_in_both_themes() {
        for width in [
            0, 1, 5, 10, 11, 20, 22, 23, 42, 43, 52, 79, 80, 81, 120, 200,
        ] {
            for tab in ALL {
                for theme in [Theme::plain(), Theme::default()] {
                    let line = tab.line(theme, width);
                    assert!(
                        line.width() <= usize::from(width),
                        "{tab:?} width {} exceeded {width}",
                        line.width()
                    );
                    if width >= PADDED_NARROW_WIDTH {
                        assert!(!line.spans.is_empty());
                    }
                }
            }
        }
    }
}
