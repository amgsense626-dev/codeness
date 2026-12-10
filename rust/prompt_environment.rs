//! Environment prompt text from `src/constants/prompts.ts:606-758`.

use std::{
    io,
    path::{Path, PathBuf},
    sync::{LazyLock, OnceLock},
};

use regex::Regex;

const MODEL_FAMILY_DESCRIPTION: &str = "The most recent Claude model family is Claude 4.5/4.6. Model IDs \u{2014} Opus 4.6: 'claude-opus-4-6', Sonnet 4.6: 'claude-sonnet-4-6', Haiku 4.5: 'claude-haiku-4-5-20251001'. When building AI applications, default to the latest and most capable Claude models.";
const PRODUCT_DESCRIPTION: &str = "CodeNess is an independent AI coding agent implemented in Rust and available as a terminal CLI.";
const FAST_MODE_DESCRIPTION: &str = "Fast mode availability in CodeNess depends on the selected model, provider, and account. Use /fast on or /fast off when available.";
const WORKTREE_DESCRIPTION: &str = "This is a git worktree \u{2014} an isolated copy of the repository. Run all commands from this directory. Do NOT `cd` to the original repository root.";

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct PromptOsInfo {
    pub type_name: String,
    pub version: String,
    pub release: String,
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct PromptModelInfo {
    pub foundry: bool,
    pub compatible_provider: bool,
    pub disable_context_suffix: bool,
    pub internal_user: bool,
    pub undercover: bool,
    /// Preserve settings object order: the source returns the first exact match.
    pub model_overrides: Vec<(String, String)>,
}

/// Model-facing spelling of a path.
///
/// `Workspace::new` (and therefore every subagent `cwd`) canonicalizes to the
/// Windows verbatim form `\\?\E:\...`. Legacy's `getCwd()` returns the plain
/// drive-letter path, and the Bash tool resolves plain paths, so a verbatim
/// prefix reaches the model only as noise: the child copies it into commands
/// and its final report, where it is not the spelling the user or the shell
/// uses. Strip it the same way the memory-file loader already does.
pub(crate) fn display_path(path: &Path) -> String {
    let text = path.to_string_lossy();
    if let Some(rest) = text.strip_prefix(r"\\?\UNC\") {
        return format!(r"\\{rest}");
    }
    if let Some(rest) = text.strip_prefix(r"\\?\") {
        return rest.to_owned();
    }
    text.into_owned()
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct PromptEnvironmentInput {
    pub cwd: String,
    pub additional_working_directories: Vec<String>,
    pub is_git: bool,
    /// Active worktree *session*, not merely a `.git` file on disk.
    pub is_worktree: bool,
    /// Current git branch name; `None` when not in a repo or in detached HEAD.
    pub git_branch: Option<String>,
    /// Short summary of uncommitted changes, e.g. "3 files modified"; `None`
    /// when the working tree is clean or git is unavailable.
    pub git_status_summary: Option<String>,
    pub platform: String,
    pub shell: Option<String>,
    pub os: PromptOsInfo,
    /// The request model ID; these source functions do not resolve aliases.
    pub model_id: String,
    pub model: PromptModelInfo,
}

impl PromptEnvironmentInput {
    /// Reads local OS metadata, non-secret prompt env vars, and `.git` existence.
    /// Caller supplies the current session cwd and effective model overrides.
    pub fn capture(
        cwd: &Path,
        model_id: &str,
        additional_working_directories: &[PathBuf],
        is_worktree: bool,
    ) -> io::Result<Self> {
        let internal_user = std::env::var("USER_TYPE").as_deref() == Ok("ant");
        let bedrock = env_truthy(std::env::var("CLAUDE_CODE_USE_BEDROCK").ok().as_deref());
        let vertex = env_truthy(std::env::var("CLAUDE_CODE_USE_VERTEX").ok().as_deref());
        let is_git = directory_is_git_repo(cwd);
        let (git_branch, git_status_summary) = if is_git {
            let branch = crate::git_state::get_branch(cwd);
            let branch = if branch == "HEAD" { None } else { Some(branch) };
            let changed = crate::git_state::get_changed_files(cwd);
            let summary = if changed.is_empty() {
                None
            } else {
                Some(format!(
                    "{} file{} modified",
                    changed.len(),
                    if changed.len() == 1 { "" } else { "s" }
                ))
            };
            (branch, summary)
        } else {
            (None, None)
        };
        Ok(Self {
            cwd: display_path(cwd),
            additional_working_directories: additional_working_directories
                .iter()
                .map(|path| display_path(path))
                .collect(),
            is_git,
            is_worktree,
            git_branch,
            git_status_summary,
            platform: platform_name().into(),
            shell: std::env::var("SHELL").ok(),
            os: capture_os_info()?,
            model_id: model_id.into(),
            model: PromptModelInfo {
                foundry: !bedrock
                    && !vertex
                    && env_truthy(std::env::var("CLAUDE_CODE_USE_FOUNDRY").ok().as_deref()),
                compatible_provider: false,
                disable_context_suffix: env_truthy(
                    std::env::var("CLAUDE_CODE_DISABLE_1M_CONTEXT")
                        .ok()
                        .as_deref(),
                ),
                internal_user,
                // The internal source defaults ON until a repo is positively
                // classified internal. A caller with that state may override.
                undercover: internal_user,
                model_overrides: Vec::new(),
            },
        })
    }
}

fn build_git_extra(input: &PromptEnvironmentInput) -> String {
    let mut parts = String::new();
    if let Some(branch) = &input.git_branch {
        parts.push_str(&format!("Git branch: {branch}\n"));
    }
    if let Some(summary) = &input.git_status_summary {
        parts.push_str(&format!("Uncommitted changes: {summary}\n"));
    }
    parts
}

pub fn compute_env_info(input: &PromptEnvironmentInput) -> String {
    let additional = if input.additional_working_directories.is_empty() {
        String::new()
    } else {
        format!(
            "Additional working directories: {}\n",
            input.additional_working_directories.join(", ")
        )
    };
    let cutoff = get_knowledge_cutoff(&input.model_id, &input.model)
        .map(|cutoff| format!("\n\nAssistant knowledge cutoff is {cutoff}."))
        .unwrap_or_default();
    let git_extra = build_git_extra(input);
    format!(
        "Here is useful information about the environment you are running in:\n<env>\nWorking directory: {}\nIs directory a git repo: {}\n{git_extra}{additional}Platform: {}\n{}\nOS Version: {}\n</env>\n{}{cutoff}",
        input.cwd,
        if input.is_git { "Yes" } else { "No" },
        input.platform,
        get_shell_info_line(&input.platform, input.shell.as_deref()),
        get_uname_sr(input),
        model_description(input).unwrap_or_default(),
    )
}

pub fn compute_simple_env_info(input: &PromptEnvironmentInput) -> String {
    let mut lines = vec![
        "# Environment".to_owned(),
        "You have been invoked in the following environment: ".to_owned(),
        format!(" - Primary working directory: {}", input.cwd),
    ];
    if input.is_worktree {
        lines.push(format!(" - {WORKTREE_DESCRIPTION}"));
    }
    // The source deliberately nests the git boolean in a subitem array.
    lines.push(format!("  - Is a git repository: {}", input.is_git));
    if let Some(branch) = &input.git_branch {
        lines.push(format!("  - Current branch: {branch}"));
    }
    if let Some(summary) = &input.git_status_summary {
        lines.push(format!("  - Uncommitted changes: {summary}"));
    }
    if !input.additional_working_directories.is_empty() {
        lines.push(" - Additional working directories:".into());
        lines.extend(
            input
                .additional_working_directories
                .iter()
                .map(|directory| format!("  - {directory}")),
        );
    }
    lines.push(format!(" - Platform: {}", input.platform));
    lines.push(format!(
        " - {}",
        get_shell_info_line(&input.platform, input.shell.as_deref())
    ));
    lines.push(format!(" - OS Version: {}", get_uname_sr(input)));
    if let Some(description) = model_description(input) {
        lines.push(format!(" - {description}"));
    }
    if let Some(cutoff) = get_knowledge_cutoff(&input.model_id, &input.model) {
        lines.push(format!(" - Assistant knowledge cutoff is {cutoff}."));
    }
    if !input.model.compatible_provider && !(input.model.internal_user && input.model.undercover) {
        lines.extend(
            [
                MODEL_FAMILY_DESCRIPTION,
                PRODUCT_DESCRIPTION,
                FAST_MODE_DESCRIPTION,
            ]
            .map(|description| format!(" - {description}")),
        );
    }
    lines.join("\n")
}

fn model_description(input: &PromptEnvironmentInput) -> Option<String> {
    if input.model.internal_user && input.model.undercover {
        return None;
    }
    Some(
        get_marketing_name_for_model(&input.model_id, &input.model).map_or_else(
            || format!("You are powered by the model {}.", input.model_id),
            |name| {
                format!(
                    "You are powered by the model named {name}. The exact model ID is {}.",
                    input.model_id
                )
            },
        ),
    )
}

pub fn get_knowledge_cutoff(model_id: &str, info: &PromptModelInfo) -> Option<&'static str> {
    let canonical = get_canonical_name(model_id, info);
    if canonical.contains("claude-sonnet-4-6") {
        Some("August 2025")
    } else if canonical.contains("claude-opus-4-6") || canonical.contains("claude-opus-4-5") {
        Some("May 2025")
    } else if canonical.contains("claude-haiku-4") {
        Some("February 2025")
    } else if canonical.contains("claude-opus-4") || canonical.contains("claude-sonnet-4") {
        Some("January 2025")
    } else {
        None
    }
}

pub fn get_shell_info_line(platform: &str, shell: Option<&str>) -> String {
    let shell = shell.filter(|shell| !shell.is_empty()).unwrap_or("unknown");
    let name = if shell.contains("zsh") {
        "zsh"
    } else if shell.contains("bash") {
        "bash"
    } else {
        shell
    };
    if platform == "win32" {
        format!(
            "Shell: {name} (use Unix shell syntax, not Windows \u{2014} e.g., /dev/null not NUL, forward slashes in paths)"
        )
    } else {
        format!("Shell: {name}")
    }
}

pub fn get_uname_sr(input: &PromptEnvironmentInput) -> String {
    let os_name = if input.platform == "win32" {
        &input.os.version
    } else {
        &input.os.type_name
    };
    format!("{os_name} {}", input.os.release)
}

pub fn get_canonical_name(model_id: &str, info: &PromptModelInfo) -> String {
    let resolved = info
        .model_overrides
        .iter()
        .find(|(_, overridden)| overridden == model_id)
        .map_or(model_id, |(canonical, _)| canonical);
    let lower = resolved.to_lowercase();
    for canonical in [
        "claude-opus-4-6",
        "claude-opus-4-5",
        "claude-opus-4-1",
        "claude-opus-4",
        "claude-sonnet-4-6",
        "claude-sonnet-4-5",
        "claude-sonnet-4",
        "claude-haiku-4-5",
        "claude-3-7-sonnet",
        "claude-3-5-sonnet",
        "claude-3-5-haiku",
        "claude-3-opus",
        "claude-3-sonnet",
        "claude-3-haiku",
    ] {
        if lower.contains(canonical) {
            return canonical.into();
        }
    }
    static FALLBACK: LazyLock<Regex> =
        LazyLock::new(|| Regex::new(r"claude-(?:[0-9]+-[0-9]+-)?[A-Za-z0-9_]+").unwrap());
    FALLBACK
        .find(&lower)
        .map_or(lower.clone(), |matched| matched.as_str().to_owned())
}

pub fn get_marketing_name_for_model(model_id: &str, info: &PromptModelInfo) -> Option<String> {
    if info.foundry {
        return None;
    }
    let suffix = parse_model_context_suffix(model_id, info.disable_context_suffix);
    let canonical = get_canonical_name(model_id, info);
    [
        ("claude-opus-4-6", "Opus 4.6"),
        ("claude-opus-4-5", "Opus 4.5"),
        ("claude-opus-4-1", "Opus 4.1"),
        ("claude-opus-4", "Opus 4"),
        ("claude-sonnet-4-6", "Sonnet 4.6"),
        ("claude-sonnet-4-5", "Sonnet 4.5"),
        ("claude-sonnet-4", "Sonnet 4"),
        ("claude-3-7-sonnet", "Claude 3.7 Sonnet"),
        ("claude-3-5-sonnet", "Claude 3.5 Sonnet"),
        ("claude-haiku-4-5", "Haiku 4.5"),
        ("claude-3-5-haiku", "Claude 3.5 Haiku"),
    ]
    .into_iter()
    .find(|(needle, _)| canonical.contains(needle))
    .map(|(_, name)| match suffix {
        Some(suffix) => format!("{name} (with {} context)", suffix.to_uppercase()),
        None => name.into(),
    })
}

fn parse_model_context_suffix(model_id: &str, disabled: bool) -> Option<String> {
    if disabled {
        return None;
    }
    static SUFFIX: LazyLock<Regex> =
        LazyLock::new(|| Regex::new(r"\[([0-9]+)([kKmM]?)\]$").unwrap());
    let model_id = js_trim(model_id);
    let captures = SUFFIX.captures(model_id)?;
    let value: f64 = captures[1].parse().ok()?;
    if !value.is_finite()
        || value <= 0.0
        || js_trim(&model_id[..captures.get(0)?.start()]).is_empty()
    {
        return None;
    }
    let number = if value >= 1e21 {
        let scientific = format!("{value:e}");
        let (mantissa, exponent) = scientific.split_once('e')?;
        format!("{mantissa}e+{exponent}")
    } else {
        value.to_string()
    };
    Some(format!("{number}{}", captures[2].to_ascii_lowercase()))
}

fn js_trim(text: &str) -> &str {
    text.trim_matches(|character: char| {
        matches!(
            character,
            '\u{0009}'
                ..='\u{000d}'
                    | '\u{0020}'
                    | '\u{00a0}'
                    | '\u{1680}'
                    | '\u{2000}'..='\u{200a}'
                    | '\u{2028}'
                    | '\u{2029}'
                    | '\u{202f}'
                    | '\u{205f}'
                    | '\u{3000}'
                    | '\u{feff}'
        )
    })
}

fn env_truthy(value: Option<&str>) -> bool {
    value.is_some_and(|value| {
        matches!(
            js_trim(value).to_lowercase().as_str(),
            "1" | "true" | "yes" | "on"
        )
    })
}

pub fn local_iso_date(override_date: Option<&str>, local_date: chrono::NaiveDate) -> String {
    override_date
        .filter(|date| !date.is_empty())
        .map_or_else(|| local_date.format("%Y-%m-%d").to_string(), str::to_owned)
}

pub fn get_session_start_date() -> &'static str {
    static DATE: OnceLock<String> = OnceLock::new();
    DATE.get_or_init(|| {
        local_iso_date(
            std::env::var("CLAUDE_CODE_OVERRIDE_DATE").ok().as_deref(),
            chrono::Local::now().date_naive(),
        )
    })
}

