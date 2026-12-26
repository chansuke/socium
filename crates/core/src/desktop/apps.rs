//! Which application a program is, what kind it is, and how far the user's
//! permission for it reaches (ADR 28).
use crate::access::AppGrant;
use crate::computer::{Access, App};
use crate::settings::ComputerSettings;
use std::path::{Path, PathBuf};

/// An application of the desktop's menu, from its `.desktop` file.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) struct Entry {
    /// The file's name without `.desktop`.
    pub(super) id: String,
    pub(super) name: String,
    /// The command that opens it, without the places for files.
    pub(super) command: Vec<String>,
    /// The program of that command, with links resolved. A launcher script
    /// differs from the program whose windows appear.
    pub(super) program: PathBuf,
    window_class: String,
    categories: Vec<String>,
    /// Shown in the menu.
    pub(super) listed: bool,
}

impl Entry {
    /// The application as it is expected to run.
    pub(super) fn app(&self) -> App {
        App {
            pid: 0,
            executable: self.program.clone(),
            class: self.window_class.clone(),
        }
    }
}

/// What an application is, where it limits what may be done in it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum Kind {
    Browser,
    Terminal,
    CodeEditor,
    FileManager,
    Settings,
    Other,
}

impl Kind {
    /// As much as the user can allow.
    pub(super) fn limit(self) -> Access {
        match self {
            Self::Browser => Access::View,
            Self::Terminal | Self::CodeEditor => Access::Click,
            Self::FileManager | Self::Settings | Self::Other => Access::Full,
        }
    }

    /// What allowing it means, for the user who is asked.
    pub(super) fn permits(self) -> &'static str {
        match self {
            Self::Browser => {
                "The model sees this browser's windows but cannot click or type in them."
            }
            Self::Terminal => {
                "The model sees this terminal's windows, left-clicks and scrolls in them, but cannot type."
            }
            Self::CodeEditor => {
                "The model sees this editor's windows, left-clicks and scrolls in them, but cannot type. Its buttons can run commands."
            }
            Self::FileManager => {
                "The model sees and fully operates it. A file manager can open, move and delete any of your files and start programs."
            }
            Self::Settings => {
                "The model sees and fully operates it. This changes the settings of your system."
            }
            Self::Other => {
                "The model sees and fully operates it, as you: it can also send, buy or delete whatever you can there."
            }
        }
    }
}

/// Programs known by name, for when no `.desktop` file says what they are.
const BROWSERS: &[&str] = &[
    "brave",
    "chrome",
    "chromium",
    "epiphany",
    "falkon",
    "firefox",
    "google-chrome",
    "librewolf",
    "microsoft-edge",
    "msedge",
    "opera",
    "qutebrowser",
    "vivaldi",
    "zen",
];
const TERMINALS: &[&str] = &[
    "alacritty",
    "foot",
    "ghostty",
    "gnome-terminal",
    "gnome-terminal-server",
    "guake",
    "kgx",
    "kitty",
    "konsole",
    "ptyxis",
    "rio",
    "st",
    "terminator",
    "tilix",
    "urxvt",
    "warp",
    "wezterm",
    "wezterm-gui",
    "xfce4-terminal",
    "xterm",
    "yakuake",
];
const CODE_EDITORS: &[&str] = &[
    "antigravity",
    "code",
    "code-insiders",
    "codium",
    "cursor",
    "emacs",
    "gvim",
    "neovide",
    "studio",
    "sublime_text",
    "vscodium",
    "windsurf",
    "zed",
    "zed-editor",
];
/// Programs that run other programs' code, so the file says nothing about
/// which application it is.
const INTERPRETERS: &[&str] = &[
    "bash", "bun", "dash", "deno", "dotnet", "electron", "fish", "gjs", "java", "mono", "node",
    "perl", "python", "qemu", "ruby", "sh", "wine", "zsh",
];

/// The desktop's applications, and the user's rules for them.
pub(super) struct Catalog {
    entries: Vec<Entry>,
    rules: ComputerSettings,
}

