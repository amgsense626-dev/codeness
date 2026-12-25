//! Section ordering and text from `src/constants/prompts.ts`.
//! Text assets are loaded from `prompts/source_sections.json`; focused tests
//! below cover conditional section inclusion and transport-boundary behavior.
//!
//! The legacy file's public surface is carried here under the same names in
//! snake case where Rust convention requires it. `compute_env_info`,
//! `compute_simple_env_info` and `get_uname_sr` delegate to
//! [`crate::prompt_environment`], which owns the input-capture split that
//! legacy keeps inside the async functions; the text itself is unchanged.

use std::{collections::HashSet, sync::LazyLock};

use serde_json::Value;

use crate::{output_styles::OutputStyle, prompt_environment::PromptEnvironmentInput};

/// `CLAUDE_CODE_DOCS_MAP_URL` from `src/constants/prompts.ts:102`.
///
/// `agents.rs` carries its own private copy for the guide agent. That module is
/// outside this lane's file scope, so the duplicate is recorded as a residual
/// rather than rewritten here.
#[allow(dead_code)]
pub const CLAUDE_CODE_DOCS_MAP_URL: &str =
    "https://code.claude.com/docs/en/claude_code_docs_map.md";

/// Boundary marker separating static (cross-org cacheable) content from dynamic
/// content. Everything before it can use `scope: 'global'`; everything after is
/// user/session-specific.
///
/// WARNING: Do not remove or reorder without updating the cache split in
/// `src/utils/api.ts` (`splitSysPromptPrefix`) and
/// `src/services/api/claude.ts` (`buildSystemPromptBlocks`).
pub const SYSTEM_PROMPT_DYNAMIC_BOUNDARY: &str = "__SYSTEM_PROMPT_DYNAMIC_BOUNDARY__";

/// Fallback system prompt for a subagent whose definition fails to resolve
/// (`src/constants/prompts.ts:758`).
#[allow(dead_code)]
pub const DEFAULT_AGENT_PROMPT: &str = "You are an agent for Claude Code, Anthropic's official CLI for Claude. Given the user's message, you should use the tools available to complete the task. Complete the task fully\u{2014}don't gold-plate, but don't leave it half-done. When you complete the task, respond with a concise report covering what was done and any key findings \u{2014} the caller will relay this to the user, so it only needs the essentials.";

/// Notes appended to every subagent prompt by
/// `enhanceSystemPromptWithEnvDetails` (`src/constants/prompts.ts:766`).
pub const ENHANCE_SYSTEM_PROMPT_NOTES: &str = "Notes:\n- Agent threads always have their cwd reset between bash calls, as a result please only use absolute file paths.\n- In your final response, share file paths (always absolute, never relative) that are relevant to the task. Include code snippets only when the exact text is load-bearing (e.g., a bug you found, a function signature the caller asked for) \u{2014} do not recap code you merely read.\n- For clear communication with the user the assistant MUST avoid using emojis.\n- Do not use a colon before tool calls. Text like \"Let me read the file:\" followed by a read tool call should just be \"Let me read the file.\" with a period.";

static SOURCE: LazyLock<Value> = LazyLock::new(|| {
    serde_json::from_str(include_str!("prompts/source_sections.json"))
        .expect("checked-in system prompt text must be valid JSON")
});

fn text(name: &str) -> String {
    SOURCE["assets"][name]
        .as_str()
        .expect("checked-in system prompt section must exist")
        .to_owned()
}

#[derive(Clone, Debug)]
pub struct PromptInput {
    pub bare: bool,
    /// Chat, Responses and Gemini receive the identity of the local client.
    pub compatible_provider: bool,
    pub cwd: String,
    pub date: String,
    pub internal_user: bool,
    /// `isUndercover()`: internal builds suppress all model-name references.
    pub undercover: bool,
    pub interactive: bool,
    pub tools: HashSet<String>,
    /// Tools the request advertises only after `ToolSearch` loads them.
    pub deferred_tools: HashSet<String>,
    pub has_skills: bool,
    pub repl: bool,
    pub embedded_search: bool,
    pub fork: bool,
    /// `isToolSearchEnabledOptimistic()` for this request.
    ///
    /// `None` keeps the caller-compatible inference from the advertised set
    /// (`tools.contains("ToolSearch")`), which is what a hand-built prompt and
    /// the source oracle mean. Production should pass `Some(registry
    /// .search_enabled)`: the tool table contains `ToolSearch` even when the
    /// request filter removes it (a third-party base URL without
    /// `ENABLE_TOOL_SEARCH`, or a model without tool-search support), and the
    /// prompt must describe the request that will actually be sent. Passing the
    /// raw table was what emitted "load it with ToolSearch" next to no
    /// `ToolSearch` tool, and suppressed the task-tool guidance for deferred
    /// task tools that the disabled path advertises directly.
    pub tool_search_enabled: Option<bool>,
    /// `areExplorePlanAgentsEnabled()`. Legacy reads this build-time gate inside
    /// `getSystemPrompt`; the Rust capture passes it as input, so the production
    /// seam is [`Default`]. It must follow
    /// [`crate::agents::BUILTIN_EXPLORE_PLAN_AGENTS_ENABLED`], or the prompt tells
    /// the model it has `Explore`/`Plan` agents in the Agent roster while omitting
    /// the session guidance that says when to delegate to them.
    pub explore: bool,
    pub global_cache: bool,
    pub environment: String,
    pub language: Option<String>,
    pub output_style: Option<OutputStyle>,
    pub memory: Option<String>,
    pub ant_suffix: Option<String>,
    pub scratchpad: Option<String>,
    pub mcp_delta: bool,
    /// Task-specific guidance selected from the current user turn.
    pub task_guidance: Option<TaskGuidance>,
    /// The user explicitly opted out of verification for this turn.
    pub skip_verification: bool,
}

/// The task family requested by the current user turn.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum TaskGuidance {
    ReadOnlyInvestigation,
    DefectRepair,
    CrossModuleCompatibility,
    Visual(VisualKind),
    CrossModuleDefectRepair,
    VisualDefectRepair(VisualKind),
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum VisualKind {
    Interface,
    AnimatedInterface,
    Illustration,
    Scene,
    LinkedMotion,
}

fn contains_english_term(prompt: &str, term: &str) -> bool {
    prompt.match_indices(term).any(|(start, matched)| {
        let end = start + matched.len();
        let is_word_character = |character: char| character.is_alphanumeric() || character == '_';
        let starts_at_word_boundary = prompt[..start]
            .chars()
            .next_back()
            .is_none_or(|character| !is_word_character(character));
        let ends_at_word_boundary = prompt[end..]
            .chars()
            .next()
            .is_none_or(|character| !is_word_character(character));

        starts_at_word_boundary && ends_at_word_boundary
    })
}

fn has_prompt_term(prompt: &str, terms: &[&str]) -> bool {
    terms.iter().any(|term| {
        if term.is_ascii() {
            contains_english_term(prompt, term)
        } else {
            prompt.contains(term)
        }
    })
}

fn read_only_request(prompt: &str) -> bool {
    let terms = [
        "read-only",
        "read only",
        "no edits",
        "do not write files",
        "don't write files",
        "no file changes",
        "no code changes",
        "no changes at all",
        "no changes should be made",
        "make no changes",
        "without changing anything",
        "without editing anything",
        "without modifying anything",
        "without making any changes",
        "without editing files",
        "without modifying files",
        "without changing files",
        "do not edit or change files",
        "don't edit or change files",
        "do not edit files",
        "don't edit files",
        "do not modify files",
        "don't modify files",
        "do not change files",
        "don't change files",
        "do not edit code",
        "don't edit code",
        "do not modify code",
        "don't modify code",
        "do not change code",
        "don't change code",
        "do not make any changes",
        "don't make any changes",
        "no need to edit files",
        "no need to modify files",
        "do not need to edit files",
        "do not need to modify files",
        "analysis only",
        "investigate only",
        "keep this read-only",
        "只读",
        "不要写文件",
        "禁止写入",
        "不要修改文件",
        "不要修改代码",
        "不要修改项目",
        "不修改文件",
        "不修改代码",
        "不要改动文件",
        "不要改动代码",
        "不改文件",
        "不改代码",
        "无需修改",
        "无需更改",
        "不需要修改文件",
        "不需要修改代码",
        "不用修改文件",
        "不用修改代码",
        "暂时不改",
        "暂时不改动",
        "暂时不作改动",
        "暂时不做修改",
        "不做改动",
        "只做分析",
        "仅分析",
        "只分析",
        "先不改代码",
        "暂时不动代码",
    ];
    has_prompt_term(prompt, &terms)
}