fn platform_name() -> &'static str {
    "win32"
}

/// `dirIsInGitRepo` (`src/utils/git.ts:253-255`), shared with the environment
/// prompt's `is_git` flag.
pub fn directory_is_git_repo(cwd: &Path) -> bool {
    crate::git_state::dir_is_in_git_repo(cwd)
}

pub fn capture_os_info() -> io::Result<PromptOsInfo> {
    windows_os::capture()
}

mod windows_os {
    use std::{ffi::c_void, io, mem, ptr};

    use super::PromptOsInfo;

    #[repr(C)]
    struct VersionInfo {
        size: u32,
        major: u32,
        minor: u32,
        build: u32,
        platform: u32,
        service_pack: [u16; 128],
    }

    #[link(name = "ntdll")]
    unsafe extern "system" {
        fn RtlGetVersion(info: *mut VersionInfo) -> i32;
    }

    #[link(name = "advapi32")]
    unsafe extern "system" {
        fn RegOpenKeyExW(
            key: *mut c_void,
            sub_key: *const u16,
            options: u32,
            access: u32,
            opened: *mut *mut c_void,
        ) -> i32;
        fn RegGetValueW(
            key: *mut c_void,
            sub_key: *const u16,
            value: *const u16,
            flags: u32,
            kind: *mut u32,
            data: *mut c_void,
            length: *mut u32,
        ) -> i32;
        fn RegCloseKey(key: *mut c_void) -> i32;
    }