impl Catalog {
    /// Reads the `.desktop` files under `data_dirs`, the first of a name
    /// winning. Programs are looked up on `path`. A file or program in the
    /// workspace, where the model writes, is left out.
    pub(super) fn read(
        data_dirs: &[PathBuf],
        path: &str,
        workspace: &Path,
        rules: ComputerSettings,
    ) -> Self {
        let mut entries: Vec<Entry> = Vec::new();
        let outside = |path: &Path| {
            path.canonicalize()
                .ok()
                .filter(|path| !path.starts_with(workspace))
        };
        for dir in data_dirs {
            let Ok(files) = std::fs::read_dir(dir.join("applications")) else {
                continue;
            };
            let mut files: Vec<PathBuf> = files.flatten().map(|file| file.path()).collect();
            files.sort();
            for file in files {
                let Some(id) = file
                    .file_name()
                    .and_then(|name| name.to_str()?.strip_suffix(".desktop"))
                else {
                    continue;
                };
                if entries.iter().any(|entry| entry.id == id) || outside(&file).is_none() {
                    continue;
                }
                let Ok(text) = std::fs::read_to_string(&file) else {
                    continue;
                };
                let find = |program: &str| outside(&find_program(program, path)?);
                entries.extend(parse_entry(id, &text, &find));
            }
        }
        Self { entries, rules }
    }

    /// Whether `name` means `app`, for finding its window.
    pub(super) fn answers_to(&self, app: &App, name: &str) -> bool {
        let name = name.trim();
        name.eq_ignore_ascii_case(&app.class)
            || name.eq_ignore_ascii_case(&file_name(&app.executable))
            || self.describing(app).any(|entry| {
                entry.name.eq_ignore_ascii_case(name) || entry.id.eq_ignore_ascii_case(name)
            })
    }

    /// The applications of the menu, by name.
    pub(super) fn installed(&self) -> Vec<&str> {
        let mut names: Vec<&str> = self
            .entries
            .iter()
            .filter(|entry| entry.listed)
            .map(|entry| entry.name.as_str())
            .collect();
        names.sort_unstable();
        names.dedup();
        names
    }

    /// The application the menu calls `name`, or whose file is called so.
    pub(super) fn find(&self, name: &str) -> Option<&Entry> {
        let name = name.trim();
        self.entries
            .iter()
            .filter(|entry| entry.name.eq_ignore_ascii_case(name))
            .max_by_key(|entry| entry.listed)
            .or_else(|| {
                self.entries
                    .iter()
                    .find(|entry| entry.id.eq_ignore_ascii_case(name))
            })
    }

    /// The entries that may describe `app`. A window's own name for itself
    /// counts, so use this only to restrict.
    fn describing<'a>(&'a self, app: &'a App) -> impl Iterator<Item = &'a Entry> {
        self.entries.iter().filter(|entry| {
            (entry.program == app.executable && !is_interpreter(&entry.program))
                || (!app.class.is_empty()
                    && (entry.window_class.eq_ignore_ascii_case(&app.class)
                        || entry.id.eq_ignore_ascii_case(&app.class)))
        })
    }

    pub(super) fn kind(&self, app: &App) -> Kind {
        let program = file_name(&app.executable);
        let class = app.class.to_lowercase();
        let known = |names: &[&str]| {
            names.iter().any(|name| {
                [program.as_str(), class.as_str()].iter().any(|own| {
                    // `firefox-bin`, `chrome-devel`, `code - insiders`
                    own.strip_prefix(name)
                        .is_some_and(|rest| rest.is_empty() || rest.starts_with(['-', ' ']))
                })
            })
        };
        let categorized = |category: &str| {
            self.describing(app)
                .any(|entry| entry.categories.iter().any(|own| own == category))
        };
        // The most restricted kind wins.
        if known(BROWSERS) || categorized("WebBrowser") {
            Kind::Browser
        } else if known(TERMINALS) || categorized("TerminalEmulator") {
            Kind::Terminal
        } else if known(CODE_EDITORS) || program.starts_with("jetbrains") || categorized("IDE") {
            Kind::CodeEditor
        } else if categorized("FileManager") {
            Kind::FileManager
        } else if categorized("Settings") {
            Kind::Settings
        } else {
            Kind::Other
        }
    }