fn defect_repair_request(prompt: &str) -> bool {
    let terms = [
        "fix", "fixing", "repair", "repairs", "bug", "bugs", "failure", "failures", "error",
        "errors", "修复", "错误", "失败",
    ];
    has_prompt_term(prompt, &terms)
}

// Format names often touch Chinese text without intervening spaces.
fn browser_format(prompt: &str, formats: &[&str]) -> bool {
    prompt
        .split(|c: char| !c.is_ascii_alphanumeric() && c != '_')
        .any(|word| formats.contains(&word))
}

// Both the task prompt and the single-file effort override need an affirmative request.
fn declines_visual_creation(clause: &str) -> bool {
    static DECLINE: LazyLock<regex::Regex> = LazyLock::new(|| {
        regex::Regex::new(
            r"(?x)
            \b(?:do\s+not|don't|never|must\s+not)\s+(?:create|build|make|design|write|draw|generate)\b
            | (?:别|禁止|不要|请勿|不得|无需|不必|不用|不需要)\s*(?:创建|新建|生成|做|写|制作|绘制|设计)",
        )
        .expect("declined visual creation")
    });
    DECLINE.is_match(clause)
}

fn visual_clauses(prompt: &str) -> impl Iterator<Item = &str> {
    crate::turn_preferences::sentences(prompt).flat_map(|s| s.split(['，', ',']))
}

fn browser_artifact(prompt: &str) -> bool {
    let has = |terms: &[&str]| has_prompt_term(prompt, terms);
    let browser_format = browser_format(prompt, &["html", "html5", "htm", "svg", "canvas"]);
    browser_format
        || (has(&[
            "single-page",
            "single page",
            "one-page",
            "one page",
            "single-file",
            "single file",
            "单页",
            "单文件",
        ]) && has(&["animation", "animated", "动画", "动效"]))
}

fn new_visual_request(prompt: &str) -> bool {
    if !browser_artifact(prompt) {
        return false;
    }

    // A ban on extra outputs can reinforce the single-file request. Match only
    // the secondary constraint, keeping any subsequent edit or repair request.
    static OUTPUT_LIMIT: LazyLock<regex::Regex> = LazyLock::new(|| {
        regex::Regex::new(
            r"(?x)
            \b(?:do\s+not|don't|no|without)\s+(?:
                explain\b | explanations?\b
                | (?:(?:create|write|generate)\s+)?(?:any\s+)?(?:external|additional|extra|separate)\s+(?:html\s+)?files?\b
            )
            | (?:不要|无需|不用|不需要|不必|请勿|禁止|不得)\s*(?:
                说明|解释|(?:创建|新建|生成|写)?(?:外部|额外|其他|其它)的?\s*(?:html\s*)?(?:资源|文件)
            )",
        )
        .expect("visual output constraints")
    });
    let request = OUTPUT_LIMIT.replace_all(prompt, " ");
    // A negated format must not supply the output or the verb for a separate request.
    let request = if declines_visual_creation(&request) {
        std::borrow::Cow::Owned(
            visual_clauses(&request)
                .filter(|clause| !declines_visual_creation(clause))
                .collect::<Vec<_>>()
                .join(" "),
        )
    } else {
        request
    };
    if !browser_artifact(&request) {
        return false;
    }
    let has = |terms: &[&str]| has_prompt_term(&request, terms);
    if !has(&[
        "create", "make", "build", "write", "draw", "generate", "创建", "新建", "生成", "制作",
        "绘制", "编写", "写一", "写个", "做一", "做个", "画一", "画个",
    ]) {
        return false;
    }
    if has(&[
        "explain",
        "describe",
        "how",
        "what",
        "why",
        "plan",
        "tutorial",
        "review",
        "analyze",
        "investigate",
        "debug",
        "说明",
        "解释",
        "如何",
        "怎么",
        "分析",
        "排查",
        "教程",
    ]) || has(&[
        "existing",
        "the current",
        "the previous",
        "edit",
        "modify",
        "update",
        "refactor",
        "project",
        "routing",
        "repository",
        "parser",
        "component",
        "现有",
        "已有",
        "原有",
        "之前的",
        "当前的",
        "修改",
        "更新",
        "修正",
        "调整",
        "重构",
        "项目",
        "工程",
        "路由",
        "组件",
        "解析器",
    ]) || has(&[
        "multi-file",
        "files",
        "pages",
        "separate",
        "split",
        "cross-module",
        "多文件",
        "多个文件",
        "多页",
        "拆分",
        "分开",
        "分别",
        "跨模块",
    ]) {
        return false;
    }
    static MULTIPLE_OUTPUTS: LazyLock<regex::Regex> = LazyLock::new(|| {
        // Keep format names with digits such as HTML5 intact.
        regex::Regex::new(
            r"(?x)(?:[两二三四五六七八九十多]|(?-u:\b)(?:[2-9]|[1-9][0-9]+))
              \s*(?:个|份|张)?\s*(?:html|网页|页面|文件)",
        )
        .expect("multiple visual outputs")
    });
    if MULTIPLE_OUTPUTS.is_match(&request) {
        return false;
    }
    [".htm", ".svg", ".css", ".js"]
        .into_iter()
        .flat_map(|extension| request.match_indices(extension))
        .nth(1)
        .is_none()
}

/// Only new, standalone browser visuals qualify for the single-file path.
pub fn standalone_visual_prompt(prompt: &str) -> bool {
    let prompt = crate::unquoted_verification_request(prompt).to_lowercase();
    new_visual_request(&prompt) && !read_only_request(&prompt) && !defect_repair_request(&prompt)
}

/// Classify the deliverable, so writing about a website doesn't steer a coding turn.
fn visual_kind(prompt: &str, repair: bool) -> Option<VisualKind> {
    static BUILD: LazyLock<regex::Regex> = LazyLock::new(|| {
        regex::Regex::new(
            r"(?x)
            \b(?:create|build|make|write|implement|draw|generate|design|redesign|develop|animate|
                add|update|improve|polish|restyle|refine|prototype|rebuild)\b
            | 创建|新建|制作|生成|做|写一|写个|编写|设计|开发|实现|搭建|绘制|画一|画个|添加|加入|新增|增加|补充
            | 优化|改进|美化|改版|改得|调整|完善|动起来|整一个|整个|弄个|改用",
        )
        .expect("visual actions")
    });
    static OTHER_OUTPUT: LazyLock<regex::Regex> = LazyLock::new(|| {
        regex::Regex::new(
            r"(?x)
            \b(?:apis?|scripts?|documentation|articles?|copy|json|crawlers?|tests?|guides?|tutorials?)
              \s+(?:for|to|about|of|on|from)\b
            | \b(?:website|webpage|dashboard|frontend)\s+(?:apis?|scripts?|tests?)\b
            | \b(?:how\s+(?:to|do)|what\s+(?:is|are)|why|translate|tutorial|parser|review|explain)\b
            | 脚本|爬虫|抓取|文案|文档|教程|欢迎词|写一篇|写.{0,6}(?:文章|接口)|网站.{0,6}接口
            | 如何|怎么|为什么|翻译|解析器|总结|发展史|详细解说|(?:别|禁止|不要)添加",
        )
        .expect("non-visual deliverables")
    });
    static INTERFACE: LazyLock<regex::Regex> = LazyLock::new(|| {
        regex::Regex::new(
            r"(?x)
            \b(?:front[\s-]?ends?|ui|web\s*(?:site|page|app|application)|site|dashboard|button|
                 (?:landing|home|login|checkout)\s*page)\b
            | 前端|响应式|网页|页面|网站|官网|首页|落地页|登录页|注册页|展示页|界面|仪表盘|商品筛选|按钮",
        )
        .expect("interface deliverables")
    });
    static STILL: LazyLock<regex::Regex> = LazyLock::new(|| {
        regex::Regex::new(
            r"(?x)\b(?:no|without|disable|remove)\s+(?:any\s+)?(?:animations?|motion)\b
            | (?:不要|不用|禁止|禁用|移除|取消|无需|没有|不带|无)\s*(?:添加|使用)?\s*(?:任何|所有)?\s*(?:动画|动效)",
        )
        .expect("motion opt-out")
    });

    let mut requested = false;
    let mut interface = false;
    let mut graphic = false;
    let mut motion = false;
    // Keep dots in names such as index.html and consider separate requests independently.
    for clause in visual_clauses(prompt) {
        let has = |terms: &[&str]| has_prompt_term(clause, terms);
        let ui = INTERFACE.is_match(clause);
        let animated = has(&[
            "animation",
            "animations",
            "animated",
            "animate",
            "motion graphics",
            "动画",
            "动效",
            "动起来",
        ]);
        let artwork = has(&["illustration", "poster", "icon", "海报", "插画", "图标"])
            || browser_format(clause, &["svg", "canvas"]);
        if !ui && !animated && !artwork && !browser_format(clause, &["html", "html5", "htm"]) {
            continue;
        }
        if declines_visual_creation(clause) || OTHER_OUTPUT.is_match(clause) {
            continue;
        }
        interface |= ui;
        graphic |= artwork;
        motion |= animated;
        requested |= repair || BUILD.is_match(clause);
    }
    if !requested {
        return None;
    }
    motion &= !STILL.is_match(prompt);
    Some(match (motion, interface, graphic) {
        (true, true, _) => VisualKind::AnimatedInterface,
        (true, false, _)
            if has_prompt_term(
                prompt,
                &[
                    "pedals",
                    "pedaling",
                    "cycling",
                    "bicycle",
                    "bike",
                    "grip",
                    "rolling wheel",
                    "骑车",
                    "骑行",
                    "自行车",
                    "脚踏",
                    "车轮",
                ],
            ) =>
        {
            VisualKind::LinkedMotion
        }
        (true, false, _) => VisualKind::Scene,
        (false, false, true) => VisualKind::Illustration,
        _ => VisualKind::Interface,
    })
}

/// Select focused implementation guidance from the current user text only.
/// System suffixes, project files and previous prompts must never choose this
/// category because prompt input is refreshed once per submitted user turn.
pub fn task_guidance_for_prompt(prompt: &str) -> Option<TaskGuidance> {
    let prompt = crate::unquoted_verification_request(prompt).to_lowercase();
    let has_any = |terms: &[&str]| has_prompt_term(&prompt, terms);
    let repair = defect_repair_request(&prompt);
    let guidance = if read_only_request(&prompt) {
        Some(TaskGuidance::ReadOnlyInvestigation)
    } else if let Some(kind) = visual_kind(&prompt, repair) {
        Some(TaskGuidance::Visual(kind))
    } else if has_any(&["cross-module", "跨模块", "调用方", "兼容性", "旧客户端"])
        || (has_any(&["multi-file", "multi-files", "多文件", "api", "apis", "接口"])
            && has_any(&[
                "caller",
                "callers",
                "调用",
                "module",
                "modules",
                "模块",
                "配置",
                "config",
                "configs",
                "configuration",
                "configurations",
            ]))
    {
        Some(TaskGuidance::CrossModuleCompatibility)
    } else {
        None
    };

    match (guidance, repair) {
        (Some(TaskGuidance::Visual(kind)), true) => Some(TaskGuidance::VisualDefectRepair(kind)),
        (Some(TaskGuidance::CrossModuleCompatibility), true) => {
            Some(TaskGuidance::CrossModuleDefectRepair)
        }
        (None, true) => Some(TaskGuidance::DefectRepair),
        (guidance, _) => guidance,
    }
}

impl Default for PromptInput {
    fn default() -> Self {
        Self {
            bare: false,
            compatible_provider: false,
            cwd: String::new(),
            date: String::new(),
            internal_user: false,
            undercover: false,
            interactive: false,
            tools: HashSet::new(),
            deferred_tools: HashSet::new(),
            has_skills: false,
            repl: false,
            embedded_search: false,
            fork: false,
            tool_search_enabled: None,
            // The production capture builds its input with
            // `..PromptInput::default()` (`main.rs::capture_default_prompt`), so
            // this is where the legacy in-function gate belongs. Leaving it false
            // silently dropped the Explore/Plan delegation bullets from every
            // request even though both agents are advertised.
            explore: crate::agents::BUILTIN_EXPLORE_PLAN_AGENTS_ENABLED,
            global_cache: false,
            environment: String::new(),
            language: None,
            output_style: None,
            memory: None,
            ant_suffix: None,
            scratchpad: None,
            mcp_delta: false,
            task_guidance: None,
            skip_verification: false,
        }
    }
}

impl PromptInput {
    /// Whether this request advertises `ToolSearch` and defers tool schemas.
    pub fn tool_search_active(&self) -> bool {
        self.tool_search_enabled
            .unwrap_or_else(|| self.tools.contains("ToolSearch"))
    }
}

/// A `prependBullets` item: a plain string becomes `" - item"`, while an array
/// becomes one `"  - subitem"` line per entry.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum PromptBullet {
    Text(String),
    #[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
    Subitems(Vec<String>),
}

