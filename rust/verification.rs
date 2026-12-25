//! Per-prompt verification evidence from settled tool calls, in execution order.
//! Only the report is serializable. Raw tool output, arguments and workspace roots
//! stay out of both the JSON result and the human-readable summary.

use crate::tools::bash_semantics::{ShellToken, parse_shell_tokens};
use crate::tools::{ToolCall, ToolResult, canonical_tool_name};
use serde::Serialize;
use std::collections::BTreeMap;
use std::path::{Component, Path, PathBuf};

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
struct Outcome {
    status: &'static str,
    reason: &'static str,
}

impl Outcome {
    const fn new(status: &'static str, reason: &'static str) -> Self {
        Self { status, reason }
    }
}

const PENDING: Outcome = Outcome::new("pending", "unverified");
const PARTIAL: Outcome = Outcome::new("pending", "partial");
const FAILED: Outcome = Outcome::new("failed", "check_failed");
const PASSED: Outcome = Outcome::new("passed", "checks_passed");
const SKIPPED: Outcome = Outcome::new("skipped", "user_requested");
const DENIED: Outcome = Outcome::new("blocked", "permission_denied");

#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
struct Revision {
    path: String,
    version: usize,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
struct Change {
    #[serde(flatten)]
    revision: Revision,
    status: &'static str,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
struct Check {
    kind: &'static str,
    command: String,
    #[serde(flatten)]
    outcome: Outcome,
    exit_code: Option<i32>,
    scope: Vec<Revision>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub(crate) struct VerificationReport {
    #[serde(flatten)]
    outcome: Outcome,
    changes: Vec<Change>,
    checks: Vec<Check>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    denied_paths: Vec<String>,
}

struct FileState {
    revision: Revision,
    // A retry of the same check or a new revision supersedes its old failure.
    latest: BTreeMap<String, Outcome>,
}

impl FileState {
    fn outcome(&self, skip: bool) -> Outcome {
        if self.latest.is_empty() {
            return if skip { SKIPPED } else { PENDING };
        }
        if self.latest.values().any(|outcome| *outcome == FAILED) {
            return FAILED;
        }
        self.latest
            .values()
            .copied()
            .find(|outcome| outcome.status == "blocked")
            .unwrap_or(PASSED)
    }
}

pub(crate) struct VerificationTracker {
    root: PathBuf,
    skip: bool,
    files: BTreeMap<PathBuf, FileState>,
    denied: BTreeMap<PathBuf, String>,
    checks: Vec<Check>,
    redactions: usize,
}

impl VerificationTracker {
    pub(crate) fn new(root: &Path, skip: bool) -> Self {
        Self {
            root: normalized(Path::new(""), &root.to_string_lossy()),
            skip,
            files: BTreeMap::new(),
            denied: BTreeMap::new(),
            checks: Vec::new(),
            redactions: 0,
        }
    }

    /// Apply an explicit change to the user's verification preference while
    /// preserving edit revisions and all settled check and denial evidence.
    pub(crate) fn set_user_skipped(&mut self, skipped: bool) {
        self.skip = skipped;
    }

    /// Update the workspace used to resolve relative tool paths and classify
    /// project-wide checks. A worktree can change the active root during one
    /// prompt, so keeping the initial root would make later edits appear
    /// outside the workspace and prevent their checks from receiving scope.
    /// Existing revisions retain their recorded absolute keys and labels.
    pub(crate) fn set_workspace_root(&mut self, root: &Path) {
        self.root = normalized(Path::new(""), &root.to_string_lossy());
    }

    pub(crate) fn observe(&mut self, call: &ToolCall, result: &ToolResult) {
        if call.id != result.id {
            return;
        }
        match canonical_tool_name(&call.name) {
            "Edit" | "MultiEdit" | "Write" | "NotebookEdit" => self.edit(call, result),
            "Bash" | "PowerShell" if !self.files.is_empty() => self.check(call, result),
            // All current LSP operations are navigation or symbol lookups.
            _ => {}
        }
    }

    /// Record a structured permission rejection without interpreting its
    /// presentation text. Rejected edits and recognized checks block the
    /// associated file revisions without pretending either operation ran.
    pub(crate) fn observe_permission_denial(&mut self, call: &ToolCall) {
        match canonical_tool_name(&call.name) {
            "Edit" | "MultiEdit" | "Write" | "NotebookEdit" => {
                let Some(raw) = call.input["file_path"]
                    .as_str()
                    .or_else(|| call.input["notebook_path"].as_str())
                else {
                    return;
                };
                let path = normalized(&self.root, raw);
                let key = path_key(&path);
                let mut label = display_path(&self.root, &path);
                if label == "[redacted]" {
                    label = self
                        .files
                        .get(&key)
                        .map(|file| &file.revision.path)
                        .or_else(|| self.denied.get(&key))
                        .cloned()
                        .unwrap_or_else(|| {
                            self.redactions += 1;
                            format!("[redacted]#{}", self.redactions)
                        });
                }
                self.denied.insert(key, label);
            }
            "Bash" | "PowerShell" if !self.files.is_empty() => {
                self.check(
                    call,
                    &ToolResult::failure(&call.id, "Permission denied by policy."),
                );
            }
            _ => {}
        }
    }

