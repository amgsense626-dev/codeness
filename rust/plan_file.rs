//! The text-mode `/plan` command and its editor handoff.
//!
//! `rust/plans.rs` owns the plan-file store: directory resolution, slug
//! spelling, read/write, resume restore and fork copy. This module is the
//! missing caller that `src/commands/plan/plan.tsx:64-121` gives the REPL:
//!
//! * not in plan mode -> enable it and, when a description was typed, let the
//!   caller submit that description as the next prompt
//!   (`plan.tsx:72-91`, `shouldQuery: true`);
//! * already in plan mode with no plan file -> "Already in plan mode. No plan
//!   written yet." (`plan.tsx:95-100`);
//! * already in plan mode, `/plan open` -> hand `planPath` to the external
//!   editor (`plan.tsx:102-111`);
//! * already in plan mode otherwise -> render "Current Plan", the path, the
//!   file contents and — when `getExternalEditor()` answers — legacy's
//!   `"/plan open" to edit this plan in <editor>` hint (`plan.tsx:113-119`).
//!
//! The editor arm cannot use Ink's alternate-screen handoff in text mode, so
//! production delegates to [`crate::commands::open_file_in_external_editor`],
//! whose GUI/terminal split is already ported and tested. Tests must never
//! launch a real editor: [`EditorHandoff`] is the seam, [`RecordingHandoff`]
//! records the exact path that would be opened, and the
//! [`OPEN_RECORD_ENV`] escape hatch lets the black-box fixture run the real
//! binary, record the target to a file and assert it without spawning an
//! editor.

use std::fs::OpenOptions;
use std::io::Write;
use std::path::{Path, PathBuf};

use crate::permissions::PlanModeState;
use crate::plans;
use crate::session_jsonl::TranscriptEntry;
use crate::words::Rng;

/// Test-only seam: when set, [`ExternalEditor::open`] appends the plan path to
/// this file instead of launching a process. Never read by legacy; the name is
/// deliberately `CODENESS_`-prefixed so it cannot collide with `$EDITOR` or a
/// legacy variable. The fixture asserts the launch target through this file,
/// which is why no test opens a real editor.
pub const OPEN_RECORD_ENV: &str = "CODENESS_PLAN_OPEN_RECORD";

/// Where a resumed or fresh session found its plan slug.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum PlanSlugSource {
    /// `metadata.plan_slug` from the Rust session file.
    Session,
    /// The first `slug` recorded on a transcript entry (`getSlugFromLog`,
    /// `plans.ts:149-151`).
    Transcript,
    /// `getPlanSlug()`'s lazy generation for a session with no recorded slug
    /// (`plans.ts:32-49`).
    Fresh,
}

/// The slug and the file it names after resume/fork/fresh-session resolution.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ResolvedPlan {
    pub slug: String,
    pub path: PathBuf,
    pub file_exists: bool,
    pub source: PlanSlugSource,
}

/// `copyPlanForResume` / lazy `getPlanSlug` in one answer.
///
/// Legacy's `copyPlanForResume` reads the slug from the transcript first
/// (`getSlugFromLog`, `plans.ts:164-171`). The Rust session's
/// `metadata.plan_slug` is a native fallback for a transcript that recorded no
/// slug; it must not outrank a transcript slug, or a resumed legacy session
/// would select a different plan file than legacy when the two disagree. A
/// session with neither gets a fresh word slug.
///
/// The metadata arm still goes through [`plans::restore_plan_file`], so a
/// remote session whose recorded plan file is missing recovers it from the
/// transcript exactly as [`plans::plan_for_resume`] does. `remote` is the only
/// switch — a local session never invents a missing plan file
/// (`plans.ts:189-191`).
pub fn resolve_plan_for_session<R: Rng>(
    plans_dir: &Path,
    metadata_slug: Option<&str>,
    transcript: &[TranscriptEntry],
    remote: bool,
    rng: &mut R,
) -> ResolvedPlan {
    if let Some(resumed) = plans::plan_for_resume(plans_dir, transcript, remote) {
        return ResolvedPlan {
            slug: resumed.slug.clone(),
            path: plans::plan_file_path(plans_dir, &resumed.slug, None),
            file_exists: resumed.file_exists,
            source: PlanSlugSource::Transcript,
        };
    }
    if let Some(slug) = metadata_slug.filter(|slug| !slug.is_empty()) {
        let path = plans::plan_file_path(plans_dir, slug, None);
        return ResolvedPlan {
            file_exists: plans::restore_plan_file(plans_dir, slug, transcript, remote),
            slug: slug.to_owned(),
            path,
            source: PlanSlugSource::Session,
        };
    }
    let slug = plans::unique_plan_slug(plans_dir, rng);
    let path = plans::plan_file_path(plans_dir, &slug, None);
    ResolvedPlan {
        file_exists: path.exists(),
        slug,
        path,
        source: PlanSlugSource::Fresh,
    }
}

