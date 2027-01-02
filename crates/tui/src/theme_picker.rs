//! `/theme`: the picker shown in place of the composer, which previews each
//! theme as it is selected, and the file that keeps the choice.

use crate::app::App;
use crate::transcript::Speaker;
use crate::view::theme::{THEMES, Theme};
use ratatui::crossterm::event::KeyCode;
use serde::{Deserialize, Serialize};
use std::path::{Path, PathBuf};

const THEME_COMMAND_PREFIX: &str = "/theme ";

pub(crate) struct ThemePicker {
    pub(crate) selected: usize,
    /// The theme to go back to on Esc.
    pub(crate) before: &'static Theme,
}

/// The saved choice, for every workspace of the user.
#[derive(Default, Serialize, Deserialize)]
struct SavedTheme {
    theme: Option<String>,
}

pub(crate) fn saved_theme_path() -> Option<PathBuf> {
    socium_core::host::user_state_path("theme.json")
}

/// The theme saved at `path`, and a warning when it cannot be used.
pub(crate) fn load_theme(path: Option<&Path>) -> (&'static Theme, Option<String>) {
    let default = &THEMES[0];
    let Some(path) = path else {
        return (default, None);
    };
    match socium_core::load_local_state::<SavedTheme>(path) {
        Ok(SavedTheme { theme: None }) => (default, None),
        Ok(SavedTheme { theme: Some(name) }) => match Theme::named(&name) {
            Some(theme) => (theme, None),
            None => (
                default,
                Some(format!(
                    "The saved theme '{name}' does not exist; /theme chooses another"
                )),
            ),
        },
        Err(err) => (default, Some(format!("Cannot read the saved theme: {err}"))),
    }
}

fn theme_names() -> Vec<String> {
    THEMES.iter().map(|theme| theme.name.to_string()).collect()
}

impl App {
    pub(crate) fn open_theme_picker(&mut self) {
        let selected = THEMES
            .iter()
            .position(|theme| theme.name == self.theme.name)
            .unwrap_or(0);
        self.theme_picker = Some(ThemePicker {
            selected,
            before: self.theme,
        });
        self.status = Some("Theme: ↑↓ preview".into());
    }

    pub(crate) fn handle_theme_picker_key(&mut self, code: KeyCode) {
        let Some(picker) = self.theme_picker.as_mut() else {
            return;
        };
        let last = THEMES.len() - 1;
        let chosen = match code {
            KeyCode::Up | KeyCode::Char('k') => {
                picker.selected = picker.selected.saturating_sub(1);
                self.theme = &THEMES[picker.selected];
                return;
            }
            KeyCode::Down | KeyCode::Char('j') => {
                picker.selected = (picker.selected + 1).min(last);
                self.theme = &THEMES[picker.selected];
                return;
            }
            KeyCode::Esc => {
                self.theme = picker.before;
                self.theme_picker = None;
                self.status = Some("Theme unchanged".into());
                return;
            }
            KeyCode::Char(digit @ '1'..='9') => digit as usize - '1' as usize,
            KeyCode::Enter => picker.selected,
            _ => return,
        };
        if let Some(theme) = THEMES.get(chosen) {
            self.theme_picker = None;
            self.choose_theme(theme);
        }
    }

    /// `/theme <name>`.
    pub(crate) fn switch_theme(&mut self, name: &str) {
        match Theme::named(name) {
            Some(theme) => self.choose_theme(theme),
            None => {
                self.push_message(
                    Speaker::System,
                    format!(
                        "No theme is called '{name}'. Themes: {}",
                        theme_names().join(", ")
                    ),
                );
                self.status = Some("Theme unchanged".into());
            }
        }
    }

    /// Uses `theme` from now on, and in later sessions once it is saved.
    fn choose_theme(&mut self, theme: &'static Theme) {
        self.theme = theme;
        self.status = Some(format!("Theme: {}", theme.name));
        let Some(path) = &self.theme_path else {
            return;
        };
        let saved = SavedTheme {
            theme: Some(theme.name.to_string()),
        };
        if let Err(err) = socium_core::save_user_state(path, &saved) {
            self.push_message(
                Speaker::System,
                format!(
                    "The theme {} lasts until you quit; it could not be saved: {err}",
                    theme.name
                ),
            );
        }
    }

