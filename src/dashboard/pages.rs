//! Navigation is local. Only an explicit action opens the settings editor.
use super::*;

pub(super) fn active(app: &App) -> Tab {
    match app.overlay {
        Overlay::Agents => Tab::Agents,
        Overlay::Performance => Tab::History,
        _ => app.page,
    }
}

pub(super) fn visit(app: &mut App, target: Tab) -> KeyOutcome {
    app.overlay = Overlay::None;
    app.page = Tab::Overview;
    app.focused = false;
    app.help_scroll = 0;
    app.help_max_scroll = 0;
    match target {
        Tab::Agents => return open_scan_overlay(app, Overlay::Agents),
        Tab::History => {
            toggle_overlay(app, Overlay::Performance);
            app.performance = performance_lines(app.demo);
        }
        page => app.page = page,
    }
    KeyOutcome::Unchanged
}

pub(super) fn summary(app: &App) -> Vec<Line<'static>> {
    let t = app.theme;
    let mut out = Vec::new();
    let rows = app
        .doctor
        .as_ref()
        .map(|d| d.diagnostics.as_slice())
        .unwrap_or_default();
    let value = |key: &str| {
        rows.iter()
            .find_map(|s| s.strip_prefix(key))
            .unwrap_or("unavailable")
            .to_owned()
    };
    let section = |s: &'static str| Line::styled(s, t.mint_bold());
    let row = |key: &str, v: String| {
        Line::from(vec![
            Span::styled(format!("{key:<17}"), t.muted()),
            Span::styled(v, t.text_bold()),
        ])
    };
    if app.page == Tab::Settings {
        out.push(section("Settings   /   Current host"));
        out.push(Line::from(""));
        let admission = value("admission=");
        out.push(row(
            "Scheduling",
            admission
                .split_whitespace()
                .next()
                .unwrap_or("unknown")
                .to_string(),
        ));
        out.push(row(
            "Slot ceiling",
            admission
                .split_whitespace()
                .find_map(|w| w.strip_prefix("max_active="))
                .unwrap_or("unknown")
                .into(),
        ));
        out.push(row("Memory margin", value("protected=")));
        out.push(row("Learning", value("learning=")));
        out.push(row("Prevention", value("prevention=")));
        out.push(Line::from(""));
        out.push(section("Enter   Review settings and edit"));
        out.push(Line::from("Changes require confirmation in the editor."));
        out.push(Line::from(
            "i   Inspect integrations      d   Live diagnostics",
        ));
    } else {
        out.push(section("Learning   /   Host evidence"));
        out.push(row("Mode", value("learning=")));
        out.push(Line::from(""));
        out.push(Line::styled(
            format!(
                "{:<15}{:>10}{:>11}{:>13}   Confidence",
                "Profile", "Trusted", "P90 MiB", "Advice MiB"
            ),
            t.cyan_bold(),
        ));
        let mut any = false;
        for data in rows.iter().filter_map(|s| s.strip_prefix("learned=")) {
            let field = |k: &str| {
                data.split_whitespace()
                    .find_map(|w| w.strip_prefix(k))
                    .unwrap_or("–")
            };
            out.push(Line::styled(
                format!(
                    "{:<15}{:>10}{:>11}{:>13}   {}",
                    field(""),
                    field("trusted="),
                    field("p90_mib="),
                    field("recommend_mib="),
                    field("confidence=")
                ),
                t.text(),
            ));
            any = true;
        }
        if !any {
            out.push(Line::styled("No host samples reported yet.", t.muted()));
        }
        out.push(Line::from(""));
        out.push(section("Project evidence"));
        out.push(Line::from(
            "Run puffkip learning explain PROFILE in the package directory.",
        ));
        out.push(Line::from(
            "Host advice can differ from a project reservation.",
        ));
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn navigation_wraps_without_entering_editor() {
        let mut app = App::new(Theme::plain());
        app.demo = true;
        for expected in [
            Tab::Jobs,
            Tab::Agents,
            Tab::Learning,
            Tab::History,
            Tab::Settings,
            Tab::Overview,
        ] {
            let result = handle_key(&mut app, KeyEvent::from(KeyCode::Tab));
            assert!(matches!(result, KeyOutcome::Unchanged));
            assert_eq!(active(&app), expected);
            for (w, h) in [(42, 14), (80, 24), (140, 40)] {
                let mut term = Terminal::new(TestBackend::new(w, h)).unwrap();
                term.draw(|f| render(f, &mut app)).unwrap();
            }
        }
        handle_key(&mut app, KeyEvent::from(KeyCode::BackTab));
        assert_eq!(active(&app), Tab::Settings);
        assert!(matches!(
            handle_key(&mut app, KeyEvent::from(KeyCode::Enter)),
            KeyOutcome::OpenSettings
        ));
        handle_key(&mut app, KeyEvent::from(KeyCode::Esc));
        assert_eq!(active(&app), Tab::Overview);
        assert!(!app.quit);
    }
}