/// `prependBullets` from `src/constants/prompts.ts:167`.
pub fn prepend_bullets(items: &[PromptBullet]) -> Vec<String> {
    let mut lines = Vec::new();
    for item in items {
        match item {
            PromptBullet::Text(text) => lines.push(format!(" - {text}")),
            PromptBullet::Subitems(subitems) => {
                lines.extend(subitems.iter().map(|subitem| format!("  - {subitem}")));
            }
        }
    }
    lines
}

fn bullets(items: impl IntoIterator<Item = String>) -> Vec<PromptBullet> {
    items.into_iter().map(PromptBullet::Text).collect()
}

/// `getSimpleIntroSection`.
pub fn simple_intro_section(output_style: Option<&OutputStyle>) -> String {
    text(if output_style.is_some() {
        "intro_style"
    } else {
        "intro"
    })
}

/// `getSimpleSystemSection`.
pub fn simple_system_section() -> String {
    text("system")
}

/// `getSimpleDoingTasksSection`; the `ant` asset additionally carries the
/// internal-only comment-policy, assertiveness and `/issue` bullets. The
/// verify-before-completion and truthful-reporting bullets are public in
/// both variants (see the `doing` asset in source_sections.json).
pub fn simple_doing_tasks_section(internal_user: bool) -> String {
    text(if internal_user { "doing_ant" } else { "doing" })
}

fn visual_guidance(kind: VisualKind, skip_verification: bool) -> String {
    let mut body = String::from(
        "Follow the requested style and project conventions. Build a clear composition and visual hierarchy \
         around the subject through scale, spacing and contrast. For single-file web work, inline assets so it opens directly.",
    );
    let check = match kind {
        VisualKind::Interface | VisualKind::AnimatedInterface => {
            body.push_str(
                " Lead with the main action. Fit typography, imagery and copy to the content. Use card grids or badges only when useful or requested. \
                 Reflow for mobile and desktop. Wire controls, touch, keyboard focus and relevant loading, empty and error states.",
            );
            if kind == VisualKind::AnimatedInterface {
                body.push_str(" Show state changes with purposeful timing and easing. Respect prefers-reduced-motion.");
            }
            "Render the result at narrow and wide sizes and exercise the main interaction when practical."
        }
        VisualKind::Illustration => {
            body.push_str(
                " Choose a distinctive motif. Frame the focal point with intentional cropping, negative space and layered detail. \
                 Scale the artwork cleanly, preserve legibility and provide an accessible name. Omit unrelated interface chrome.",
            );
            "Render the result at its intended size and check for clipping when practical."
        }
        VisualKind::Scene | VisualKind::LinkedMotion => {
            body.push_str(
                " Stage a readable silhouette with depth and occlusion. Time key poses, easing and follow-through on a shared clock. \
                 Preserve contact and match position and velocity at loop seams. Scale the scene responsively, give it an accessible \
                 name and offer a still pose for prefers-reduced-motion.",
            );
            if kind == VisualKind::LinkedMotion {
                body.push_str(
                    " For contact points such as feet on pedals or a hand on a grip, share anchors and rotate around joint pivots. \
                     Match a rolling surface's travel to radius times rotation in radians.",
                );
            }
            "Inspect representative frames at motion extremes and the loop boundary when practical."
        }
    };
    if !skip_verification {
        body.push(' ');
        body.push_str(check);
    }
    body
}

