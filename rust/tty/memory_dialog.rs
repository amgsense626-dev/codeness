//! `/memory`'s LocalJSX dialog.
//!
//! Port of `src/commands/memory/memory.tsx` and
//! `src/components/memory/MemoryFileSelector.tsx`. The dialog owns two
//! toggle rows (`Auto-memory`, and `Auto-dream` while auto-memory is on)
//! and one row per memory file. File rows open the selected path in the
//! caller's editor; the editor invocation itself deliberately stays outside
//! this module.

use std::{
    collections::HashSet,
    fs,
    io::{self, Error, ErrorKind},
    path::{Path, PathBuf},
};

use crate::tty::theme::Theme;

use super::{OverlayKey, picker_frame, picker_styles, ui};

pub const LEARN_MORE_URL: &str = "https://code.claude.com/docs/en/memory";
pub const CANCELLED_MESSAGE: &str = "Cancelled memory editing";

const AUTO_MEMORY_KEY: &str = "autoMemoryEnabled";
const AUTO_DREAM_KEY: &str = "autoDreamEnabled";
const PROJECT_MEMORY_LABEL: &str = "Project memory";
const USER_MEMORY_LABEL: &str = "User memory";
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
const PROJECT_MEMORY_DISPLAY: &str = "./CLAUDE.md";
const USER_MEMORY_DISPLAY: &str = "~/.claude/CLAUDE.md";

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum MemoryDialogOutcome {
    Redraw,
    Open(PathBuf),
    OpenFolder(PathBuf),
    ToggleAutoMemory(bool),
    ToggleAutoDream(bool),
    Close(String),
    Ignore,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Focus {
    AutoMemory,
    AutoDream,
    File(usize),
}

#[derive(Clone, Debug, PartialEq, Eq)]
struct MemoryEntry {
    path: PathBuf,
    label: String,
    detail: String,
    exists: bool,
    nested: bool,
}

impl MemoryEntry {
    fn new(path: PathBuf, label: impl Into<String>, detail: impl Into<String>) -> Self {
        let exists = path.is_file();
        let nested = false;
        Self {
            path,
            label: label.into(),
            detail: detail.into(),
            exists,
            nested,
        }
    }
}

#[derive(Clone, Debug)]
pub struct MemoryDialogState {
    project: PathBuf,
    config_home: PathBuf,
    auto_memory_enabled: bool,
    auto_dream_enabled: bool,
    show_dream_row: bool,
    files: Vec<MemoryEntry>,
    auto_memory_path: PathBuf,
    focus: Focus,
}

#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
impl MemoryDialogState {
    pub fn load(project: &Path, config_home: Option<&Path>) -> Self {
        let project = project.to_path_buf();
        let config_home = config_home
            .map(Path::to_path_buf)
            .or_else(crate::config::codeness_home)
            .unwrap_or_else(|| project.join(".claude"));
        let settings = read_settings(&config_home);
        let auto_memory_enabled = setting_bool(&settings, AUTO_MEMORY_KEY).unwrap_or(true);
        let auto_dream_enabled = setting_bool(&settings, AUTO_DREAM_KEY).unwrap_or(false);

        let project_memory_path = project.join("CLAUDE.md");
        let user_memory_path = config_home.join("CLAUDE.md");
        let project_detail = if project_is_in_git_repo(&project) {
            "Checked in at ./CLAUDE.md"
        } else {
            "Saved in ./CLAUDE.md"
        };
        let mut files = vec![
            MemoryEntry::new(
                project_memory_path.clone(),
                PROJECT_MEMORY_LABEL,
                project_detail,
            ),
            MemoryEntry::new(
                user_memory_path.clone(),
                USER_MEMORY_LABEL,
                format!("Saved in {USER_MEMORY_DISPLAY}"),
            ),
        ];
        files.extend(custom_memory_files(
            &project,
            &config_home,
            [&project_memory_path, &user_memory_path],
        ));
        let auto_memory_path = auto_memory_path(&project, &config_home);

        Self {
            project,
            config_home,
            auto_memory_enabled,
            auto_dream_enabled,
            show_dream_row: auto_memory_enabled,
            files,
            auto_memory_path,
            focus: Focus::File(0),
        }
    }

    #[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
    pub fn auto_memory_enabled(&self) -> bool {
        self.auto_memory_enabled
    }

    pub fn auto_dream_enabled(&self) -> bool {
        self.auto_dream_enabled
    }

    pub fn project_memory_path(&self) -> PathBuf {
        self.project.join("CLAUDE.md")
    }

    pub fn user_memory_path(&self) -> PathBuf {
        self.config_home.join("CLAUDE.md")
    }

    pub fn focused_path(&self) -> Option<&Path> {
        match self.focus {
            Focus::File(index) => self.files.get(index).map(|entry| entry.path.as_path()),
            Focus::AutoMemory | Focus::AutoDream => None,
        }
    }

    pub fn apply(&mut self, key: OverlayKey) -> MemoryDialogOutcome {
        match key {
            OverlayKey::Up | OverlayKey::Char('k') => self.move_up(),
            OverlayKey::Down | OverlayKey::Char('j') => self.move_down(),
            OverlayKey::Submit => match self.focus {
                Focus::AutoMemory => {
                    self.auto_memory_enabled = !self.auto_memory_enabled;
                    MemoryDialogOutcome::ToggleAutoMemory(self.auto_memory_enabled)
                }
                Focus::AutoDream if self.show_dream_row => {
                    self.auto_dream_enabled = !self.auto_dream_enabled;
                    MemoryDialogOutcome::ToggleAutoDream(self.auto_dream_enabled)
                }
                Focus::AutoDream => MemoryDialogOutcome::Ignore,
                Focus::File(index) => match self.files.get(index) {
                    Some(entry) => MemoryDialogOutcome::Open(entry.path.clone()),
                    None if index == self.files.len() && self.auto_memory_enabled => {
                        MemoryDialogOutcome::OpenFolder(self.auto_memory_path.clone())
                    }
                    None => MemoryDialogOutcome::Ignore,
                },
            },
            OverlayKey::Cancel => MemoryDialogOutcome::Close(CANCELLED_MESSAGE.to_owned()),
            _ => MemoryDialogOutcome::Ignore,
        }
    }

    fn move_up(&mut self) -> MemoryDialogOutcome {
        self.focus = match self.focus {
            Focus::AutoMemory => Focus::AutoMemory,
            Focus::AutoDream => Focus::AutoMemory,
            Focus::File(0) if self.show_dream_row => Focus::AutoDream,
            Focus::File(0) => Focus::AutoMemory,
            Focus::File(index) => Focus::File(index - 1),
        };
        MemoryDialogOutcome::Redraw
    }

    fn move_down(&mut self) -> MemoryDialogOutcome {
        self.focus = match self.focus {
            Focus::AutoMemory if self.show_dream_row => Focus::AutoDream,
            Focus::AutoMemory => Focus::File(0),
            Focus::AutoDream => Focus::File(0),
            Focus::File(index) if index + 1 < self.files.len() => Focus::File(index + 1),
            Focus::File(index) if index + 1 == self.files.len() && self.show_dream_row => {
                Focus::File(index + 1)
            }
            Focus::File(index) => Focus::File(index),
        };
        MemoryDialogOutcome::Redraw
    }

    pub fn render(&self, width: u16, theme: &Theme) -> ui::Rendered {
        use ratatui::{
            style::{Modifier, Style},
            text::{Line, Span},
        };

        let (subtle, highlight, selected) = picker_styles(theme);
        let normal = Style::default();
        let mut lines = vec![
            Line::from(Span::styled(
                "Memory".to_owned(),
                highlight.add_modifier(Modifier::BOLD),
            )),
            Line::default(),
        ];

        let auto_memory_focused = self.focus == Focus::AutoMemory;
        lines.push(Line::from(vec![
            Span::styled(if auto_memory_focused { "❯ " } else { "  " }, selected),
            Span::styled(
                format!(
                    "Auto-memory: {}",
                    if self.auto_memory_enabled {
                        "on"
                    } else {
                        "off"
                    }
                ),
                if auto_memory_focused {
                    selected
                } else {
                    normal
                },
            ),
        ]));

        if self.show_dream_row {
            let auto_dream_focused = self.focus == Focus::AutoDream;
            let last_consolidated =
                crate::auto_dream::read_last_consolidated_at(&self.auto_memory_path);
            let status = if last_consolidated > 0 {
                let now = std::time::SystemTime::now()
                    .duration_since(std::time::UNIX_EPOCH)
                    .map(|duration| duration.as_millis() as i64)
                    .unwrap_or(0);
                format!(
                    " · last ran {}",
                    crate::tty::resume_task::format_relative_time_narrow(
                        (last_consolidated - now) / 1000
                    )
                )
            } else {
                " · never".to_owned()
            };
            let run_hint = if self.auto_dream_enabled {
                " · /dream to run"
            } else {
                ""
            };
            lines.push(Line::from(vec![
                Span::styled(if auto_dream_focused { "❯ " } else { "  " }, selected),
                Span::styled(
                    format!(
                        "Auto-dream: {}",
                        if self.auto_dream_enabled { "on" } else { "off" }
                    ),
                    if auto_dream_focused { selected } else { normal },
                ),
                Span::styled(format!("{status}{run_hint}"), subtle),
            ]));
        }

        lines.push(Line::default());
        let option_count = self.files.len() + usize::from(self.auto_memory_enabled);
        let number_width = option_count.to_string().len().max(1);
        for (index, entry) in self.files.iter().enumerate() {
            let focused = self.focus == Focus::File(index);
            let pointer = if focused { "❯ " } else { "  " };
            let number = format!("{}.", index + 1);
            let label = if entry.nested {
                entry.label.clone()
            } else if entry.exists {
                entry.label.clone()
            } else {
                entry.label.clone()
            };
            let mut spans = vec![
                Span::styled(pointer, selected),
                Span::styled(
                    format!("{number:<number_width$} "),
                    if focused { selected } else { normal },
                ),
                Span::styled(
                    format!("{label:<25}"),
                    if focused { selected } else { normal },
                ),
            ];
            if !entry.detail.is_empty() {
                spans.push(Span::styled(entry.detail.clone(), subtle));
            } else {
                spans.pop();
                spans.push(Span::styled(label, if focused { selected } else { normal }));
            }
            lines.push(Line::from(spans));
        }
        if self.auto_memory_enabled {
            let focused = self.focus == Focus::File(self.files.len());
            let pointer = if focused { "❯ " } else { "  " };
            lines.push(Line::from(vec![
                Span::styled(pointer, selected),
                Span::styled(
                    format!("{:<number_width$} ", format!("{option_count}.")),
                    if focused { selected } else { normal },
                ),
                Span::styled(
                    "Open auto-memory folder".to_owned(),
                    if focused { selected } else { normal },
                ),
            ]));
        }

        lines.push(Line::default());
        lines.push(Line::from(Span::styled(
            format!("Learn more: {LEARN_MORE_URL}"),
            subtle,
        )));
        lines.push(Line::default());
        lines.push(Line::from(Span::styled(
            "Enter to confirm · Esc to cancel".to_owned(),
            subtle,
        )));
        picker_frame(lines, width)
    }
}

pub fn prepare_memory_file(path: &Path) -> io::Result<()> {
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent)?;
    }
    match fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(path)
    {
        Ok(_) => Ok(()),
        Err(error) if error.kind() == ErrorKind::AlreadyExists => Ok(()),
        Err(error) => Err(error),
    }
}

