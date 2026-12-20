use super::*;
use crate::{
    schedule,
    settings::{Command, PolicyWrite, Snapshot},
    settings_ui::{Action, Editor},
};
type Screen = Terminal<CrosstermBackend<io::Stdout>>;

fn panel(screen: &mut Screen, theme: Theme, title: &str, body: &str) -> io::Result<KeyCode> {
    loop {
        screen.draw(|f| {
            let block = Block::default()
                .borders(Borders::ALL)
                .border_type(BorderType::Rounded)
                .border_style(theme.cyan_bold())
                .title(title)
                .padding(ratatui::widgets::Padding::uniform(1));
            f.render_widget(
                Paragraph::new(body)
                    .block(block)
                    .style(theme.text())
                    .wrap(Wrap { trim: false }),
                f.area(),
            );
        })?;
        if let Event::Key(key) = event::read()?
            && key.kind == KeyEventKind::Press
        {
            return Ok(if key.modifiers.contains(KeyModifiers::CONTROL) {
                KeyCode::Esc
            } else {
                key.code
            });
        }
    }
}

fn updates(screen: &mut Screen, theme: Theme) -> io::Result<()> {
    let old = schedule::configured_mode()?;
    let modes = ["off", "notify", "apply"];
    let mut index = modes.iter().position(|m| *m == old).unwrap();
    let mut confirm = false;
    loop {
        let next = modes[index];
        let prompt = if confirm {
            "Confirm schedule change   Enter apply   Esc cancel"
        } else {
            "← → choose   S review   Esc back"
        };
        let body = format!(
            "Daily update schedule  ·  configured {old}\n\n  ◀   {next}   ▶\n\nOff      Remove the managed user schedule.\nNotify   Check GitHub daily without installing.\nApply    Check and update automatically when idle.\n\nThis changes the local user scheduler separately from admission.\n\n{prompt}"
        );
        match panel(screen, theme, " Automatic updates ", &body)? {
            KeyCode::Esc if confirm => confirm = false,
            KeyCode::Esc => return Ok(()),
            KeyCode::Enter if confirm => return schedule::change_mode(old, next),
            KeyCode::Left | KeyCode::Up if !confirm => index = (index + 2) % 3,
            KeyCode::Right | KeyCode::Down | KeyCode::Enter if !confirm => index = (index + 1) % 3,
            KeyCode::Char('S') if next != old => confirm = true,
            _ => {}
        }
    }
}
fn integrations(screen: &mut Screen, theme: Theme) -> io::Result<()> {
    let rows = crate::integrations::coverage()?;
    let body = format!(
        "Enter opens the local setup wizard with a separate preview.  Esc back\n\n{}",
        rows.join("\n")
    );
    if panel(screen, theme, " Integrations ", &body)? != KeyCode::Enter {
        return Ok(());
    }
    let exe = std::env::current_exe()?.canonicalize()?;
    TerminalGuard::suspend()?;
    let result = std::process::Command::new(exe).arg("init").status();
    TerminalGuard::resume()?;
    screen.clear()?;
    if !result?.success() {
        return Err(io::Error::other("Setup did not complete."));
    }
    Ok(())
}

pub(super) fn edit(screen: &mut Screen, app: &App, source: &mut impl Source) -> io::Result<()> {
    let host = app.pinned_host.as_deref().unwrap_or_default();
    let s = if app.demo {
        Snapshot {
            host: DEMO_HOST.to_owned(),
            margin_bytes: 2 * GIB,
            ..Default::default()
        }
    } else {
        match source.settings(Command::Get, host) {
            Ok(s) => s,
            Err(_) => {
                panel(
                    screen,
                    app.theme,
                    " Settings unavailable ",
                    "Check daemon compatibility and file permissions. No changes made.\n\nPress any key to return.",
                )?;
                return Ok(());
            }
        }
    };
    let mut editor = Editor::new(s, app.demo, app.theme.color);

    loop {
        screen.draw(|f| editor.render(f))?;
        if !app.demo && !event::poll(Duration::from_secs(2))? {
            match source.settings(Command::Get, host) {
                Ok(s) => {
                    editor.original.active = s.active;
                    editor.original.draining = s.draining;
                    if editor.original.revision != s.revision {
                        editor.message(
                            "Settings changed. Press r to reload before editing.".into(),
                            true,
                        );
                    }
                }
                Err(_) => editor.message("Live status unavailable. Press r to retry.".into(), true),
            }
            continue;
        }
        let Event::Key(key) = event::read()? else {
            continue;
        };
        if key.kind != KeyEventKind::Press {
            continue;
        }
        let action = editor.key(key);
        match action {
            Action::Close => return Ok(()),
            Action::None => continue,
            Action::Save | Action::Reload => {
                if app.demo {
                    editor.draft = editor.original.values.clone();
                    continue;
                }
                let saving = matches!(action, Action::Save);
                let cmd = if saving {
                    editor
                        .original
                        .apply(editor.draft.clone(), PolicyWrite::IfChanged)
                } else {
                    Command::Get
                };
                match source.settings(cmd, host) {
                    Ok(s) => {
                        editor.original = s.clone();
                        editor.draft = s.values;
                        editor.message(
                            if saving {
                                "Saved · live policy updated"
                            } else {
                                "Reloaded current settings"
                            }
                            .into(),
                            false,
                        )
                    }
                    Err(e) => {
                        let msg = e.to_string();
                        let safe = if msg.starts_with("Settings changed")
                            || msg.starts_with("Rollback incomplete")
                            || msg.starts_with("Learning write failed")
                            || msg.starts_with("Could not save settings")
                        {
                            msg
                        } else {
                            "Check settings and daemon connection. Press r to reload.".into()
                        };
                        editor.message(safe, true)
                    }
                }
            }
            Action::Integrations | Action::Updates
                if !app.demo && editor.original.values == editor.draft =>
            {
                let res = if matches!(action, Action::Updates) {
                    updates(screen, app.theme)
                } else {
                    integrations(screen, app.theme)
                };
                if res.is_err() {
                    editor.message(
                        "Action failed. Check updates status or integrations list.".into(),
                        true,
                    )
                }
            }
            _ => {}
        }
    }
}