/// What fork resolution produced.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ForkedPlan {
    pub slug: String,
    pub path: PathBuf,
    /// Whether the source plan was copied to the new slug. A source that never
    /// wrote a plan is not an error: legacy's `copyFile` ENOENT arm answers
    /// `false` and the fork simply starts with no plan (`plans.ts:254-263`).
    pub copied: bool,
}

/// `copyPlanForFork()` (`plans.ts:239-264`): a new slug for the fork, never the
/// source's, so the two sessions cannot clobber one file.
pub fn plan_for_fork<R: Rng>(
    plans_dir: &Path,
    source_slug: Option<&str>,
    transcript: &[TranscriptEntry],
    rng: &mut R,
) -> ForkedPlan {
    let slug = plans::unique_plan_slug(plans_dir, rng);
    // `copyPlanForFork` uses `getSlugFromLog` (`plans.ts:243-246`): the
    // transcript slug wins; the caller's live slug is only a fallback for a
    // source transcript that recorded none (the Rust-native branch path).
    let source = plans::slug_from_transcript(transcript).or_else(|| {
        source_slug
            .filter(|slug| !slug.is_empty())
            .map(str::to_owned)
    });
    let copied = source
        .as_deref()
        .is_some_and(|source| plans::copy_plan_for_fork(plans_dir, source, &slug));
    ForkedPlan {
        path: plans::plan_file_path(plans_dir, &slug, None),
        slug,
        copied,
    }
}

/// The `/plan` statement the caller must execute.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum PlanRequest {
    /// `/plan` was typed outside plan mode; `query` is legacy's
    /// `shouldQuery` — true only for a non-empty description other than
    /// `open` (`plan.tsx:83-90`).
    Enable { query: bool },
    /// Already in plan mode, but there is no plan content to show or open.
    NoPlan { path: Option<PathBuf> },
    /// Already in plan mode: show the current plan.
    Display { path: PathBuf, content: String },
    /// Already in plan mode and `/plan open` was typed.
    Open { path: PathBuf },
}

/// Legacy's `args.trim().split(/\s+/)[0] === 'open'` (`plan.tsx:103-104`): only
/// the FIRST token selects the editor, so `/plan open extra` still opens. An
/// exact `argument == "open"` comparison would send that shape to the display
/// arm instead.
pub fn is_open_argument(argument: &str) -> bool {
    argument.split_whitespace().next() == Some("open")
}

/// Resolve one `/plan [open|<description>]` invocation.
///
/// `entering` must be the mode BEFORE the action policy enabled plan mode:
/// legacy branches on `currentMode !== 'plan'` (`plan.tsx:73`), and this port's
/// dispatch enables plan mode before the handler runs.
pub fn request(state: &PlanModeState, entering: bool, argument: impl AsRef<str>) -> PlanRequest {
    let argument = argument.as_ref().trim();
    if entering {
        return PlanRequest::Enable {
            query: !argument.is_empty() && argument != "open",
        };
    }
    let Some(path) = state.plan_file_path() else {
        return PlanRequest::NoPlan { path: None };
    };
    // Legacy `getPlan()` answers `''` for an empty file and `plan.tsx:97`
    // tests `!planContent`, so an empty plan is the NoPlan arm, not a blank
    // "Current Plan" display.
    let Some(content) = plans::read_plan_file(&path).filter(|content| !content.is_empty()) else {
        return PlanRequest::NoPlan { path: Some(path) };
    };
    if is_open_argument(argument) {
        PlanRequest::Open { path }
    } else {
        PlanRequest::Display { path, content }
    }
}

/// `onDone('Enabled plan mode')` (`plan.tsx:85,89`), the one string both enable
/// arms print. A caller that renders the enable arm itself (the TUI's `/plan`
/// handler) must print these bytes rather than its own copy of the literal.
pub const ENABLE_TEXT: &str = "Enabled plan mode";

/// `getExternalEditor()` (`editor.ts:164-183`) followed by
/// `toIDEDisplayName` (`ide.ts:1214-1247`): the editor name `plan.tsx:113-115`
/// appends its hint with, or `None` when no external editor is configured.
///
/// The resolver is the already-ported one in
/// [`crate::tty::prompt_editor::external_editor`] — `$VISUAL`, then `$EDITOR`,
/// then the platform default, memoized exactly as legacy's `memoize` — so this
/// module never reads the environment itself. `to_ide_display_name` takes the
/// command legacy passes, i.e. the resolver's answer before the editor's own
/// wait flags (`code`, not `code -w`), which is why the table matches.
pub fn editor_display_name() -> Option<String> {
    crate::tty::prompt_editor::external_editor()
        .map(|editor| crate::ide::to_ide_display_name(Some(&editor.command), cfg!(windows)))
}