pub fn save_auto_memory_enabled(config_home: &Path, enabled: bool) -> io::Result<()> {
    save_setting_bool(config_home, AUTO_MEMORY_KEY, enabled)
}

pub fn save_auto_dream_enabled(config_home: &Path, enabled: bool) -> io::Result<()> {
    save_setting_bool(config_home, AUTO_DREAM_KEY, enabled)
}

fn save_setting_bool(config_home: &Path, key: &str, enabled: bool) -> io::Result<()> {
    let path = config_home.join("settings.json");
    fs::create_dir_all(config_home)?;
    crate::config::update_public_settings_document(&path, |object| {
        object.insert(key.to_owned(), serde_json::Value::Bool(enabled));
        Ok(())
    })
    .map_err(|error| Error::new(ErrorKind::Other, error))
}

fn read_settings(config_home: &Path) -> serde_json::Value {
    let path = config_home.join("settings.json");
    crate::config::read_public_config_bytes(&path)
        .ok()
        .flatten()
        .and_then(|bytes| String::from_utf8(bytes).ok())
        .and_then(|text| serde_json::from_str(&text).ok())
        .unwrap_or_else(|| serde_json::Value::Object(serde_json::Map::new()))
}

fn setting_bool(settings: &serde_json::Value, key: &str) -> Option<bool> {
    settings.get(key).and_then(serde_json::Value::as_bool)
}