    /// Invalidate live check outcomes after a PostToolUse hook has settled.
    ///
    /// A hook runs after the tool result was observed and may edit any file in
    /// the workspace. The tracker cannot identify those writes from the hook
    /// result, so retaining a passed `latest` outcome could report evidence for
    /// content that no longer exists. Keep the edit revisions and historical
    /// check records for diagnostics, but require every tracked change to be
    /// checked again.
    pub(crate) fn invalidate_after_post_tool_hook(&mut self) {
        for file in self.files.values_mut() {
            file.latest.clear();
        }
    }

    fn edit(&mut self, call: &ToolCall, result: &ToolResult) {
        let Some(raw) = call.input["file_path"]
            .as_str()
            .or_else(|| call.input["notebook_path"].as_str())
        else {
            return;
        };
        let path = normalized(&self.root, raw);
        let key = path_key(&path);
        // Keep distinct redacted paths distinguishable within this prompt.
        let mut label = display_path(&self.root, &path);
        if label == "[redacted]" {
            label = self
                .files
                .get(&key)
                .map(|file| &file.revision.path)
                .or_else(|| self.denied.get(&key))
                .cloned()
                .unwrap_or_else(|| {
                    self.redactions += 1;
                    format!("[redacted]#{}", self.redactions)
                });
        }
        if result.is_error {
            if failure_outcome(&result.content) == DENIED {
                self.denied.insert(key, label);
            }
            return;
        }
        self.denied.remove(&key);
        let file = self.files.entry(key).or_insert_with(|| FileState {
            revision: Revision {
                path: label,
                version: 0,
            },
            latest: BTreeMap::new(),
        });
        file.revision.version += 1;
        file.latest.clear();
    }

    fn check(&mut self, call: &ToolCall, result: &ToolResult) {
        let Some(command) = call.input["command"].as_str() else {
            return;
        };
        // A task id confirms dispatch only. The output of an interrupted or
        // backgrounded command doesn't establish a successful foreground exit.
        if call.input["run_in_background"] == true
            || result.data.as_ref().is_some_and(|data| {
                data["interrupted"] == true
                    || data["backgroundTaskId"].is_string()
                    || data["assistantAutoBackgrounded"] == true
                    || data["backgroundedByUser"] == true
            })
        {
            return;
        }
        let (outcome, exit_code) = if result.is_error {
            let exit = result
                .content
                .lines()
                .next()
                .and_then(|line| line.strip_prefix("Exit code "))
                .and_then(|code| code.trim().parse().ok());
            (failure_outcome(&result.content), exit)
        } else {
            // The recognized runners use the shell tools' ordinary semantics:
            // a nonzero exit produces an error with an "Exit code N" prefix.
            (PASSED, Some(0))
        };
        let Some(plan) = classify(&self.root, command, &call.name, outcome) else {
            return;
        };
        // A standalone check.py can be associated with a single edited Python
        // file beside it. Multiple candidates require a more specific check.
        if matches!(&plan.targets, Targets::PythonDirectory(_))
            && outcome == PASSED
            && self
                .files
                .keys()
                .filter(|path| plan.targets.includes(&self.root, path))
                .nth(1)
                .is_some()
        {
            return;
        }
        let mut scope = Vec::new();
        for (path, file) in &mut self.files {
            if plan.targets.includes(&self.root, path) {
                file.latest.insert(command.to_owned(), outcome);
                scope.push(file.revision.clone());
            }
        }
        if !scope.is_empty() {
            self.checks.push(Check {
                kind: plan.kind,
                command: plan.label,
                outcome,
                exit_code,
                scope,
            });
        }
    }

    fn outcome(&self) -> Option<Outcome> {
        if !self.denied.is_empty() {
            return Some(DENIED);
        }
        let mut overall: Option<Outcome> = None;
        for file in self.files.values() {
            let next = file.outcome(self.skip);
            if next == FAILED {
                return Some(FAILED);
            }
            overall = Some(match overall {
                Some(current) if current.status == "blocked" => current,
                Some(_) if next.status == "blocked" => next,
                Some(current) if current != next => PARTIAL,
                _ => next,
            });
        }
        overall
    }