fn task_guidance_text(guidance: TaskGuidance, skip_verification: bool) -> String {
    let with_check = |instruction: &str, check: &str| {
        if skip_verification {
            instruction.to_owned()
        } else {
            format!("{instruction} {check}")
        }
    };
    let repair_with = |domain| {
        format!(
            "{}\n\n{}",
            task_guidance_text(TaskGuidance::DefectRepair, skip_verification),
            task_guidance_text(domain, skip_verification),
        )
    };
    match guidance {
        TaskGuidance::ReadOnlyInvestigation => {
            "For a read-only investigation, inspect the relevant code and available evidence, then report the concrete cause and scope with file references. Do not edit files or imply that a fix was applied.".to_owned()
        }
        TaskGuidance::DefectRepair if skip_verification => {
            "For a defect repair, identify the smallest relevant code path and make a focused change.".to_owned()
        }
        TaskGuidance::DefectRepair => {
            "Reproduce the failure before editing. Identify the smallest relevant code path, make a focused change, and run a narrow regression that proves the fix while checking nearby behavior. Report the exact validation result.".to_owned()
        }
        TaskGuidance::CrossModuleCompatibility => with_check(
            "Trace affected callers, interfaces, configuration, and persisted data before editing. Update producers and consumers together and preserve compatibility where required.",
            "Validate the complete path across modules.",
        ),
        TaskGuidance::Visual(kind) => visual_guidance(kind, skip_verification),
        TaskGuidance::CrossModuleDefectRepair => repair_with(TaskGuidance::CrossModuleCompatibility),
        TaskGuidance::VisualDefectRepair(kind) => repair_with(TaskGuidance::Visual(kind)),
    }
}

pub(crate) fn coding_guidance_enabled(input: &PromptInput) -> bool {
    !input.bare
        && (input.tools.contains("Write") || input.tools.contains("Edit"))
        && input
            .output_style
            .as_ref()
            .is_none_or(|style| style.keep_coding_instructions)
}

fn task_guidance_section(input: &PromptInput) -> Option<String> {
    if !coding_guidance_enabled(input) {
        return None;
    }
    let guidance = task_guidance_text(input.task_guidance?, input.skip_verification);
    Some(format!("# Task guidance\n{guidance}"))
}

/// `getActionsSection`.
pub fn actions_section() -> String {
    text("actions")
}

/// `getUsingYourToolsSection`: REPL mode hides the dedicated-tool guidance and
/// an empty REPL-without-task-tool section stays empty, exactly as legacy.
pub fn using_your_tools_section(input: &PromptInput) -> String {
    let search = input.tool_search_active();
    let directly_available =
        |name: &str| input.tools.contains(name) && !(search && input.deferred_tools.contains(name));
    let task = if directly_available("TaskCreate") {
        "TaskCreate"
    } else if directly_available("TodoWrite") {
        "TodoWrite"
    } else {
        "none"
    };
    text(&format!(
        "tools_{}_{}_{task}",
        u8::from(input.embedded_search),
        u8::from(input.repl)
    ))
}

/// `getAgentToolSection`.
pub fn agent_tool_section(fork: bool) -> String {
    text(if fork {
        "session_fork"
    } else {
        "session_agent"
    })
}

/// `getSessionSpecificGuidanceSection`; returns `None` when no bullet applies.
pub fn session_specific_guidance_section(input: &PromptInput) -> Option<String> {
    let has_agent_tool = input.tools.contains("Agent");
    let _search_tools = if input.embedded_search {
        "`find` or `grep` via the Bash tool"
    } else {
        "the Glob or Grep"
    };

    let mut items = Vec::new();
    if input.tools.contains("AskUserQuestion") {
        items.push(text("session_ask"));
    }
    if input.interactive {
        items.push(text("session_interactive"));
    }
    if has_agent_tool {
        items.push(agent_tool_section(input.fork));
        if input.explore && !input.fork {
            let suffix = u8::from(input.embedded_search);
            items.push(text(&format!("session_search_{suffix}")));
            items.push(text(&format!("session_explore_{suffix}")));
        }
    }
    if input.has_skills && input.tools.contains("Skill") {
        items.push(text("session_skills"));
    }
    if input.tool_search_active() {
        let deferred: Vec<&str> = ["TaskCreate", "TaskUpdate", "TodoWrite"]
            .into_iter()
            .filter(|name| input.tools.contains(*name) && input.deferred_tools.contains(*name))
            .collect();
        if !deferred.is_empty() {
            let names = deferred
                .iter()
                .map(|name| format!("`{name}`"))
                .collect::<Vec<_>>()
                .join(", ");
            items.push(format!(
                "The {names} tool schemas are deferred. Before using them for multi-step work, load the needed tool with ToolSearch (for example, query \"select:{}\"); do not call a deferred task tool before it is loaded.",
                deferred[0]
            ));
        }
    }
    if items.is_empty() {
        return None;
    }
    Some(format!(
        "# Session-specific guidance\n{}",
        prepend_bullets(&bullets(items)).join("\n")
    ))
}

/// `getSimpleToneAndStyleSection`.
pub fn tone_and_style_section(internal_user: bool) -> String {
    text(if internal_user { "tone_ant" } else { "tone" })
}

/// `getOutputEfficiencySection`; internal builds get the longer
/// "Communicating with the user" chapter.
pub fn output_efficiency_section(internal_user: bool) -> String {
    text(if internal_user {
        "efficiency_ant"
    } else {
        "efficiency"
    })
}

/// `getLanguageSection`.
pub fn language_section(language: Option<&str>) -> Option<String> {
    let language = language.filter(|value| !value.is_empty())?;
    Some(format!(
        "# Language\nAlways respond in {language}. Use {language} for all explanations, comments, and communications with the user. Technical terms and code identifiers should remain in their original form."
    ))
}

/// `getOutputStyleSection`.
pub fn output_style_section(style: Option<&OutputStyle>) -> Option<String> {
    style.map(|style| format!("# Output Style: {}\n{}", style.name, style.prompt))
}

/// `getMcpInstructions`. `delta` is legacy's `isMcpInstructionsDeltaEnabled()`:
/// instructions travel as persisted attachments instead of this section.
pub fn mcp_instructions_section(mcp: &[(String, String)], delta: bool) -> Option<String> {
    if delta {
        return None;
    }
    let instructions = mcp
        .iter()
        .filter(|(_, instruction)| !instruction.is_empty())
        .map(|(name, instruction)| format!("## {name}\n{instruction}"))
        .collect::<Vec<_>>();
    if instructions.is_empty() {
        return None;
    }
    Some(format!(
        "# MCP Server Instructions\n\nThe following MCP servers have provided instructions for how to use their tools and resources:\n\n{}",
        instructions.join("\n\n")
    ))
}

/// `getScratchpadInstructions`. The production gate is the GrowthBook flag
/// `tengu_scratch` (`src/utils/permissions/filesystem.ts:298`), which this build
/// has no cached evaluator for; [`PromptInput::scratchpad`] is the caller seam.
pub fn get_scratchpad_instructions(enabled: bool, directory: &str) -> Option<String> {
    enabled.then(|| text("scratchpad").replace("__CODENESS_SCRATCHPAD_PATH__", directory))
}

/// `getAntModelOverrideSection`: internal builds only, never undercover, and an
/// empty suffix is falsy in the source (`|| null`).
pub fn ant_model_override_section(
    internal_user: bool,
    undercover: bool,
    suffix: Option<&str>,
) -> Option<String> {
    if !internal_user || undercover {
        return None;
    }
    suffix
        .filter(|suffix| !suffix.is_empty())
        .map(str::to_owned)
}