fn custom_memory_files<'a>(
    project: &Path,
    config_home: &Path,
    reserved: impl IntoIterator<Item = &'a PathBuf>,
) -> Vec<MemoryEntry> {
    let mut seen = reserved.into_iter().cloned().collect::<HashSet<_>>();
    let mut candidates = vec![
        project.join("CLAUDE.local.md"),
        project.join(".claude").join("CLAUDE.md"),
        project.join(".codeness").join("CLAUDE.md"),
    ];
    candidates.extend(markdown_files(&project.join(".claude").join("rules")));
    candidates.extend(markdown_files(&project.join(".codeness").join("rules")));
    candidates.extend(markdown_files(&config_home.join("rules")));

    let mut entries = candidates
        .into_iter()
        .filter(|path| path.is_file())
        .filter(|path| seen.insert(path.clone()))
        .filter_map(|path| {
            let display = custom_display(project, config_home, &path)?;
            let mut entry = MemoryEntry::new(path, display.clone(), String::new());
            entry.nested = true;
            Some(entry)
        })
        .collect::<Vec<_>>();
    entries.sort_by(|left, right| left.label.cmp(&right.label));
    entries
}

fn auto_memory_path(project: &Path, config_home: &Path) -> PathBuf {
    if let Ok(override_path) = std::env::var("CLAUDE_COWORK_MEMORY_PATH_OVERRIDE") {
        let override_path = override_path.trim();
        if !override_path.is_empty() {
            return PathBuf::from(override_path);
        }
    }
    config_home
        .join("projects")
        .join(crate::session::sanitize_path(&project.to_string_lossy()))
        .join("memory")
}