    struct RegistryKey(*mut c_void);

    impl Drop for RegistryKey {
        fn drop(&mut self) {
            // SAFETY: owns one successful RegOpenKeyExW handle.
            unsafe {
                RegCloseKey(self.0);
            }
        }
    }

    fn product_name() -> Option<String> {
        let sub_key: Vec<u16> = "SOFTWARE\\Microsoft\\Windows NT\\CurrentVersion\0"
            .encode_utf16()
            .collect();
        let value: Vec<u16> = "ProductName\0".encode_utf16().collect();
        let mut key = ptr::null_mut();
        // SAFETY: predefined HKLM handle, live NUL-terminated UTF-16 key name,
        // and a distinct output handle. Read-only, 64-bit registry view.
        if unsafe {
            RegOpenKeyExW(
                (-2_147_483_646_isize) as *mut c_void,
                sub_key.as_ptr(),
                0,
                0x0001 | 0x0100,
                &mut key,
            )
        } != 0
        {
            return None;
        }
        let key = RegistryKey(key);
        let mut buffer = [0_u16; 256];
        let mut length = mem::size_of_val(&buffer) as u32;
        // SAFETY: live registry handle and UTF-16 value name; initialized
        // 512-byte output buffer. RRF_RT_REG_SZ requests a terminated string.
        if unsafe {
            RegGetValueW(
                key.0,
                ptr::null(),
                value.as_ptr(),
                0x0002,
                ptr::null_mut(),
                buffer.as_mut_ptr().cast(),
                &mut length,
            )
        } != 0
        {
            return None;
        }
        Some(decode_utf16(&buffer))
    }