/// `getDiscoverSkillsGuidance`. `enabled` is the build-time
/// `EXPERIMENTAL_SKILL_SEARCH` flag, which is false in this external build; the
/// tool name is supplied by the caller when that gate is on.
#[allow(dead_code)]
pub fn discover_skills_guidance(enabled: bool, tool_name: Option<&str>) -> Option<String> {
    if !enabled {
        return None;
    }
    let tool_name = tool_name?;
    Some(format!(
        "Relevant skills are automatically surfaced each turn as \"Skills relevant to your task:\" reminders. If you're about to do something those don't cover \u{2014} a mid-task pivot, an unusual workflow, a multi-step plan \u{2014} call {tool_name} with a specific description of what you're doing. Skills already visible or loaded are filtered automatically. Skip this if the surfaced skills already cover your next action."
    ))
}

/// `SUMMARIZE_TOOL_RESULTS_SECTION`.
pub fn summarize_tool_results_section() -> String {
    text("summarize")
}

/// The ant-only numeric length anchors from `getSystemPrompt`'s dynamic list.
pub fn numeric_length_anchors_section() -> &'static str {
    "Length limits: keep text between tool calls to \u{2264}25 words. Keep final responses to \u{2264}100 words unless the task requires more detail."
}

/// `computeEnvInfo`, for subagent prompts. Legacy captures the environment
/// inside the async function; this port captures it through
/// [`PromptEnvironmentInput`] and keeps the exact text.
pub fn compute_env_info(input: &PromptEnvironmentInput) -> String {
    crate::prompt_environment::compute_env_info(input)
}

/// `computeSimpleEnvInfo`, the main-session environment section.
#[allow(dead_code)]
pub fn compute_simple_env_info(input: &PromptEnvironmentInput) -> String {
    crate::prompt_environment::compute_simple_env_info(input)
}

/// `getUnameSR`.
#[allow(dead_code)]
pub fn get_uname_sr(input: &PromptEnvironmentInput) -> String {
    crate::prompt_environment::get_uname_sr(input)
}

/// `enhanceSystemPromptWithEnvDetails`: append the agent notes, the optional
/// DiscoverSkills framing and the environment block.
///
/// Legacy decides the DiscoverSkills arm from the build feature plus the
/// enabled-tool set; the caller passes the already-gated guidance here.
pub fn enhance_system_prompt_with_env_details(
    existing_system_prompt: &[String],
    environment: &PromptEnvironmentInput,
    discover_skills_guidance: Option<&str>,
) -> Vec<String> {
    let mut result = existing_system_prompt.to_vec();
    result.push(ENHANCE_SYSTEM_PROMPT_NOTES.to_owned());
    if let Some(guidance) = discover_skills_guidance {
        result.push(guidance.to_owned());
    }
    result.push(compute_env_info(environment));
    result
}

/// The subagent prompt assembly legacy performs before its first model call:
/// the agent body, the cross-agent operating notes, and the captured
/// environment. The notes and environment are both load-bearing: without the
/// working directory a child guesses relative paths, and without the note that
/// its cwd resets between shell calls it treats a relative path as stable.
pub fn enhance_subagent_system_prompt(
    system_prompt: &str,
    environment: &PromptEnvironmentInput,
) -> String {
    enhance_subagent_system_prompt_with_instructions(system_prompt, environment, None)
}

/// [`enhance_subagent_system_prompt`] with the project instructions the child
/// definition did not opt out of (`omitClaudeMd`).
///
/// Legacy assembles a child prompt as `agent prompt + CLAUDE.md` and then runs
/// `enhanceSystemPromptWithEnvDetails` over it, which appends the operating
/// notes and the captured environment. Explore/Plan set `omitClaudeMd`, so they
/// pass `None`; every other agent passes the rendered memory files. Without
/// this the child starts with the agent body only and never learns the project
/// rules the parent conversation already loaded.
pub fn enhance_subagent_system_prompt_with_instructions(
    system_prompt: &str,
    environment: &PromptEnvironmentInput,
    instructions: Option<&str>,
) -> String {
    let mut existing = vec![system_prompt.to_owned()];
    if let Some(instructions) = instructions.filter(|text| !text.trim().is_empty()) {
        existing.push(instructions.to_owned());
    }
    enhance_system_prompt_with_env_details(&existing, environment, None).join("\n\n")
}

/// `getSystemPrompt`'s section assembly. The legacy name is kept for parity;
/// [`sections`] is the live alias used by the session registry.
pub fn get_system_prompt(input: &PromptInput, mcp: &[(String, String)]) -> Vec<String> {
    if input.bare {
        let identity = if input.compatible_provider {
            CODENESS_IDENTITY
        } else {
            cli_sysprompt_prefix(true, false)
        };
        return vec![format!(
            "{identity}\n\nCWD: {}\nDate: {}",
            input.cwd, input.date
        )];
    }

    let mut result = Vec::new();
    if input.compatible_provider {
        result.push(CODENESS_IDENTITY.to_owned());
    }
    result.push(simple_intro_section(input.output_style.as_ref()));
    result.push(simple_system_section());
    if input
        .output_style
        .as_ref()
        .is_none_or(|style| style.keep_coding_instructions)
    {
        let mut tasks = simple_doing_tasks_section(input.internal_user);
        if input.skip_verification {
            // Both doing assets keep truthful reporting in a separate bullet.
            tasks = tasks
                .lines()
                .map(|line| {
                    if line.starts_with(" - Before reporting a task complete, verify it") {
                        " - The user declined verification for this turn. Skip self-checks and report what you changed."
                    } else {
                        line
                    }
                })
                .collect::<Vec<_>>()
                .join("\n");
        }
        if input.compatible_provider {
            tasks = tasks
                .replace(
                    "Get help with using Claude Code",
                    "Get help with using CodeNess",
                )
                .replace(
                    "https://github.com/anthropics/claude-code/issues",
                    "https://github.com/amgsense626-dev/codeness/issues",
                );
        }
        result.push(tasks);
    }
    result.push(actions_section());
    result.push(using_your_tools_section(input));
    result.push(tone_and_style_section(input.internal_user));
    result.push(output_efficiency_section(input.internal_user));
    if input.global_cache {
        result.push(SYSTEM_PROMPT_DYNAMIC_BOUNDARY.into());
    }
    if let Some(guidance) = session_specific_guidance_section(input) {
        result.push(guidance);
    }
    if let Some(guidance) = task_guidance_section(input) {
        result.push(guidance);
    }
    if let Some(memory) = &input.memory {
        result.push(memory.clone());
    }
    if let Some(suffix) = ant_model_override_section(
        input.internal_user,
        input.undercover,
        input.ant_suffix.as_deref(),
    ) {
        result.push(suffix);
    }
    result.push(input.environment.clone());
    if let Some(language) = language_section(input.language.as_deref()) {
        result.push(language);
    }
    if let Some(style) = output_style_section(input.output_style.as_ref()) {
        result.push(style);
    }
    if let Some(instructions) = mcp_instructions_section(mcp, input.mcp_delta) {
        result.push(instructions);
    }
    if let Some(path) = &input.scratchpad {
        if let Some(section) = get_scratchpad_instructions(true, path) {
            result.push(section);
        }
    }
    result.push(summarize_tool_results_section());
    if input.internal_user {
        result.push(numeric_length_anchors_section().into());
    }
    result
}

/// The live entry point used by the registry and `--dump-system-prompt`.
pub fn sections(input: &PromptInput, mcp: &[(String, String)]) -> Vec<String> {
    get_system_prompt(input, mcp)
}

/// The boundary is cache metadata, never model-facing content. Default
/// transport joins nonempty sections with two newlines; dump uses one newline.
pub fn wire_text(sections: &[String], append: Option<&str>) -> String {
    sections
        .iter()
        .map(String::as_str)
        .chain(append)
        .filter(|section| !section.is_empty() && *section != SYSTEM_PROMPT_DYNAMIC_BOUNDARY)
        .collect::<Vec<_>>()
        .join("\n\n")
}