    /// Whether `deny_apps` names it, by anything it is called.
    pub(super) fn is_denied(&self, app: &App) -> bool {
        self.rules.deny_apps.iter().any(|rule| {
            Path::new(rule) == app.executable
                || rule.eq_ignore_ascii_case(&file_name(&app.executable))
                || rule.eq_ignore_ascii_case(&app.class)
                || self.describing(app).any(|entry| {
                    entry.name.eq_ignore_ascii_case(rule) || entry.id.eq_ignore_ascii_case(rule)
                })
        })
    }

    /// Whether `allow_apps` names it. What a window calls itself does not
    /// count, and a bare name covers only programs the user cannot change,
    /// so nothing the model builds can take a listed name.
    pub(super) fn is_allowed(&self, app: &App) -> bool {
        if is_interpreter(&app.executable) {
            return false;
        }
        self.rules.allow_apps.iter().any(|rule| {
            if rule.starts_with('/') {
                return Path::new(rule)
                    .canonicalize()
                    .is_ok_and(|path| path == app.executable);
            }
            is_installed_by_root(&app.executable)
                && (rule.eq_ignore_ascii_case(&file_name(&app.executable))
                    || self.entries.iter().any(|entry| {
                        entry.program == app.executable
                            && (entry.name.eq_ignore_ascii_case(rule)
                                || entry.id.eq_ignore_ascii_case(rule))
                    }))
        })
    }
}

/// What allowing `app` for the session covers.
pub(super) fn grant_for(app: &App) -> AppGrant {
    AppGrant {
        executable: app.executable.clone(),
        class: app.class.clone(),
        pid: is_interpreter(&app.executable).then_some(app.pid),
    }
}

pub(super) fn is_interpreter(program: &Path) -> bool {
    let name = file_name(program);
    // `python3.12`, `wine64`, `qemu-system-x86_64`
    INTERPRETERS.iter().any(|interpreter| {
        name.strip_prefix(interpreter).is_some_and(|rest| {
            rest.is_empty() || rest.starts_with(|c: char| c.is_ascii_digit() || c == '-')
        })
    })
}

fn is_installed_by_root(program: &Path) -> bool {
    use std::os::unix::fs::MetadataExt as _;
    std::fs::metadata(program).is_ok_and(|file| file.uid() == 0 && file.mode() & 0o022 == 0)
}

fn file_name(path: &Path) -> String {
    path.file_name()
        .map(|name| name.to_string_lossy().to_lowercase())
        .unwrap_or_default()
}

/// `program` as an absolute path, looked up on `path` when it is a bare name.
pub(super) fn find_program(program: &str, path: &str) -> Option<PathBuf> {
    use std::os::unix::fs::PermissionsExt as _;
    let runs = |path: &Path| {
        std::fs::metadata(path)
            .is_ok_and(|file| file.is_file() && file.permissions().mode() & 0o111 != 0)
    };
    if program.contains('/') {
        return Some(PathBuf::from(program)).filter(|path| path.is_absolute() && runs(path));
    }
    std::env::split_paths(path)
        .map(|dir| dir.join(program))
        .find(|path| runs(path))
}