    /// Tab after `/theme `: completes the name. Returns whether the input
    /// was a `/theme` argument.
    pub(crate) fn complete_theme_name(&mut self) -> bool {
        self.complete_argument(THEME_COMMAND_PREFIX, "theme", theme_names)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::view::theme::{ACCENT, BG};
    use ratatui::{Terminal, backend::TestBackend, buffer::Buffer, style::Color};

    fn draw(app: &App) -> Buffer {
        let mut terminal = Terminal::new(TestBackend::new(80, 40)).unwrap();
        terminal.draw(|frame| app.draw(frame)).unwrap();
        terminal.backend().buffer().clone()
    }

    fn app_with_activity() -> App {
        let mut app = App::for_test();
        app.push_message(Speaker::System, "hello");
        for event in crate::activity::tests::sample_turn() {
            app.activity.apply(event);
        }
        app
    }

    #[test]
    fn the_default_theme_leaves_every_color_to_the_terminal() {
        let buffer = draw(&app_with_activity());
        assert!(buffer.content.iter().any(|cell| cell.fg == ACCENT));
        for cell in &buffer.content {
            assert_eq!(cell.bg, BG);
            assert!(!matches!(cell.fg, Color::Rgb(..)), "{cell:?}");
        }
    }

    #[test]
    fn a_named_theme_colors_every_cell_of_every_screen() {
        let mut app = app_with_activity();
        app.switch_theme("solarized-dark");
        let conversation = draw(&app);
        app.input = "/".into();
        let popup = draw(&app);
        app.open_theme_picker();
        let picker = draw(&app);
        for cell in [conversation, popup, picker]
            .iter()
            .flat_map(|b| &b.content)
        {
            assert_eq!(cell.bg, Color::Rgb(0x00, 0x2b, 0x36));
            assert!(matches!(cell.fg, Color::Rgb(..)), "{cell:?}");
        }
    }

    #[test]
    fn moving_previews_a_theme_and_escape_brings_the_old_one_back() {
        let mut app = App::for_test();
        app.open_theme_picker();
        app.handle_theme_picker_key(KeyCode::Down);
        assert_eq!(app.theme.name, "solarized-dark");
        app.handle_theme_picker_key(KeyCode::Esc);
        assert_eq!(app.theme.name, "terminal");
        assert!(app.theme_picker.is_none());

        app.open_theme_picker();
        for _ in 0..THEMES.len() + 2 {
            app.handle_theme_picker_key(KeyCode::Down);
        }
        app.handle_theme_picker_key(KeyCode::Enter);
        assert_eq!(app.theme.name, THEMES[THEMES.len() - 1].name);

        app.open_theme_picker();
        app.handle_theme_picker_key(KeyCode::Char('9'));
        assert!(app.theme_picker.is_some(), "there is no ninth theme");
        app.handle_theme_picker_key(KeyCode::Char('1'));
        assert_eq!(app.theme.name, "terminal");
    }

    #[test]
    fn a_chosen_theme_is_used_in_the_next_session_and_a_preview_is_not() {
        let home = tempfile::tempdir().unwrap();
        let path = home.path().join("state/socium/theme.json");
        assert_eq!(load_theme(Some(&path)).0.name, "terminal");

        let mut app = App::for_test();
        app.theme_path = Some(path.clone());
        app.open_theme_picker();
        app.handle_theme_picker_key(KeyCode::Down);
        assert!(!path.exists());
        app.switch_theme("nord");
        assert!(app.messages.is_empty());
        let (theme, warning) = load_theme(Some(&path));
        assert_eq!((theme.name, warning), ("nord", None));

        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let directory = std::fs::metadata(path.parent().unwrap()).unwrap();
            assert_eq!(directory.permissions().mode() & 0o777, 0o700);
        }
    }

    #[test]
    fn a_saved_theme_that_cannot_be_used_falls_back_with_a_warning() {
        let home = tempfile::tempdir().unwrap();
        let path = home.path().join("theme.json");
        for (content, expected) in [
            (r#"{"theme":"gone"}"#, "'gone' does not exist"),
            ("not json", "Cannot read the saved theme"),
        ] {
            std::fs::write(&path, content).unwrap();
            let (theme, warning) = load_theme(Some(&path));
            assert_eq!(theme.name, "terminal");
            assert!(warning.unwrap().contains(expected));
        }
    }

    #[test]
    fn a_theme_that_cannot_be_saved_is_used_and_reported() {
        let home = tempfile::tempdir().unwrap();
        let file = home.path().join("file");
        std::fs::write(&file, "").unwrap();
        let mut app = App::for_test();
        app.theme_path = Some(file.join("theme.json"));
        app.switch_theme("nord");
        assert_eq!(app.theme.name, "nord");
        assert!(app.messages[0].body.contains("could not be saved"));
    }

    #[test]
    fn an_unknown_name_lists_the_themes_and_tab_completes_one() {
        let mut app = App::for_test();
        app.switch_theme("solar");
        assert_eq!(app.theme.name, "terminal");
        assert!(app.messages[0].body.contains("solarized-dark"));

        app.input = "/theme sol".into();
        assert!(app.complete_theme_name());
        assert_eq!(app.input, "/theme solarized-");
        app.input = "/model sol".into();
        assert!(!app.complete_theme_name());
    }
}