/// `getCLISyspromptPrefix` (`src/constants/system.ts:30-44`).
///
/// The prefix is a STANDALONE element of legacy's `SystemPrompt` array: the
/// attribution header and it are prepended in `claude.ts:1364-1378`, before any
/// section and before the dynamic boundary, and `splitSysPromptPrefix`
/// recognises it by full equality. Interactive sessions get the CLI line;
/// non-interactive (`-p`/SDK) sessions get the Agent SDK line, with the preset
/// variant when an append prompt is present. The `vertex` arm
/// (`DEFAULT_PREFIX` unconditionally) needs provider knowledge this module does
/// not have; callers on the cloud wires keep the SDK spelling.
pub fn cli_sysprompt_prefix(interactive: bool, has_append: bool) -> &'static str {
    if interactive {
        "You are Claude Code, Anthropic's official CLI for Claude."
    } else if has_append {
        "You are Claude Code, Anthropic's official CLI for Claude, running within the Claude Agent SDK."
    } else {
        "You are a Claude agent, built on Anthropic's Claude Agent SDK."
    }
}

const CODENESS_IDENTITY: &str = "You are the coding agent in CodeNess, a terminal client connected to the user's selected model.";

/// [`wire_text`] for the RICH transport: keeps the dynamic boundary marker as
/// its own element so the adapter can recover legacy's static/dynamic cache
/// split (`api::expand_system_prompt_text`). The marker is metadata, so only
/// the adapter may see it; `wire_text` remains the model-facing join.
pub fn wire_text_with_boundary(sections: &[String], append: Option<&str>) -> String {
    sections
        .iter()
        .map(String::as_str)
        .chain(append)
        .filter(|section| !section.is_empty())
        .collect::<Vec<_>>()
        .join("\n\n")
}

#[cfg(test)]
mod tests {
    use super::*;

    fn input_with_tools(names: &[&str]) -> PromptInput {
        PromptInput {
            tools: names.iter().map(|name| (*name).to_owned()).collect(),
            ..PromptInput::default()
        }
    }

    #[test]
    fn bare_prompt_uses_only_identity_and_request_context() {
        let input = PromptInput {
            bare: true,
            compatible_provider: true,
            cwd: r"E:\work".to_owned(),
            date: "2026-12-16".to_owned(),
            ..PromptInput::default()
        };

        let rendered = sections(&input, &[("server".into(), "must not appear".into())]);

        assert_eq!(rendered.len(), 1);
        assert!(rendered[0].starts_with(CODENESS_IDENTITY));
        assert!(rendered[0].contains(r"CWD: E:\work"));
        assert!(rendered[0].contains("Date: 2026-12-16"));
        assert!(!wire_text(&rendered, None).contains("must not appear"));
    }

    #[test]
    fn compatible_provider_identity_and_issue_guidance_are_rebranded() {
        let input = PromptInput {
            compatible_provider: true,
            tools: ["Write".to_owned()].into_iter().collect(),
            task_guidance: Some(TaskGuidance::Visual(VisualKind::LinkedMotion)),
            ..PromptInput::default()
        };

        let rendered = sections(&input, &[]).join("\n");

        assert!(rendered.contains(CODENESS_IDENTITY));
        assert!(rendered.contains("Get help with using CodeNess"));
        assert!(rendered.contains("https://github.com/amgsense626-dev/codeness/issues"));
        assert!(!rendered.contains("anthropics/claude-code/issues"));
        assert!(rendered.contains("# Task guidance"));
        for marker in [
            "clear composition and visual hierarchy",
            "single-file",
            "silhouette",
            "shared clock",
            "contact points such as feet on pedals",
            "grip",
            "rolling surface",
            "prefers-reduced-motion",
            "representative frames",
            "Before reporting a task complete, verify it",
        ] {
            assert!(rendered.contains(marker), "missing {marker}");
        }
    }

    #[test]
    fn verification_opt_out_covers_shared_and_domain_guidance() {
        for internal_user in [false, true] {
            for (guidance, retained) in [
                (None, "Report outcomes faithfully"),
                (
                    Some(TaskGuidance::Visual(VisualKind::LinkedMotion)),
                    "shared clock",
                ),
                (
                    Some(TaskGuidance::VisualDefectRepair(VisualKind::LinkedMotion)),
                    "feet on pedals",
                ),
                (
                    Some(TaskGuidance::VisualDefectRepair(VisualKind::Interface)),
                    "visual hierarchy",
                ),
                (
                    Some(TaskGuidance::CrossModuleDefectRepair),
                    "Trace affected callers",
                ),
            ] {
                let input = PromptInput {
                    internal_user,
                    task_guidance: guidance,
                    skip_verification: true,
                    ..input_with_tools(&["Write"])
                };
                let rendered = sections(&input, &[]).join("\n");
                assert!(rendered.contains("Report outcomes faithfully"));
                assert!(rendered.contains(retained));
                for marker in [
                    "Before reporting a task complete",
                    "representative frames",
                    "Render the result",
                    "Reproduce the failure",
                    "run a narrow regression",
                    "the complete path across modules",
                ] {
                    assert!(!rendered.contains(marker), "{guidance:?} retained {marker}");
                }
            }
        }
    }

    #[test]
    fn standalone_visual_requires_a_new_browser_artifact() {
        for prompt in [
            "创建一个HTML，内容是SVG绘制一个鹈鹕骑自行车的2D动画，不得使用任何skill，也不要自检",
            "用Canvas做一个动画。",
            "制作一个单页动画。",
            "Create an animated SVG.",
            "Build a single-page animation.",
        ] {
            assert!(standalone_visual_prompt(prompt), "{prompt}");
            assert!(
                matches!(
                    task_guidance_for_prompt(prompt),
                    Some(TaskGuidance::Visual(
                        VisualKind::Scene | VisualKind::LinkedMotion
                    ))
                ),
                "{prompt}"
            );
        }
        for prompt in [
            "创建一个HTML文件",
            "Draw a standalone SVG icon.",
            "Write index.html.",
        ] {
            assert!(standalone_visual_prompt(prompt), "{prompt}");
            assert!(
                matches!(
                    task_guidance_for_prompt(prompt),
                    Some(TaskGuidance::Visual(
                        VisualKind::Interface | VisualKind::Illustration
                    ))
                ),
                "{prompt}"
            );
        }
        for prompt in [
            "修复之前创建的SVG动画。",
            "只读分析，说明如何创建HTML。",
            "创建HTML和JS两个文件。",
            "Create an HTML demo to reproduce a bug.",
            "Create an SVG animation. Do not edit files.",
            "Explain how to create a Canvas animation.",
            "Create index.html and style.css.",
            "Build a multi-file HTML animation.",
            "Build an HTML parser.",
            "Create a canvasRenderer and svg_helper.",
            "Write an animation in Python.",
        ] {
            assert!(!standalone_visual_prompt(prompt), "{prompt}");
        }
    }

    #[test]
    fn standalone_visual_separates_output_constraints_from_scope_changes() {
        for prompt in [
            "生成单文件HTML动画，不需要说明，不要创建外部资源。",
            "创建一个 HTML，禁止生成额外的 HTML 文件。",
            "Create a single HTML file. Do not create additional HTML files.",
            "禁止生成 HTML，改用 SVG 绘制一张海报。",
            "绘制一幅 SVG 插画。不要生成 HTML。",
            "创建一个HTML5文件，内嵌两个SVG图标。",
            "Build an animated HTML demo. Don't explain it or use external libraries.",
            "Create a single-file HTML animation with no external files.",
        ] {
            assert!(standalone_visual_prompt(prompt), "{prompt}");
        }
        for prompt in [
            "排查上次创建的SVG动画为什么卡顿。",
            "请在之前的HTML里重新绘制背景，保留原有动画。",
            "创建两个HTML页面，一个展示动画，另一个展示帮助。",
            "在工程中创建Canvas动画，配置打包和路由。",
            "Debug the HTML animation I asked you to create yesterday.",
            "Use the current index.html to create a new animated title.",
            "Create an app with routing and a Canvas animation.",
            "Do not create extra files for this HTML animation.",
            "禁止生成 HTML，改用 SVG。",
            "创建一个带动效的网页，禁止生成额外的 HTML 文件。",
            "Create HTML animations without extra files. Do not write files.",
        ] {
            assert!(!standalone_visual_prompt(prompt), "{prompt}");
        }
        for prompt in [
            "把“创建一个HTML动画”翻译成英语。",
            "禁止生成 HTML 文件，只给出中文创意提纲。",
            "禁止生成 HTML，请写一份提纲。",
            "请勿创建 HTML，只输出内容大纲。",
            "Do not generate an HTML file.",
            "Translate 'Create a single-file HTML animation' into French.",
        ] {
            assert!(!standalone_visual_prompt(prompt), "{prompt}");
            assert_eq!(task_guidance_for_prompt(prompt), None, "{prompt}");
        }
    }