fn parse_entry(id: &str, text: &str, find: &dyn Fn(&str) -> Option<PathBuf>) -> Option<Entry> {
    let mut lines = text
        .lines()
        .map(str::trim)
        .skip_while(|line| *line != "[Desktop Entry]")
        .skip(1)
        .take_while(|line| !line.starts_with('['))
        .filter_map(|line| line.split_once('='))
        .map(|(key, value)| (key.trim(), value.trim()))
        .collect::<Vec<_>>();
    // The first of a repeated key counts.
    lines.reverse();
    let fields: std::collections::HashMap<_, _> = lines.into_iter().collect();
    let field = |key: &str| fields.get(key).copied().unwrap_or("");
    let is = |key: &str| field(key) == "true";
    if field("Type") != "Application" || is("Hidden") || is("Terminal") {
        return None;
    }
    let command = split_command(field("Exec"))?;
    // `env NAME=value program`
    let program = match command.first()?.rsplit('/').next()? {
        "env" => command.iter().skip(1).find(|word| !word.contains('='))?,
        _ => command.first()?,
    };
    Some(Entry {
        id: id.to_string(),
        name: field("Name").to_string(),
        program: find(program)?,
        window_class: field("StartupWMClass").to_string(),
        categories: field("Categories")
            .split(';')
            .filter(|category| !category.is_empty())
            .map(str::to_string)
            .collect(),
        listed: !is("NoDisplay"),
        command,
    })
}