/// The text-mode rendering of [`request`]. `Open` carries no lines because the
/// editor handoff owns the outcome message; every other arm is exactly the
/// string legacy's `onDone` / `<PlanDisplay>` produces.
///
/// The Display arm queries the editor resolver; [`text_lines_with_editor`] is
/// the same rendering with the name supplied, so tests never depend on the
/// process environment.
///
/// The two `Enable` arms answer the SAME single line (`plan.tsx:85,89`):
/// legacy passes `shouldQuery` as an option, never as text, so there is no
/// second line to print. [`PlanRequest::Enable::query`] is the caller's signal
/// to submit the description as the next prompt, not a rendering decision.
pub fn text_lines(request: &PlanRequest) -> Vec<String> {
    text_lines_with_editor(request, editor_display_name().as_deref())
}

/// [`text_lines`] with the editor name injected.
///
/// `plan.tsx:113-115` renders the hint as `<Box marginTop={1}>` around three
/// inline `<Text>` children, so it is one line preceded by one blank row:
/// `"/plan open"` + ` to edit this plan in ` + the display name, with the
/// straight quotes and spaces legacy emits. `editor_name` is `None` when
/// `getExternalEditor()` answered nothing, and then no line is added — the
/// hint never appears on the `Enable`, `NoPlan` or `Open` arms either, because
/// legacy returns before `<PlanDisplay>` on all three.
pub fn text_lines_with_editor(request: &PlanRequest, editor_name: Option<&str>) -> Vec<String> {
    match request {
        PlanRequest::Enable { .. } => vec![ENABLE_TEXT.to_owned()],
        PlanRequest::NoPlan { .. } => {
            vec!["Already in plan mode. No plan written yet.".to_owned()]
        }
        PlanRequest::Display { path, content } => {
            let mut lines = vec![
                "Current Plan".to_owned(),
                path.to_string_lossy().into_owned(),
                String::new(),
                content.clone(),
            ];
            if let Some(editor_name) = editor_name {
                lines.push(String::new());
                lines.push(format!("\"/plan open\" to edit this plan in {editor_name}"));
            }
            lines
        }
        PlanRequest::Open { .. } => Vec::new(),
    }
}

/// Outcome of the editor arm.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum OpenOutcome {
    NoPlan { path: Option<PathBuf> },
    Opened { path: PathBuf },
    Failed { path: PathBuf, message: String },
}

/// The handoff seam. Production uses [`ExternalEditor`]; tests use
/// [`RecordingHandoff`] and never spawn a process.
pub trait EditorHandoff {
    fn open(&mut self, plan_path: &Path) -> Result<(), String>;
}

/// Records what would have been launched, exactly as `openFileInExternalEditor`
/// would receive it.
#[derive(Default, Debug)]
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
pub struct RecordingHandoff {
    pub targets: Vec<PathBuf>,
}

impl EditorHandoff for RecordingHandoff {
    fn open(&mut self, plan_path: &Path) -> Result<(), String> {
        self.targets.push(plan_path.to_path_buf());
        Ok(())
    }
}

/// Production handoff: the already-ported `openFileInExternalEditor`
/// (`src/utils/editor.ts:81-162`, `rust/commands.rs:10260`). The
/// [`OPEN_RECORD_ENV`] arm runs before any spawn and exists for the fixture.
pub struct ExternalEditor;

impl EditorHandoff for ExternalEditor {
    fn open(&mut self, plan_path: &Path) -> Result<(), String> {
        if let Some(record) = std::env::var_os(OPEN_RECORD_ENV) {
            return record_open_target(Path::new(&record), plan_path);
        }
        if crate::commands::open_file_in_external_editor(plan_path, None) {
            Ok(())
        } else {
            Err("no external editor is configured".to_owned())
        }
    }
}

fn record_open_target(record: &Path, plan_path: &Path) -> Result<(), String> {
    if let Some(parent) = record
        .parent()
        .filter(|parent| !parent.as_os_str().is_empty())
    {
        std::fs::create_dir_all(parent)
            .map_err(|error| format!("could not create {}: {error}", parent.display()))?;
    }
    let mut file = OpenOptions::new()
        .create(true)
        .append(true)
        .open(record)
        .map_err(|error| format!("could not record {}: {error}", record.display()))?;
    writeln!(file, "{}", plan_path.display())
        .map_err(|error| format!("could not record {}: {error}", record.display()))
}

/// Execute `/plan open`: read the file first, so a missing plan is legacy's
/// "No plan written yet." and never reaches the editor (`plan.tsx:95-100`).
pub fn open(state: &PlanModeState, handoff: &mut dyn EditorHandoff) -> OpenOutcome {
    let Some(path) = state.plan_file_path() else {
        return OpenOutcome::NoPlan { path: None };
    };
    // `plan.tsx:97` treats an empty file as "no plan content" (JS falsiness).
    if plans::read_plan_file(&path).is_none_or(|content| content.is_empty()) {
        return OpenOutcome::NoPlan { path: Some(path) };
    }
    match handoff.open(&path) {
        Ok(()) => OpenOutcome::Opened { path },
        Err(message) => OpenOutcome::Failed { path, message },
    }
}

/// `/plan open` through production's editor handoff.
pub fn open_in_editor(state: &PlanModeState) -> OpenOutcome {
    open(state, &mut ExternalEditor)
}























































































































































































































































































































































































































































































































































































 