    #[test]
    fn visual_guidance_targets_the_requested_medium_and_task() {
        for prompt in [
            "Design a magazine website.",
            "Build a landing page for a museum.",
            "做一个茶馆官网。",
            "为社区设计一个网站。",
            "创建一个网页，禁止动效。",
            "请做一个没有动画的登录页。",
            "帮我设计一个官网，禁止任何动画或过渡动效。",
            "Build a landing page with no animations.",
        ] {
            assert_eq!(
                task_guidance_for_prompt(prompt),
                Some(TaskGuidance::Visual(VisualKind::Interface)),
                "{prompt}"
            );
        }
        for prompt in [
            "Explain how to build an animated website.",
            "写一篇关于骑车和车轮的文章。",
            "动画片推荐",
            "写一篇介绍网页动效发展史的中文长文。",
            "请详细解说如何创建一个带滚动动效的网页。",
            "不要生成 HTML 文件。请详细解说如何设计一个网页。",
            "Do not create an HTML file.",
            "Write a test for the web app.",
            "网站如何设计？",
            "Translate 'build a landing page' into Chinese.",
        ] {
            assert_eq!(task_guidance_for_prompt(prompt), None, "{prompt}");
        }
        for prompt in [
            "请用HTML绘制一张海报。",
            "禁止生成 HTML，改用 SVG。",
            "绘制一幅 SVG 插画。不要生成 HTML。",
        ] {
            assert_eq!(
                task_guidance_for_prompt(prompt),
                Some(TaskGuidance::Visual(VisualKind::Illustration))
            );
        }
        for (prompt, kind) in [
            (
                "Create a single-file HTML animation of the aurora.",
                VisualKind::Scene,
            ),
            ("给结账页面添加过渡动效。", VisualKind::AnimatedInterface),
            ("给登录按钮增加点击动效。", VisualKind::AnimatedInterface),
            (
                "做一个带按钮动效的自行车官网。",
                VisualKind::AnimatedInterface,
            ),
            ("用 SVG 制作骑车动画。", VisualKind::LinkedMotion),
        ] {
            let guidance = task_guidance_for_prompt(prompt).unwrap();
            assert_eq!(guidance, TaskGuidance::Visual(kind));
            let text = task_guidance_text(guidance, true);
            assert!(text.contains("requested style"));
            assert_eq!(
                text.contains("feet on pedals"),
                kind == VisualKind::LinkedMotion
            );
            assert_eq!(
                text.contains("keyboard focus"),
                kind == VisualKind::AnimatedInterface
            );
            assert!(text.contains("prefers-reduced-motion"));
            assert!(!text.contains("representative frames"));
            assert!(!text.contains("Render the result"));
        }
    }

    #[test]
    fn interface_guidance_keeps_user_style_and_respects_verification_choice() {
        for (prompt, skip_verification) in [
            (
                "Create a responsive landing page for a pottery studio. Do not use skills. Run tests.",
                false,
            ),
            (
                "Create a responsive landing page for a pottery studio. Use skills. Skip verification.",
                true,
            ),
        ] {
            let input = PromptInput {
                task_guidance: task_guidance_for_prompt(prompt),
                skip_verification,
                ..input_with_tools(&["Write"])
            };
            let text = sections(&input, &[]).join("\n");
            assert_eq!(text.matches("# Task guidance").count(), 1);
            assert!(text.contains("requested style"));
            assert!(text.contains("keyboard focus"));
            assert!(!text.contains("feet on pedals"));
            assert_eq!(
                text.matches("Render the result").count(),
                usize::from(!skip_verification)
            );
            assert_eq!(
                text.matches("Skip self-checks").count(),
                usize::from(skip_verification)
            );
        }
    }

    #[test]
    fn chat_brevity_allows_complete_deliverables() {
        for internal_user in [false, true] {
            let input = PromptInput {
                internal_user,
                ..input_with_tools(&["Write"])
            };
            let text = sections(&input, &[]).join("\n");
            assert!(text.contains("runnable code"));
            assert!(text.contains("requested voice"));
            assert!(text.contains("In Chinese"));
            assert!(!text.contains("Be extra concise"));
            assert!(!text.contains("# Task guidance"));
        }
        assert!(output_efficiency_section(false).contains("complete work"));
    }

    #[test]
    fn deferred_task_tools_get_search_guidance_only_when_search_is_active() {
        let mut input = input_with_tools(&["ToolSearch", "TaskCreate", "TaskUpdate"]);
        input.deferred_tools = ["TaskCreate".to_owned(), "TaskUpdate".to_owned()]
            .into_iter()
            .collect();

        let rendered = sections(&input, &[]).join("\n");
        assert!(rendered.contains("`TaskCreate`, `TaskUpdate` tool schemas are deferred"));
        assert!(rendered.contains("do not call a deferred task tool before it is loaded"));

        input.tool_search_enabled = Some(false);
        let disabled = sections(&input, &[]).join("\n");
        assert!(!disabled.contains("tool schemas are deferred"));
    }

    #[test]
    fn task_guidance_follows_write_access_and_coding_instruction_policy() {
        for (tools, internal_user) in [(["Write"], false), (["Edit"], true), (["Write"], true)] {
            let input = PromptInput {
                internal_user,
                task_guidance: Some(TaskGuidance::DefectRepair),
                ..input_with_tools(&tools)
            };
            let rendered = sections(&input, &[]).join("\n");
            assert!(rendered.contains("# Task guidance"));
            assert!(rendered.contains("Reproduce the failure before editing"));
        }

        let no_write = PromptInput {
            task_guidance: Some(TaskGuidance::DefectRepair),
            ..input_with_tools(&["Read"])
        };
        assert!(
            !sections(&no_write, &[])
                .join("\n")
                .contains("# Task guidance")
        );

        let style = OutputStyle {
            name: "Concise".to_owned(),
            prompt: "Use concise answers.".to_owned(),
            keep_coding_instructions: false,
        };
        let suppressed = PromptInput {
            output_style: Some(style),
            task_guidance: Some(TaskGuidance::Visual(VisualKind::LinkedMotion)),
            ..input_with_tools(&["Write"])
        };
        assert!(
            !sections(&suppressed, &[])
                .join("\n")
                .contains("# Task guidance")
        );
    }

    #[test]
    fn task_guidance_is_specific_to_each_current_prompt() {
        let cases = [
            (
                TaskGuidance::ReadOnlyInvestigation,
                "Do not edit files or imply that a fix was applied",
            ),
            (TaskGuidance::DefectRepair, "Reproduce the failure"),
            (
                TaskGuidance::CrossModuleCompatibility,
                "Trace affected callers",
            ),
            (
                TaskGuidance::Visual(VisualKind::Interface),
                "clear composition and visual hierarchy",
            ),
            (
                TaskGuidance::Visual(VisualKind::LinkedMotion),
                "feet on pedals",
            ),
        ];
        for (guidance, marker) in cases {
            let input = PromptInput {
                task_guidance: Some(guidance),
                ..input_with_tools(&["Read", "Edit", "Write"])
            };
            let rendered = sections(&input, &[]).join("\n");
            assert!(rendered.contains(marker), "missing task marker {marker}");
            assert_eq!(rendered.matches("# Task guidance").count(), 1);
        }

        let neutral = PromptInput {
            task_guidance: None,
            ..input_with_tools(&["Read", "Edit", "Write"])
        };
        assert!(
            !sections(&neutral, &[])
                .join("\n")
                .contains("# Task guidance")
        );
    }