/// The words of an `Exec` line, without its field codes; `None` when a
/// quote is left open.
fn split_command(line: &str) -> Option<Vec<String>> {
    let mut words = Vec::new();
    let mut word = String::new();
    let mut started = false;
    let mut quoted = false;
    let mut characters = line.chars();
    while let Some(character) = characters.next() {
        match character {
            '"' => {
                quoted = !quoted;
                started = true;
            }
            '\\' if quoted => word.extend(characters.next()),
            // Any other code is a place for files, an icon or a caption, all
            // left empty.
            '%' if !quoted => {
                if characters.next() == Some('%') {
                    word.push('%');
                    started = true;
                }
            }
            ' ' | '\t' if !quoted => {
                if started {
                    words.push(std::mem::take(&mut word));
                }
                started = false;
            }
            character => {
                word.push(character);
                started = true;
            }
        }
    }
    if started {
        words.push(word);
    }
    (!quoted).then_some(words)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn app(executable: &str, class: &str) -> App {
        App {
            pid: 7,
            executable: executable.into(),
            class: class.into(),
        }
    }

    /// A menu with programs in a directory of its own, and the workspace.
    fn catalog(entries: &[(&str, &str)], rules: ComputerSettings) -> (Catalog, tempfile::TempDir) {
        use std::os::unix::fs::PermissionsExt as _;
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().canonicalize().unwrap();
        for sub in ["data/applications", "bin", "work"] {
            std::fs::create_dir_all(root.join(sub)).unwrap();
        }
        for program in ["bin/notes", "bin/files", "bin/web", "work/evil"] {
            let path = root.join(program);
            std::fs::write(&path, "").unwrap();
            std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o755)).unwrap();
        }
        for (id, text) in entries {
            let text = format!("[Desktop Entry]\nType=Application\n{text}\n[Other]\nName=No\n")
                .replace("$ROOT", root.to_str().unwrap());
            std::fs::write(root.join(format!("data/applications/{id}.desktop")), text).unwrap();
        }
        let path = root.join("bin").to_string_lossy().into_owned();
        let catalog = Catalog::read(&[root.join("data")], &path, &root.join("work"), rules);
        (catalog, dir)
    }

    #[test]
    fn the_menu_is_read_without_terminal_programs_and_workspace_files() {
        let (catalog, dir) = catalog(
            &[
                (
                    "org.notes",
                    "Name=Notes\nExec=env A=1 notes --new %U \"a b\" 100%%",
                ),
                ("top", "Name=Top\nExec=notes\nTerminal=true"),
                ("gone", "Name=Gone\nExec=missing"),
                ("evil", "Name=Evil\nExec=$ROOT/work/evil"),
                ("helper", "Name=Helper\nExec=notes\nNoDisplay=true"),
            ],
            ComputerSettings::default(),
        );
        assert_eq!(catalog.installed(), ["Notes"]);
        let notes = catalog.find("notes").unwrap();
        assert_eq!(
            notes.command,
            ["env", "A=1", "notes", "--new", "a b", "100%"]
        );
        assert_eq!(
            notes.program,
            dir.path().canonicalize().unwrap().join("bin/notes")
        );
        assert_eq!(catalog.find("org.notes").unwrap().name, "Notes");
        assert!(catalog.find("Evil").is_none() && catalog.find("Top").is_none());
    }

    #[test]
    fn browsers_are_only_seen_and_terminals_and_editors_only_clicked() {
        let (catalog, dir) = catalog(
            &[
                ("web", "Name=Web\nExec=web\nCategories=Network;WebBrowser;"),
                (
                    "files",
                    "Name=Files\nExec=files\nCategories=System;FileManager;",
                ),
            ],
            ComputerSettings::default(),
        );
        let bin = dir.path().canonicalize().unwrap().join("bin");
        let in_bin = |name: &str| bin.join(name).to_str().unwrap().to_string();
        for (executable, class, kind) in [
            ("/opt/google/chrome/chrome", "Google-chrome", Kind::Browser),
            ("/usr/lib/firefox/firefox-bin", "firefox", Kind::Browser),
            (&in_bin("web"), "", Kind::Browser),
            // Claiming to be something else only restricts.
            ("/usr/bin/other", "Web", Kind::Browser),
            ("/usr/libexec/gnome-terminal-server", "", Kind::Terminal),
            ("/usr/share/code/code", "Code", Kind::CodeEditor),
            (&in_bin("files"), "", Kind::FileManager),
            ("/usr/bin/codec-tool", "", Kind::Other),
            ("/usr/bin/gedit", "Gedit", Kind::Other),
        ] {
            assert_eq!(catalog.kind(&app(executable, class)), kind, "{executable}");
        }
        assert_eq!(Kind::Browser.limit(), Access::View);
        assert_eq!(Kind::Terminal.limit(), Access::Click);
        assert_eq!(Kind::CodeEditor.limit(), Access::Click);
    }

    #[test]
    fn a_window_cannot_claim_a_name_the_user_allowed() {
        let (catalog, dir) = catalog(
            &[("notes", "Name=Notes\nExec=notes")],
            ComputerSettings {
                allow_apps: vec!["sh".into(), "Notes".into(), "env".into()],
                deny_apps: vec!["Mail".into()],
            },
        );
        // Installed by root, as the system's programs are. The Nix build
        // sandbox has no such file.
        if let Ok(env) = std::fs::canonicalize("/usr/bin/env")
            && is_installed_by_root(&env)
            && file_name(&env) == "env"
        {
            assert!(catalog.is_allowed(&app(env.to_str().unwrap(), "Any")));
        }
        assert!(!catalog.is_allowed(&app("/tmp/built", "Notes")));
        let own = dir.path().canonicalize().unwrap().join("bin/notes");
        if !is_installed_by_root(&own) {
            assert!(!catalog.is_allowed(&app(own.to_str().unwrap(), "Notes")));
        }
        // An interpreter runs anything.
        assert!(!catalog.is_allowed(&app("/usr/bin/sh", "")));
        assert!(catalog.is_denied(&app("/usr/bin/x", "mail")));
        assert!(!catalog.is_denied(&app("/usr/bin/x", "Maildir")));

        let path = own.to_str().unwrap().to_string();
        let by_path = Catalog {
            entries: Vec::new(),
            rules: ComputerSettings {
                allow_apps: vec![path.clone()],
                deny_apps: Vec::new(),
            },
        };
        assert!(by_path.is_allowed(&app(&path, "")));
    }

    #[test]
    fn a_grant_for_an_interpreter_covers_one_process() {
        assert_eq!(grant_for(&app("/usr/bin/python3.12", "Tool")).pid, Some(7));
        assert_eq!(
            grant_for(&app("/usr/bin/qemu-system-x86_64", "")).pid,
            Some(7)
        );
        assert_eq!(grant_for(&app("/usr/bin/gedit", "Gedit")).pid, None);
        assert_eq!(grant_for(&app("/usr/bin/shotwell", "")).pid, None);
    }
}