    fn decode_utf16(buffer: &[u16]) -> String {
        let end = buffer
            .iter()
            .position(|character| *character == 0)
            .unwrap_or(buffer.len());
        String::from_utf16_lossy(&buffer[..end])
    }

    pub fn capture() -> io::Result<PromptOsInfo> {
        let mut info = VersionInfo {
            size: mem::size_of::<VersionInfo>() as u32,
            major: 0,
            minor: 0,
            build: 0,
            platform: 0,
            service_pack: [0; 128],
        };
        // SAFETY: correctly sized initialized OSVERSIONINFOW-layout buffer.
        let status = unsafe { RtlGetVersion(&mut info) };
        if status < 0 {
            return Err(io::Error::other(format!(
                "RtlGetVersion failed while reading prompt OS metadata: {status:#x}"
            )));
        }
        // Match libuv uv_os_uname, including the Windows 10 registry name on 11.
        let mut version = product_name().unwrap_or_default();
        if info.major == 10 && info.build >= 22_000 && version.starts_with("Windows 10") {
            version.replace_range(9..10, "1");
        }
        let service_pack = decode_utf16(&info.service_pack);
        if !service_pack.is_empty() {
            if !version.is_empty() {
                version.push(' ');
            }
            version.push_str(&service_pack);
        }
        if version.len() >= 256 {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "Windows version exceeds the legacy OS metadata buffer",
            ));
        }
        Ok(PromptOsInfo {
            type_name: "Windows_NT".into(),
            version,
            release: format!("{}.{}.{}", info.major, info.minor, info.build),
        })
    }
}




























































































































































































































































































































































































 