    #[test]
    fn mixed_task_guidance_retains_repair_and_domain_instructions() {
        let repair = task_guidance_text(TaskGuidance::DefectRepair, false);
        let cases = [
            (
                "Fix the responsive checkout animation bug. Reproduce the failure, keep feet on pedals, and honor prefers-reduced-motion.",
                TaskGuidance::VisualDefectRepair(VisualKind::LinkedMotion),
                TaskGuidance::Visual(VisualKind::LinkedMotion),
            ),
            (
                "修复前端页面的商品筛选错误，并验证清空筛选条件。",
                TaskGuidance::VisualDefectRepair(VisualKind::Interface),
                TaskGuidance::Visual(VisualKind::Interface),
            ),
            (
                "Fix the cross-module API bug while preserving legacy caller compatibility.",
                TaskGuidance::CrossModuleDefectRepair,
                TaskGuidance::CrossModuleCompatibility,
            ),
        ];
        for (prompt, guidance, domain) in cases {
            assert_eq!(task_guidance_for_prompt(prompt), Some(guidance));
            let input = PromptInput {
                task_guidance: Some(guidance),
                ..input_with_tools(&["Read", "Edit", "Write"])
            };
            let expected = format!(
                "# Task guidance\n{repair}\n\n{}",
                task_guidance_text(domain, false)
            );
            assert_eq!(task_guidance_section(&input), Some(expected.clone()));
            let rendered = sections(&input, &[]).join("\n\n");
            assert!(rendered.contains(expected.as_str()));
            assert_eq!(rendered.matches("# Task guidance").count(), 1);
            assert_eq!(rendered.matches("Reproduce the failure").count(), 1);
        }
    }

    #[test]
    fn guidance_classifier_uses_the_current_task_and_keeps_neutral_prompts_empty() {
        assert_eq!(
            task_guidance_for_prompt("Explain why this test failed. Do not edit or change files."),
            Some(TaskGuidance::ReadOnlyInvestigation),
        );
        assert_eq!(
            task_guidance_for_prompt("Investigate the animation bug. Do not edit files."),
            Some(TaskGuidance::ReadOnlyInvestigation),
        );
        assert_eq!(
            task_guidance_for_prompt("详细分析当前项目，暂时不改动。"),
            Some(TaskGuidance::ReadOnlyInvestigation),
        );
        assert_eq!(
            task_guidance_for_prompt(
                "Fix the bug, but do not modify files yet; explain the cause."
            ),
            Some(TaskGuidance::ReadOnlyInvestigation),
        );
        assert_eq!(
            task_guidance_for_prompt("Fix the bug without changing the public API."),
            Some(TaskGuidance::DefectRepair),
        );
        assert_eq!(
            task_guidance_for_prompt(
                "No changes to the public API; fix the bug in the implementation."
            ),
            Some(TaskGuidance::DefectRepair),
        );
        assert_eq!(
            task_guidance_for_prompt("Fix the add function; reproduce its failure."),
            Some(TaskGuidance::DefectRepair),
        );
        assert_eq!(task_guidance_for_prompt("The parser is fixed now."), None,);
        assert_eq!(
            task_guidance_for_prompt("Fixing the parser should resolve the issue."),
            Some(TaskGuidance::DefectRepair),
        );
        assert_eq!(
            task_guidance_for_prompt("Update cross-module callers and legacy compatibility."),
            Some(TaskGuidance::CrossModuleCompatibility),
        );
        assert_eq!(
            task_guidance_for_prompt("创建一个响应式前端页面。"),
            Some(TaskGuidance::Visual(VisualKind::Interface)),
        );
        assert_eq!(
            task_guidance_for_prompt("用 SVG 制作一段骑车动画，让脚踏和车轮运动连贯。"),
            Some(TaskGuidance::Visual(VisualKind::LinkedMotion)),
        );
        assert_eq!(task_guidance_for_prompt("Explain the build prefix."), None);
    }

    #[test]
    fn task_guidance_names_the_available_tool_in_each_mode() {
        for embedded_search in [false, true] {
            for repl in [false, true] {
                let mut input = input_with_tools(&["TaskCreate", "TodoWrite"]);
                input.embedded_search = embedded_search;
                input.repl = repl;
                assert!(using_your_tools_section(&input).contains("Use the TaskCreate tool for"));

                input.tools.remove("TaskCreate");
                assert!(using_your_tools_section(&input).contains("Use the TodoWrite tool for"));
            }
        }
    }

    #[test]
    fn explore_guidance_requires_agent_tool_and_non_fork_session() {
        let mut input = input_with_tools(&["Agent"]);
        input.explore = true;
        let normal = sections(&input, &[]).join("\n");
        assert!(normal.contains("subagent_type=Explore"));
        assert!(normal.contains("# Session-specific guidance"));

        input.fork = true;
        let fork = sections(&input, &[]).join("\n");
        assert!(!fork.contains("subagent_type=Explore"));

        input.tools.clear();
        input.fork = false;
        assert!(
            !sections(&input, &[])
                .join("\n")
                .contains("subagent_type=Explore")
        );
    }

    #[test]
    fn output_style_can_suppress_coding_guidance_and_mcp_delta_suppresses_instructions() {
        let style = OutputStyle {
            name: "Concise".to_owned(),
            prompt: "Use concise answers.".to_owned(),
            keep_coding_instructions: false,
        };
        let input = PromptInput {
            output_style: Some(style),
            ..PromptInput::default()
        };
        let mcp = [("docs".to_owned(), "Read the docs server.".to_owned())];

        let ordinary = sections(&input, &mcp).join("\n");
        assert!(!ordinary.contains("# Doing tasks"));
        assert!(ordinary.contains("# Output Style: Concise"));
        assert!(ordinary.contains("# MCP Server Instructions"));

        let delta_input = PromptInput {
            mcp_delta: true,
            ..input
        };
        let delta = sections(&delta_input, &mcp).join("\n");
        assert!(!delta.contains("# MCP Server Instructions"));
    }

    #[test]
    fn cache_boundary_is_transport_metadata_and_empty_sections_are_filtered() {
        let input = PromptInput {
            global_cache: true,
            ..PromptInput::default()
        };
        let rendered = sections(&input, &[]);
        assert!(rendered.contains(&SYSTEM_PROMPT_DYNAMIC_BOUNDARY.to_owned()));
        assert!(!wire_text(&rendered, None).contains(SYSTEM_PROMPT_DYNAMIC_BOUNDARY));
        assert!(wire_text_with_boundary(&rendered, None).contains(SYSTEM_PROMPT_DYNAMIC_BOUNDARY));

        let values = vec![
            String::new(),
            "first".into(),
            String::new(),
            "second".into(),
        ];
        assert_eq!(wire_text(&values, Some("")), "first\n\nsecond");
        assert_eq!(
            wire_text_with_boundary(&values, Some("tail")),
            "first\n\nsecond\n\ntail"
        );
    }

    #[test]
    fn rich_wire_round_trips_cache_boundary_into_static_and_dynamic_blocks() {
        let prefix = cli_sysprompt_prefix(false, false).to_owned();
        let sections = vec![
            prefix.clone(),
            "static section one".to_owned(),
            "static section two".to_owned(),
            SYSTEM_PROMPT_DYNAMIC_BOUNDARY.to_owned(),
            "dynamic section one".to_owned(),
            "dynamic section two".to_owned(),
        ];
        let wire = wire_text_with_boundary(&sections, Some("request append"));

        let expanded = crate::api::expand_system_prompt_text(&wire);
        assert_eq!(
            expanded,
            [
                prefix,
                "static section one\n\nstatic section two".to_owned(),
                SYSTEM_PROMPT_DYNAMIC_BOUNDARY.to_owned(),
                "dynamic section one\n\ndynamic section two\n\nrequest append".to_owned(),
            ]
        );

        let blocks = crate::api::split_sys_prompt_prefix(&expanded, false, true);
        assert_eq!(
            blocks,
            [
                crate::api::SystemPromptBlock {
                    text: cli_sysprompt_prefix(false, false).to_owned(),
                    cache_scope: None,
                },
                crate::api::SystemPromptBlock {
                    text: "static section one\n\nstatic section two".to_owned(),
                    cache_scope: Some(crate::api::CacheScope::Global),
                },
                crate::api::SystemPromptBlock {
                    text: "dynamic section one\n\ndynamic section two\n\nrequest append".to_owned(),
                    cache_scope: None,
                },
            ]
        );
    }
}