fn project_is_in_git_repo(project: &Path) -> bool {
    project.ancestors().any(|dir| dir.join(".git").exists())
}

fn markdown_files(directory: &Path) -> Vec<PathBuf> {
    let Ok(entries) = fs::read_dir(directory) else {
        return Vec::new();
    };
    let mut files = entries
        .flatten()
        .map(|entry| entry.path())
        .filter(|path| {
            path.is_file()
                && path
                    .extension()
                    .is_some_and(|extension| extension.eq_ignore_ascii_case("md"))
        })
        .collect::<Vec<_>>();
    files.sort();
    files
}

fn custom_display(project: &Path, config_home: &Path, path: &Path) -> Option<String> {
    if let Ok(relative) = path.strip_prefix(project) {
        return Some(format!(
            "./{}",
            relative.to_string_lossy().replace('\\', "/")
        ));
    }
    let relative = path.strip_prefix(config_home).ok()?;
    Some(format!(
        "~/.claude/{}",
        relative.to_string_lossy().replace('\\', "/")
    ))
}

#[cfg(test)]
mod settings_document_tests {
    use super::{
        AUTO_DREAM_KEY, AUTO_MEMORY_KEY, read_settings, save_auto_dream_enabled,
        save_auto_memory_enabled,
    };
    use std::sync::{Arc, Barrier};

    #[test]
    fn independent_memory_settings_updates_preserve_unrelated_and_each_other_fields() {
        let directory = tempfile::tempdir().expect("memory settings directory");
        std::fs::write(
            directory.path().join("settings.json"),
            br#"{"theme":"dark","unknownSetting":{"retained":true}}"#,
        )
        .expect("write initial settings");

        let barrier = Arc::new(Barrier::new(3));
        let first_home = directory.path().to_path_buf();
        let first_barrier = Arc::clone(&barrier);
        let first = std::thread::spawn(move || {
            first_barrier.wait();
            for _ in 0..20 {
                save_auto_memory_enabled(&first_home, true).expect("save auto memory");
            }
        });
        let second_home = directory.path().to_path_buf();
        let second_barrier = Arc::clone(&barrier);
        let second = std::thread::spawn(move || {
            second_barrier.wait();
            for _ in 0..20 {
                save_auto_dream_enabled(&second_home, true).expect("save auto dream");
            }
        });
        barrier.wait();
        first.join().expect("join auto-memory writer");
        second.join().expect("join auto-dream writer");

        let settings = read_settings(directory.path());
        assert_eq!(settings["theme"], "dark");
        assert_eq!(settings["unknownSetting"]["retained"], true);
        assert_eq!(settings[AUTO_MEMORY_KEY], true);
        assert_eq!(settings[AUTO_DREAM_KEY], true);
    }

    #[test]
    fn oversized_memory_settings_are_ignored_by_reader_and_preserved_by_writer() {
        let directory = tempfile::tempdir().expect("memory settings directory");
        let path = directory.path().join("settings.json");
        let sparse = std::fs::File::create(&path).expect("create settings");
        sparse
            .set_len(crate::config::MAX_PUBLIC_CONFIG_BYTES + 1)
            .expect("grow settings past the config cap");
        drop(sparse);
        assert_eq!(
            read_settings(directory.path()),
            serde_json::Value::Object(serde_json::Map::new())
        );
        assert!(save_auto_memory_enabled(directory.path(), true).is_err());
        assert_eq!(
            std::fs::metadata(&path).unwrap().len(),
            crate::config::MAX_PUBLIC_CONFIG_BYTES + 1
        );
    }
}