    pub(crate) fn needs_reminder(&self) -> bool {
        !self.skip && matches!(self.outcome(), Some(PENDING | PARTIAL | FAILED))
    }

    /// Only the current revision of a single unchecked visual file qualifies.
    /// The normalized key retains the extension even when the report redacts it.
    pub(crate) fn pending_single_visual(&self) -> bool {
        if self.files.len() != 1 || self.outcome() != Some(PENDING) {
            return false;
        }
        self.files
            .keys()
            .next()
            .and_then(|path| path.extension()?.to_str())
            .is_some_and(|extension| {
                ["html", "htm", "svg"]
                    .iter()
                    .any(|expected| extension.eq_ignore_ascii_case(expected))
            })
    }

    pub(crate) fn report(&self) -> Option<VerificationReport> {
        Some(VerificationReport {
            outcome: self.outcome()?,
            changes: self
                .files
                .values()
                .map(|file| Change {
                    revision: file.revision.clone(),
                    status: file.outcome(self.skip).status,
                })
                .collect(),
            checks: self.checks.clone(),
            denied_paths: self.denied.values().cloned().collect(),
        })
    }
}

fn failure_outcome(content: &str) -> Outcome {
    let text = content.to_ascii_lowercase();
    let contains = |markers: &[&str]| markers.iter().any(|marker| text.contains(marker));
    if contains(&[
        "requested permissions to",
        "permission denied",
        "has been denied",
        "denied by permission",
        "tool use was rejected",
    ]) {
        DENIED
    } else if contains(&[
        "tool process timed out",
        "command timed out",
        "timeout exceeded",
    ]) {
        Outcome::new("blocked", "timeout")
    } else if contains(&[
        "modulenotfounderror:",
        "no module named",
        "cannot find module",
        "cannot find package",
        "command not found",
        "is not recognized as",
        "could not find executable",
        "no matching package named",
    ]) {
        Outcome::new("blocked", "missing_dependency")
    } else {
        FAILED
    }
}

// Workspace roots have been canonicalized (verbatim paths on Windows), but
// tool inputs can be ordinary absolute paths or relative to the workspace.
fn normalized(root: &Path, raw: &str) -> PathBuf {
    let raw = raw.replace('\\', "/");
    let raw = raw.strip_prefix("//?/").unwrap_or(&raw);
    let mut result = PathBuf::new();
    for part in root.join(raw).components() {
        match part {
            Component::CurDir => {}
            Component::ParentDir => {
                result.pop();
            }
            _ => result.push(part),
        }
    }
    result
}

fn path_key(path: &Path) -> PathBuf {
    if cfg!(windows) {
        PathBuf::from(path.to_string_lossy().to_lowercase())
    } else {
        path.to_owned()
    }
}

// Allow only bounded, ordinary project-relative filenames. Never fall back to
// an absolute path, embedded URL, credential assignment or terminal controls.
fn display_path(root: &Path, path: &Path) -> String {
    if let Ok(relative) = path.strip_prefix(root) {
        let name = relative.to_string_lossy().replace('\\', "/");
        let lower = name.to_ascii_lowercase();
        if !name.is_empty()
            && name.len() <= 192
            && name
                .chars()
                .all(|c| c.is_alphanumeric() || "-._/ ".contains(c))
            && ![
                "sk-",
                "ghp_",
                "github_pat_",
                "akia",
                "bearer ",
                "token",
                "password",
                "secret",
            ]
            .iter()
            .any(|marker| lower.contains(marker))
        {
            return name;
        }
    }
    "[redacted]".to_owned()
}

struct Plan {
    kind: &'static str,
    label: String,
    targets: Targets,
}

enum Targets {
    Files(Vec<PathBuf>),
    PythonDirectory(PathBuf),
    Project(&'static [&'static str]),
}

impl Targets {
    fn includes(&self, root: &Path, path: &Path) -> bool {
        let extension = path.extension().and_then(|s| s.to_str()).unwrap_or("");
        match self {
            Self::Files(paths) => paths.iter().any(|p| p == path),
            Self::PythonDirectory(dir) => {
                extension.eq_ignore_ascii_case("py") && path.parent() == Some(dir.as_path())
            }
            Self::Project(extensions) => {
                path.starts_with(path_key(root))
                    && extensions
                        .iter()
                        .any(|expected| extension.eq_ignore_ascii_case(expected))
            }
        }
    }
}

fn python_script(root: &Path, runner: &str, file: &str, outcome: Outcome) -> Option<Plan> {
    let script = normalized(root, file);
    let stem = script.file_stem()?.to_str()?;
    let subject = stem
        .strip_prefix("test_")
        .or_else(|| stem.strip_prefix("check_"))
        .or_else(|| stem.strip_suffix("_test"));
    let is_check = subject.is_some() || matches!(stem, "check" | "test" | "tests" | "verify");
    let directory = script.parent()?;
    let targets = if outcome.status == "blocked" {
        // A missing dependency or timeout can prevent even an unnamed runner
        // from completing, e.g. python missing.py. Limit it to Python changes.
        Targets::PythonDirectory(path_key(directory))
    } else if let Some(subject) = subject {
        let source = format!("{subject}.py");
        let mut files = vec![path_key(&script), path_key(&directory.join(&source))];
        if directory.ends_with("tests")
            && let Some(parent) = directory.parent()
        {
            files.push(path_key(&parent.join(source)));
        }
        Targets::Files(files)
    } else if is_check {
        Targets::PythonDirectory(path_key(directory))
    } else {
        return None;
    };
    Some(Plan {
        kind: if is_check { "test" } else { "script" },
        label: format!("{runner} {}", display_path(root, &script)),
        targets,
    })
}

fn classify(root: &Path, command: &str, tool: &str, outcome: Outcome) -> Option<Plan> {
    // A compound command can return only the final command's status. Reject
    // pipelines, expansions, redirects and globs instead of guessing coverage.
    if command.len() > 4096 || command.contains(['\n', '\r', '$', '\x60']) {
        return None;
    }
    let command = if tool == "PowerShell" {
        command.replace('\\', "/")
    } else {
        command.to_owned()
    };
    let tokens = parse_shell_tokens(&command, &|_| None).ok()?;
    let words: Vec<&str> = tokens
        .iter()
        .map(|token| match token {
            ShellToken::Str(word) => Some(word.as_str()),
            _ => None,
        })
        .collect::<Option<_>>()?;
    let (program, args) = words.split_first()?;
    let executable = Path::new(program)
        .file_name()?
        .to_str()?
        .to_ascii_lowercase();
    let runner = executable.strip_suffix(".exe").unwrap_or(&executable);
    let python = matches!(runner, "python" | "python3" | "py");
    let targeted = |kind, prefix: &str, paths: &[&str]| {
        if paths.is_empty() || paths.iter().any(|p| p.starts_with('-')) {
            return None;
        }
        let paths: Vec<_> = paths.iter().map(|p| normalized(root, p)).collect();
        let labels: Vec<_> = paths.iter().map(|p| display_path(root, p)).collect();
        Some(Plan {
            kind,
            label: format!("{prefix} {}", labels.join(" ")),
            targets: Targets::Files(paths.iter().map(|p| path_key(p)).collect()),
        })
    };
    match (runner, args) {
        (_, ["-m", "py_compile", files @ ..]) if python => {
            return targeted("syntax", &format!("{runner} -m py_compile"), files);
        }
        ("node", ["--check", file]) => return targeted("syntax", "node --check", &[*file]),
        ("rustfmt", ["--check", files @ ..]) => {
            return targeted("format", "rustfmt --check", files);
        }
        (_, [file])
            if (python || runner == "pytest") && file.to_ascii_lowercase().ends_with(".py") =>
        {
            return python_script(root, runner, file, outcome);
        }
        (_, ["-m", "pytest", file]) if python && file.to_ascii_lowercase().ends_with(".py") => {
            return python_script(root, &format!("{runner} -m pytest"), file, outcome);
        }
        _ => {}
    }

    // Only project-wide invocations with understood flags can cover a whole
    // language family. Filtered runs, help/version and dry runs stay pending.
    let (kind, extensions, flags): (_, &'static [&'static str], _) = match (runner, args) {
        ("pytest", rest) => ("test", &["py"], rest),
        (_, ["-m", "pytest" | "unittest", rest @ ..]) if python => ("test", &["py"], rest),
        ("cargo", ["test", rest @ ..]) => ("test", &["rs"], rest),
        ("cargo", ["check" | "build", rest @ ..]) => ("build", &["rs"], rest),
        ("cargo", ["clippy", rest @ ..]) => ("lint", &["rs"], rest),
        ("go", ["test", "./...", rest @ ..]) => ("test", &["go"], rest),
        ("npm" | "pnpm" | "yarn", ["test", rest @ ..] | ["run", "test", rest @ ..]) => {
            ("test", &["js", "jsx", "ts", "tsx", "mjs", "cjs"], rest)
        }
        ("npm" | "pnpm" | "yarn", ["run", "build", rest @ ..]) => {
            ("build", &["js", "jsx", "ts", "tsx", "mjs", "cjs"], rest)
        }
        _ => return None,
    };
    if !flags.iter().all(|arg| {
        matches!(
            *arg,
            "-q" | "-v"
                | "--quiet"
                | "--verbose"
                | "--locked"
                | "--offline"
                | "--all-features"
                | "--workspace"
                | "--all-targets"
        )
    }) {
        return None;
    }
    let label = std::iter::once(runner)
        .chain(args.iter().copied())
        .collect::<Vec<_>>()
        .join(" ");
    Some(Plan {
        kind,
        label,
        targets: Targets::Project(extensions),
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::{Value, json};

    fn tracker() -> VerificationTracker {
        VerificationTracker::new(Path::new("/project"), false)
    }

    fn call(name: &str, input: Value) -> ToolCall {
        ToolCall {
            id: "step".into(),
            name: name.into(),
            input,
        }
    }

    fn edit(tracker: &mut VerificationTracker, file: &str) {
        tracker.observe(
            &call("Edit", json!({"file_path": file})),
            &ToolResult::success("step", "updated"),
        );
    }

    fn command(tracker: &mut VerificationTracker, command: &str, error: Option<&str>) {
        let result = error.map_or_else(
            || ToolResult::sent("step", "", false),
            |e| ToolResult::failure("step", e),
        );
        tracker.observe(&call("Bash", json!({"command": command})), &result);
    }

    #[test]
    fn pending_single_visual_requires_one_successfully_written_visual_file() {
        for path in ["scene.HtMl", "nested/scene.htm", "secret.SVG"] {
            let mut t = tracker();
            let write = call("Write", json!({"file_path": path}));
            t.observe(&write, &ToolResult::failure("step", "write failed"));
            assert!(!t.pending_single_visual());
            t.observe(&write, &ToolResult::success("step", "created"));
            assert!(t.pending_single_visual(), "{path}");
            assert_eq!(t.outcome(), Some(PENDING));
            assert!(t.needs_reminder());
            edit(&mut t, "second.html");
            assert!(!t.pending_single_visual());
        }
        for path in ["scene.html.js", "scene.svg/README", "scene.png"] {
            let mut t = tracker();
            edit(&mut t, path);
            assert!(!t.pending_single_visual(), "{path}");
        }
    }

    #[test]
    fn pending_single_visual_respects_skip_and_permission_denials() {
        let mut t = tracker();
        edit(&mut t, "scene.svg");
        t.set_user_skipped(true);
        assert!(!t.pending_single_visual());
        t.set_user_skipped(false);
        assert!(t.pending_single_visual());
        t.observe_permission_denial(&call("Edit", json!({"file_path": "other.js"})));
        assert!(!t.pending_single_visual());
        assert_eq!(t.outcome(), Some(DENIED));
    }

    #[test]
    fn pending_single_visual_follows_the_current_revision_and_keeps_checks() {
        let mut t = tracker();
        edit(&mut t, "scene.html");
        let check = "node --check scene.html";
        command(&mut t, check, Some("Exit code 1"));
        assert!(t.needs_reminder());
        assert!(!t.pending_single_visual());
        command(&mut t, check, Some("command timed out"));
        assert!(!t.pending_single_visual());
        command(&mut t, check, None);
        assert!(!t.pending_single_visual());

        let path = if cfg!(windows) {
            "./sub/../SCENE.HTML"
        } else {
            "./sub/../scene.html"
        };
        edit(&mut t, path);
        assert!(t.pending_single_visual());
        let report = t.report().unwrap();
        assert_eq!(report.changes[0].revision.version, 2);
        assert_eq!(report.checks.len(), 3);
        assert_eq!(report.checks[0].outcome, FAILED);
        assert_eq!(report.checks[2].outcome, PASSED);
        assert!(report.checks.iter().all(|c| c.scope[0].version == 1));
    }

    #[test]
    fn navigation_symbols_and_unrelated_commands_leave_edits_pending() {
        let mut t = tracker();
        command(&mut t, "python check.py", None);
        assert_eq!(t.report(), None);
        edit(&mut t, "add.py");
        for unrelated in [
            "pwd",
            "echo 'python check.py'",
            "python unrelated.py",
            "python test_subtract.py",
            "python check.py || true",
            "pytest | cat",
            "pytest --help",
            "pytest --collect-only",
            "pytest\npwd",
            "python -m py_compile other.py",
            "cargo test",
        ] {
            command(&mut t, unrelated, None);
        }
        t.observe(
            &call("PowerShell", json!({"command": "Get-Location"})),
            &ToolResult::sent("step", "", false),
        );
        t.observe(
            &call(
                "LSP",
                json!({"operation": "documentSymbol", "filePath": "add.py"}),
            ),
            &ToolResult::success("step", "add"),
        );
        assert_eq!(t.outcome(), Some(PENDING));
        assert!(t.needs_reminder());
        assert!(t.report().unwrap().checks.is_empty());
    }

    #[test]
    fn stale_test_is_kept_with_the_original_version() {
        let mut t = tracker();
        edit(&mut t, "/project/add.py");
        command(&mut t, "python check.py", None);
        assert_eq!(t.outcome(), Some(PASSED));
        assert!(!t.needs_reminder());
        edit(&mut t, "./sub/../add.py");
        command(&mut t, "pwd", None);
        assert!(t.needs_reminder());
        let report = serde_json::to_value(t.report()).unwrap();
        assert_eq!(
            report["changes"],
            json!([{"path":"add.py", "version":2, "status":"pending"}])
        );
        assert_eq!(report["reason"], "unverified");
        assert_eq!(
            report["checks"],
            json!([{
                "kind":"test", "command":"python check.py", "status":"passed", "reason":"checks_passed",
                "exit_code":0, "scope":[{"path":"add.py", "version":1}]
            }])
        );
    }

    #[test]
    fn post_tool_hook_invalidation_requires_a_new_check_without_erasing_history() {
        let mut t = tracker();
        edit(&mut t, "add.py");
        command(&mut t, "python check.py", None);
        assert_eq!(t.outcome(), Some(PASSED));

        t.invalidate_after_post_tool_hook();

        let report = t.report().expect("tracked edit remains reportable");
        assert_eq!(report.outcome, PENDING);
        assert_eq!(report.changes[0].status, PENDING.status);
        assert_eq!(report.checks.len(), 1);
        assert_eq!(report.checks[0].outcome, PASSED);
        assert!(t.needs_reminder());
    }

    #[test]
    fn workspace_root_can_change_between_edit_and_check() {
        let mut t = tracker();
        t.set_workspace_root(Path::new("/worktree"));
        edit(&mut t, "src/add.py");
        command(&mut t, "python -m py_compile src/add.py", None);
        let report = t.report().expect("worktree edit is tracked");
        assert_eq!(report.outcome, PASSED);
        assert_eq!(report.changes[0].revision.path, "src/add.py");
        assert_eq!(report.checks[0].scope[0].path, "src/add.py");
    }

    #[test]
    fn uppercase_python_extension_is_included_in_verification_scope() {
        let mut t = tracker();
        edit(&mut t, "ADD.PY");
        command(&mut t, "python check.PY", None);
        let report = t.report().expect("upper-case Python file is tracked");
        assert_eq!(report.outcome, PASSED);
        assert_eq!(report.changes[0].revision.path, "ADD.PY");
        assert_eq!(report.checks[0].scope[0].path, "ADD.PY");
    }

    #[cfg(windows)]
    #[test]
    fn verbatim_workspace_and_plain_tool_paths_share_a_version() {
        let mut t = VerificationTracker::new(Path::new(r"\\?\E:\temp\workspace"), false);
        edit(&mut t, r"E:\temp\workspace\add.py");
        command(&mut t, "python check.py", None);
        edit(&mut t, "add.py");
        let report = t.report().unwrap();
        assert_eq!(report.changes.len(), 1);
        assert_eq!(report.changes[0].revision.path, "add.py");
        assert_eq!(report.changes[0].revision.version, 2);
        assert_eq!(report.checks[0].scope[0].version, 1);
    }

    #[test]
    fn passed_sibling_stays_current_while_other_files_need_verification() {
        let mut t = tracker();
        edit(&mut t, "add.py");
        t.observe(
            &call("Write", json!({"file_path":"generated.txt"})),
            &ToolResult::success("step", "created"),
        );
        command(&mut t, "python check.py", None);
        let report = t.report().unwrap();
        assert_eq!(report.outcome, PARTIAL);
        assert_eq!(report.changes[0].status, "passed");
        assert_eq!(report.changes[1].status, "pending");
        assert_eq!(
            report.checks[0].scope,
            vec![report.changes[0].revision.clone()]
        );
        assert!(t.needs_reminder());
    }

    #[test]
    fn failed_checks_survive_browsing_and_passing_other_checks_until_retested() {
        let mut t = tracker();
        edit(&mut t, "add.py");
        command(
            &mut t,
            "python check.py",
            Some("Exit code 1\nTraceback\r\nAssertionError"),
        );
        command(&mut t, "pwd", None);
        command(&mut t, "python -m py_compile add.py", None);
        assert_eq!(t.outcome(), Some(FAILED));
        assert!(t.needs_reminder());
        command(&mut t, "python check.py", None);
        assert_eq!(t.outcome(), Some(PASSED));
        edit(&mut t, "add.py");
        assert_eq!(t.outcome(), Some(PENDING));
        command(&mut t, "python check.py", None);
        let report = t.report().unwrap();
        assert_eq!(report.outcome, PASSED);
        assert_eq!(report.checks[0].exit_code, Some(1));
        assert_eq!(report.checks[0].scope[0].version, 1);
        assert_eq!(report.checks[3].scope[0].version, 2);
    }

    #[test]
    fn dependencies_timeouts_and_check_denials_are_blockers() {
        for (cmd, message, reason, code) in [
            (
                "python missing.py",
                "Exit code 1\nModuleNotFoundError: No module named 'cn_vfy_missing_dep'",
                "missing_dependency",
                Some(1),
            ),
            (
                "python check_slow.py",
                "[shell output capture incomplete]\ntool process timed out",
                "timeout",
                None,
            ),
            (
                "python check.py",
                "Permission to use Bash has been denied.",
                "permission_denied",
                None,
            ),
        ] {
            let mut t = tracker();
            edit(&mut t, "add.py");
            command(&mut t, cmd, Some(message));
            assert!(!t.needs_reminder());
            let report = t.report().unwrap();
            assert_eq!(report.outcome, Outcome::new("blocked", reason));
            assert_eq!(report.changes[0].status, "blocked");
            assert_eq!(report.checks[0].exit_code, code);
        }
    }

    #[test]
    fn rejected_edit_creates_no_revision_and_successful_retry_clears_denial() {
        let mut t = tracker();
        let change = call("Edit", json!({"file_path":"add.py"}));
        t.observe(
            &change,
            &ToolResult::failure(
                "step",
                "Claude requested permissions to use Edit, but you haven't granted it yet.",
            ),
        );
        command(&mut t, "python check.py", None);
        let report = t.report().unwrap();
        assert_eq!(report.outcome, DENIED);
        assert!(report.changes.is_empty() && report.checks.is_empty());
        assert_eq!(report.denied_paths, ["add.py"]);
        assert!(!t.needs_reminder());
        edit(&mut t, "add.py");
        assert_eq!(t.report().unwrap().changes[0].revision.version, 1);
        assert!(t.needs_reminder());
    }

    #[test]
    fn structured_edit_denial_does_not_depend_on_message_text() {
        let mut t = tracker();
        let change = call("Edit", json!({"file_path":"private/add.py"}));
        t.observe_permission_denial(&change);
        let report = t.report().unwrap();
        assert_eq!(report.outcome, DENIED);
        assert_eq!(report.denied_paths, ["private/add.py"]);
        assert!(report.changes.is_empty() && report.checks.is_empty());
    }

    #[test]
    fn structured_verification_command_denial_is_blocked() {
        let mut t = tracker();
        edit(&mut t, "add.py");
        t.observe_permission_denial(&call("Bash", json!({"command":"python check.py"})));
        let report = t.report().unwrap();
        assert_eq!(report.outcome, DENIED);
        assert_eq!(report.changes[0].status, DENIED.status);
        assert_eq!(report.checks.len(), 1);
        assert_eq!(report.checks[0].outcome, DENIED);
        assert_eq!(report.checks[0].exit_code, None);
        assert_eq!(report.checks[0].scope.len(), 1);
        assert_eq!(report.checks[0].scope[0].path, "add.py");
    }

    #[test]
    fn opted_out_notebook_writes_are_skipped_for_this_prompt() {
        let mut t = VerificationTracker::new(Path::new("/project"), true);
        t.observe(
            &call("NotebookEdit", json!({"notebook_path":"calc.ipynb"})),
            &ToolResult::success("step", "updated"),
        );
        let report = t.report().unwrap();
        assert_eq!(report.outcome, SKIPPED);
        assert_eq!(report.changes[0].status, "skipped");
        assert!(!t.needs_reminder());
    }

    #[test]
    fn mid_turn_skip_can_be_revoked_without_changing_revisions() {
        let mut t = tracker();
        edit(&mut t, "add.py");
        assert_eq!(t.outcome(), Some(PENDING));

        t.set_user_skipped(true);
        assert_eq!(t.outcome(), Some(SKIPPED));
        assert!(!t.needs_reminder());

        t.set_user_skipped(false);
        assert_eq!(t.outcome(), Some(PENDING));
        assert!(t.needs_reminder());
        let report = t.report().unwrap();
        assert_eq!(report.changes.len(), 1);
        assert_eq!(report.changes[0].revision.path, "add.py");
        assert_eq!(report.changes[0].revision.version, 1);
        assert!(report.checks.is_empty());
    }

    #[test]
    fn skip_updates_preserve_settled_checks_and_permission_denials() {
        let mut t = tracker();
        edit(&mut t, "add.py");
        command(
            &mut t,
            "python check.py",
            Some("Exit code 1\nAssertionError"),
        );
        let failed = t.report();
        t.set_user_skipped(true);
        assert_eq!(t.report(), failed);
        assert!(!t.needs_reminder());
        t.set_user_skipped(false);
        assert_eq!(t.report(), failed);
        assert!(t.needs_reminder());

        command(&mut t, "python check.py", None);
        let passed = t.report();
        t.set_user_skipped(true);
        assert_eq!(t.report(), passed);
        t.set_user_skipped(false);
        assert_eq!(t.report(), passed);
        assert!(!t.needs_reminder());

        t.observe_permission_denial(&call("Edit", json!({"file_path":"private.py"})));
        let denied = t.report();
        t.set_user_skipped(true);
        assert_eq!(t.report(), denied);
        t.set_user_skipped(false);
        assert_eq!(t.report(), denied);
        assert!(!t.needs_reminder());
    }

    #[test]
    fn skip_updates_preserve_old_check_versions_after_a_new_edit() {
        let mut t = tracker();
        edit(&mut t, "add.py");
        command(&mut t, "python check.py", None);
        edit(&mut t, "add.py");
        let pending = t.report();

        t.set_user_skipped(true);
        let skipped = t.report().unwrap();
        assert_eq!(skipped.outcome, SKIPPED);
        assert_eq!(skipped.changes[0].revision.version, 2);
        assert_eq!(skipped.checks[0].scope[0].version, 1);
        assert_eq!(skipped.checks[0].outcome, PASSED);

        t.set_user_skipped(false);
        assert_eq!(t.report(), pending);
        assert!(t.needs_reminder());
    }

    #[test]
    fn background_interrupted_and_mismatched_results_cannot_pass() {
        let mut t = tracker();
        edit(&mut t, "src/lib.rs");
        let test = call("Bash", json!({"command":"cargo test --offline"}));
        t.observe(&test, &ToolResult::sent("different", "", false));
        for data in [
            json!({"backgroundTaskId":"bg1"}),
            json!({"interrupted":true}),
        ] {
            t.observe(&test, &ToolResult::sent("step", "", false).with_data(data));
        }
        assert_eq!(t.outcome(), Some(PENDING));
        t.observe(&test, &ToolResult::sent("step", "", false));
        assert_eq!(t.outcome(), Some(PASSED));
    }

    #[test]
    fn project_checks_and_explicit_file_checks_scope_only_matching_changes() {
        let mut t = tracker();
        edit(&mut t, "add.py");
        edit(&mut t, "subtract.py");
        command(&mut t, "python check.py", None);
        assert_eq!(t.outcome(), Some(PENDING));
        command(&mut t, "pytest tests/test_add.py", None);
        assert_eq!(t.outcome(), Some(PARTIAL));
        command(&mut t, "python -m pytest -q", None);
        assert_eq!(t.outcome(), Some(PASSED));
        edit(&mut t, "add.py");
        assert_eq!(t.outcome(), Some(PARTIAL));
        t.observe(
            &call(
                "PowerShell",
                json!({"command":"python -m py_compile .\\add.py"}),
            ),
            &ToolResult::sent("step", "", false),
        );
        assert_eq!(t.outcome(), Some(PASSED));
    }

    #[test]
    fn report_omits_private_paths_raw_arguments_and_output() {
        let mut t = tracker();
        edit(&mut t, "src/sk-synthetic.py");
        edit(&mut t, "/outside/private.txt");
        command(
            &mut t,
            "python -m py_compile src/sk-synthetic.py",
            Some("Exit code 1\nPRIVATE_OUTPUT"),
        );
        command(
            &mut t,
            "pytest --url=https://someone:credential@example.invalid",
            None,
        );
        let report = t.report().unwrap();
        assert_ne!(
            report.changes[0].revision.path,
            report.changes[1].revision.path
        );
        let encoded = serde_json::to_string(&report).unwrap();
        assert!(encoded.contains("[redacted]"));
        assert!(encoded.contains("py_compile"));
        for hidden in [
            "synthetic",
            "outside",
            "private.txt",
            "PRIVATE_OUTPUT",
            "credential",
            "example.invalid",
            "/project",
        ] {
            assert!(!encoded.contains(hidden), "{encoded}");
        }
    }
}
