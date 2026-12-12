//! The narrative-section half of `/insights`.
//!
//! Legacy spends one model call per report section and runs the seven
//! independent prompts concurrently (`INSIGHT_SECTIONS`,
//! `src/commands/insights.ts:1336-1495`, dispatched at `:1668-1672`), then
//! writes `at_a_glance` last because its prompt quotes the other sections'
//! output (`:1683-1795`). Fractional failures are swallowed: a section whose
//! call throws or whose reply carries no JSON object is dropped, and the
//! remaining sections still render (`:1572-1610`).
//!
//! This port keeps that shape but not the provider: the caller supplies the
//! model call as a closure, so [`generate_narratives`] is exercised in tests
//! without a network. Calls run sequentially in legacy's parallel-section
//! order, which is also what lets `at_a_glance` see the sections generated
//! before it without a second pass. `fun_ending` closes the report; the
//! `ant`-only `cc_team_improvements` / `model_behavior_improvements` sections
//! (`:1450-1481`) are excluded, as legacy excludes them for external builds.
//!
//! Known divergences, all deliberate:
//! - Legacy parses each reply as JSON and drops a section it cannot parse
//!   (`:1596-1605`); this port keeps such a reply verbatim instead, so a model
//!   that answers in prose still reaches the report. A reply that is a JSON
//!   object is flattened into the markdown-ish text the HTML renderer consumes
//!   ([`readable_text`], fields per `InsightResults`, `:1497-1570`) and is also
//!   parsed into the card shape [`SectionFields`] carries, which is what lets
//!   `insights_html` emit legacy's own card markup. Only an `Err` or a blank
//!   reply drops a section.
//! - Legacy's `at_a_glance` prompt quotes normalized lists rebuilt from the
//!   other sections' JSON (`project_areas.areas`, `what_works.impressive_
//!   workflows`, …). This port quotes each generated section's rendered text
//!   under the same headings, which carries the same content.
//! - Section order in the result is report order (`at_a_glance` first), not
//!   invocation order, so a renderer can iterate it directly.
//!
//! The aggregate is [`super::AggregatedData`]; the optional facet records are
//! the free-form fields legacy keeps per session (`SessionFacets`,
//! `insights.ts:1163-1200`) that the numeric [`super::FacetCounts`] rollup
//! does not retain. Legacy caps the three facet lists it quotes at 50 / 20 /
//! 15 (`:1617-1632`); the caps are repeated here.

use std::collections::BTreeMap;

use serde_json::{Map, Value};

use super::{AggregatedData, SessionSummary};

/// One generated narrative section, in report order.
///
/// `name` is legacy's section key (`insights.ts:1337-1493`); `title` is the
/// heading the report renders (`:1966-2269`); `content` is the model's reply
/// flattened into the markdown-ish body `insights_html` renders ([`readable_text`]).
/// A reply that is not a JSON object stays verbatim. `fields` is the same reply
/// parsed into the shape legacy's card uses ([`SectionFields`]); it is `None`
/// for a reply that is not a JSON object and for a section reply that carries
/// none of its structured fields — every one of those cases falls back to
/// `content`. Legacy's
/// per-section `maxTokens` is `8192` throughout (`:1349-1493`); applying that
/// cap belongs to the caller that owns the model call, so no field carries it
/// here.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct NarrativeSection {
    pub name: &'static str,
    pub title: &'static str,
    pub content: String,
    pub fields: Option<SectionFields>,
}

/// The parsed shape of a reply, one variant per section that renders legacy's
/// own card (`insights.ts:1966-2269`). Each variant mirrors the camel-case
/// JSON fields the section prompt asks for (`:1337-1493`), minus nothing: only
/// fields that are present are stored, so an absent field renders as absent
/// exactly like legacy's `field ? … : ''` guards.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum SectionFields {
    /// `at_a_glance`'s four coaching paragraphs (`insights.ts:1968-1980`).
    AtAGlance(AtAGlance),
    /// `project_areas.areas[]` (`insights.ts:1983-2003`).
    ProjectAreas(Vec<ProjectArea>),
    /// `interaction_style.narrative` plus `key_pattern` (`:2007-2013`).
    InteractionStyle(InteractionStyle),
    /// `what_works.intro` plus `impressive_workflows[]` (`:2020-2034`).
    BigWins(BigWins),
    /// `friction_analysis.intro` plus `categories[]` (`:2041-2059`).
    Friction(FrictionCategories),
    /// `suggestions`, the three lists legacy renders as the CLAUDE.md,
    /// feature and usage-pattern cards (`:2062-2164`).
    Suggestions(Suggestions),
    /// `on_the_horizon.intro` plus `opportunities[]` (`:2167-2188`).
    Horizon(Horizon),
    /// `fun_ending.headline` plus `detail` (`:2262-2269`).
    FunEnding(FunEnding),
}

/// `at_a_glance`'s four fields, in report order (`insights.ts:1972-1975`).
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct AtAGlance {
    pub whats_working: Option<String>,
    pub whats_hindering: Option<String>,
    pub quick_wins: Option<String>,
    pub ambitious_workflows: Option<String>,
}

impl AtAGlance {
    /// Whether the reply carried at least one of the four paragraphs; a reply
    /// with none of them keeps its text fallback instead of an empty box.
    fn is_empty(&self) -> bool {
        self.whats_working.is_none()
            && self.whats_hindering.is_none()
            && self.quick_wins.is_none()
            && self.ambitious_workflows.is_none()
    }
}

/// One `project_areas.areas[]` entry (`insights.ts:1986-1998`). Legacy prints
/// `~{session_count} sessions` in the card header, so a missing or non-integer
/// count stays `None` and the header renders without it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ProjectArea {
    pub name: String,
    pub session_count: Option<u64>,
    pub description: String,
}

/// `interaction_style`'s two fields (`insights.ts:2008-2011`). Legacy renders
/// the card only when `narrative` is present; `key_pattern` is optional.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct InteractionStyle {
    pub narrative: String,
    pub key_pattern: Option<String>,
}

/// `what_works`'s intro and cards (`insights.ts:2021-2033`). Legacy renders
/// the section only when the workflow list is non-empty.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct BigWins {
    pub intro: Option<String>,
    pub workflows: Vec<BigWin>,
}

/// One `impressive_workflows[]` entry (`insights.ts:2026-2029`).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct BigWin {
    pub title: String,
    pub description: String,
}

/// `friction_analysis`'s intro and cards (`insights.ts:2042-2058`). Legacy
/// renders the section only when the category list is non-empty.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct FrictionCategories {
    pub intro: Option<String>,
    pub categories: Vec<FrictionCategory>,
}

/// One `categories[]` entry, with its per-category `examples[]`
/// (`insights.ts:2045-2056`).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct FrictionCategory {
    pub category: String,
    pub description: String,
    pub examples: Vec<String>,
}

/// `suggestions`' three lists (`insights.ts:2062-2164`). Legacy renders each
/// list only when it is non-empty, and the section only when at least one of
/// them is.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Suggestions {
    pub claude_md_additions: Vec<ClaudeMdAddition>,
    pub features_to_try: Vec<FeatureToTry>,
    pub usage_patterns: Vec<UsagePattern>,
}

impl Suggestions {
    /// Whether the reply carried any of the three lists; a `suggestions`
    /// object with none of them keeps its text fallback.
    fn is_empty(&self) -> bool {
        self.claude_md_additions.is_empty()
            && self.features_to_try.is_empty()
            && self.usage_patterns.is_empty()
    }
}

/// One `claude_md_additions[]` entry (`insights.ts:2077-2089`). Legacy builds
/// the checkbox's `data-text` from `prompt_scaffold || where || 'Add to
/// CLAUDE.md'` plus the addition itself, so the older `where` key is kept as a
/// fallback.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ClaudeMdAddition {
    pub addition: String,
    pub why: String,
    pub prompt_scaffold: Option<String>,
}

/// One `features_to_try[]` entry (`insights.ts:2106-2131`). Legacy renders the
/// `.feature-examples` block only when `example_code` is present.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct FeatureToTry {
    pub feature: String,
    pub one_liner: String,
    pub why_for_you: String,
    pub example_code: Option<String>,
}

/// One `usage_patterns[]` entry (`insights.ts:2140-2162`). Legacy renders the
/// `.copyable-prompt-section` only when `copyable_prompt` is present.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct UsagePattern {
    pub title: String,
    pub suggestion: String,
    pub detail: Option<String>,
    pub copyable_prompt: Option<String>,
}

/// `on_the_horizon`'s intro and cards (`insights.ts:2167-2188`). Legacy renders
/// the section only when the opportunity list is non-empty.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Horizon {
    pub intro: Option<String>,
    pub opportunities: Vec<Opportunity>,
}

/// One `opportunities[]` entry (`insights.ts:2173-2184`).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Opportunity {
    pub title: String,
    pub whats_possible: String,
    pub how_to_try: Option<String>,
    pub copyable_prompt: Option<String>,
}

/// `fun_ending`'s two fields (`insights.ts:2262-2269`). Legacy renders the
/// banner only when `headline` is present; `detail` is optional.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct FunEnding {
    pub headline: String,
    pub detail: Option<String>,
}

/// The free-form fields of one legacy `SessionFacets` record that the
/// narrative prompts quote (`insights.ts:1617-1632`). The numeric rollups live
/// on [`super::FacetCounts`] instead.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct SessionFacet {
    pub brief_summary: String,
    pub outcome: String,
    pub helpfulness: String,
    pub friction_detail: Option<String>,
    pub user_instructions: Vec<String>,
}

/// Legacy stops quoting facet lists at these lengths (`insights.ts:1618-1631`).
const MAX_FACET_SUMMARIES: usize = 50;
const MAX_FRICTION_DETAILS: usize = 20;
const MAX_USER_INSTRUCTIONS: usize = 15;

/// Legacy caps the two count tables it inlines at 8 (`insights.ts:1642-1647`).
const MAX_CONTEXT_COUNTS: usize = 8;

struct SectionSpec {
    name: &'static str,
    title: &'static str,
    prompt: &'static str,
}

/// Legacy's `INSIGHT_SECTIONS` in dispatch order, minus `at_a_glance` (built
/// after the others, `insights.ts:1781-1787`) and the `ant`-only entries.
const PARALLEL_SECTIONS: &[SectionSpec] = &[
    SectionSpec {
        name: "project_areas",
        title: "Project Areas",
        prompt: r#"Analyze this Claude Code usage data and identify project areas.

RESPOND WITH ONLY A VALID JSON OBJECT:
{
  "areas": [
    {"name": "Area name", "session_count": N, "description": "2-3 sentences about what was worked on and how Claude Code was used."}
  ]
}

Include 4-5 areas. Skip internal CC operations."#,
    },
    SectionSpec {
        name: "interaction_style",
        title: "Interaction Style",
        prompt: r#"Analyze this Claude Code usage data and describe the user's interaction style.

RESPOND WITH ONLY A VALID JSON OBJECT:
{
  "narrative": "2-3 paragraphs analyzing HOW the user interacts with Claude Code. Use second person 'you'. Describe patterns: iterate quickly vs detailed upfront specs? Interrupt often or let Claude run? Include specific examples. Use **bold** for key insights.",
  "key_pattern": "One sentence summary of most distinctive interaction style"
}"#,
    },
    SectionSpec {
        name: "what_works",
        title: "Impressive Things You Did",
        prompt: r#"Analyze this Claude Code usage data and identify what's working well for this user. Use second person ("you").

RESPOND WITH ONLY A VALID JSON OBJECT:
{
  "intro": "1 sentence of context",
  "impressive_workflows": [
    {"title": "Short title (3-6 words)", "description": "2-3 sentences describing the impressive workflow or approach. Use 'you' not 'the user'."}
  ]
}

Include 3 impressive workflows."#,
    },
    SectionSpec {
        name: "friction_analysis",
        title: "Where Things Go Wrong",
        prompt: r#"Analyze this Claude Code usage data and identify friction points for this user. Use second person ("you").

RESPOND WITH ONLY A VALID JSON OBJECT:
{
  "intro": "1 sentence summarizing friction patterns",
  "categories": [
    {"category": "Concrete category name", "description": "1-2 sentences explaining this category and what could be done differently. Use 'you' not 'the user'.", "examples": ["Specific example with consequence", "Another example"]}
  ]
}

Include 3 friction categories with 2 examples each."#,
    },
    SectionSpec {
        name: "suggestions",
        title: "Features to Try",
        prompt: r#"Analyze this Claude Code usage data and suggest improvements.

## CC FEATURES REFERENCE (pick from these for features_to_try):
1. **MCP Servers**: Connect Claude to external tools, databases, and APIs via Model Context Protocol.
   - How to use: Run `claude mcp add <server-name> -- <command>`
   - Good for: database queries, Slack integration, GitHub issue lookup, connecting to internal APIs

2. **Custom Skills**: Reusable prompts you define as markdown files that run with a single /command.
   - How to use: Create `.codeness/skills/commit/SKILL.md` with instructions. Then type `/commit` to run it.
   - Good for: repetitive workflows - /commit, /review, /test, /deploy, /pr, or complex multi-step workflows

3. **Hooks**: Shell commands that auto-run at specific lifecycle events.
   - How to use: Add to `.codeness/settings.json` under "hooks" key.
   - Good for: auto-formatting code, running type checks, enforcing conventions

4. **Headless Mode**: Run Claude non-interactively from scripts and CI/CD.
   - How to use: `claude -p "fix lint errors" --allowedTools "Edit,Read,Bash"`
   - Good for: CI/CD integration, batch code fixes, automated reviews

5. **Task Agents**: Claude spawns focused sub-agents for complex exploration or parallel work.
   - How to use: Claude auto-invokes when helpful, or ask "use an agent to explore X"
   - Good for: codebase exploration, understanding complex systems

RESPOND WITH ONLY A VALID JSON OBJECT:
{
  "claude_md_additions": [
    {"addition": "A specific line or block to add to CLAUDE.md based on workflow patterns. E.g., 'Always run tests after modifying auth-related files'", "why": "1 sentence explaining why this would help based on actual sessions", "prompt_scaffold": "Instructions for where to add this in CLAUDE.md. E.g., 'Add under ## Testing section'"}
  ],
  "features_to_try": [
    {"feature": "Feature name from CC FEATURES REFERENCE above", "one_liner": "What it does", "why_for_you": "Why this would help YOU based on your sessions", "example_code": "Actual command or config to copy"}
  ],
  "usage_patterns": [
    {"title": "Short title", "suggestion": "1-2 sentence summary", "detail": "3-4 sentences explaining how this applies to YOUR work", "copyable_prompt": "A specific prompt to copy and try"}
  ]
}

IMPORTANT for claude_md_additions: PRIORITIZE instructions that appear MULTIPLE TIMES in the user data. If user told Claude the same thing in 2+ sessions (e.g., 'always run tests', 'use TypeScript'), that's a PRIME candidate - they shouldn't have to repeat themselves.

IMPORTANT for features_to_try: Pick 2-3 from the CC FEATURES REFERENCE above. Include 2-3 items for each category."#,
    },
    SectionSpec {
        name: "on_the_horizon",
        title: "On the Horizon",
        prompt: r#"Analyze this Claude Code usage data and identify future opportunities.

RESPOND WITH ONLY A VALID JSON OBJECT:
{
  "intro": "1 sentence about evolving AI-assisted development",
  "opportunities": [
    {"title": "Short title (4-8 words)", "whats_possible": "2-3 ambitious sentences about autonomous workflows", "how_to_try": "1-2 sentences mentioning relevant tooling", "copyable_prompt": "Detailed prompt to try"}
  ]
}

Include 3 opportunities. Think BIG - autonomous workflows, parallel agents, iterating against tests."#,
    },
    SectionSpec {
        name: "fun_ending",
        title: "Fun Ending",
        prompt: r#"Analyze this Claude Code usage data and find a memorable moment.

RESPOND WITH ONLY A VALID JSON OBJECT:
{
  "headline": "A memorable QUALITATIVE moment from the transcripts - not a statistic. Something human, funny, or surprising.",
  "detail": "Brief context about when/where this happened"
}

Find something genuinely interesting or amusing from the session summaries."#,
    },
];

const AT_A_GLANCE: SectionSpec = SectionSpec {
    name: "at_a_glance",
    title: "At a Glance",
    prompt: "",
};

/// Legacy's `atAGlancePrompt` (`insights.ts:1738-1779`). Braces stay literal
/// because the prompt is filled by [`str::replace`], not `format!`, so the JSON
/// template needs no escaping.
const AT_A_GLANCE_TEMPLATE: &str = r#"You're writing an "At a Glance" summary for a Claude Code usage insights report for Claude Code users. The goal is to help them understand their usage and improve how they can use Claude better, especially as models improve.

Use this 4-part structure:

1. **What's working** - What is the user's unique style of interacting with Claude and what are some impactful things they've done? You can include one or two details, but keep it high level since things might not be fresh in the user's memory. Don't be fluffy or overly complimentary. Also, don't focus on the tool calls they use.

2. **What's hindering you** - Split into (a) Claude's fault (misunderstandings, wrong approaches, bugs) and (b) user-side friction (not providing enough context, environment issues -- ideally more general than just one project). Be honest but constructive.

3. **Quick wins to try** - Specific Claude Code features they could try from the examples below, or a workflow technique if you think it's really compelling. (Avoid stuff like "Ask Claude to confirm before taking actions" or "Type out more context up front" which are less compelling.)

4. **Ambitious workflows for better models** - As we move to much more capable models over the next 3-6 months, what should they prepare for? What workflows that seem impossible now will become possible? Draw from the appropriate section below.

Keep each section to 2-3 not-too-long sentences. Don't overwhelm the user. Don't mention specific numerical stats or underlined_categories from the session data below. Use a coaching tone.

RESPOND WITH ONLY A VALID JSON OBJECT:
{
  "whats_working": "(refer to instructions above)",
  "whats_hindering": "(refer to instructions above)",
  "quick_wins": "(refer to instructions above)",
  "ambitious_workflows": "(refer to instructions above)"
}

SESSION DATA:
{SESSION_DATA}

## Project Areas (what user works on)
{PROJECT_AREAS}

## Big Wins (impressive accomplishments)
{BIG_WINS}

## Friction Categories (where things go wrong)
{FRICTION}

## Features to Try
{FEATURES}

## Usage Patterns to Adopt
{PATTERNS}

## On the Horizon (ambitious workflows for better models)
{HORIZON}"#;

/// Generate the report's narrative sections in report order.
///
/// `call` is one model request: prompt in, reply text out. Legacy issues the
/// seven parallel sections together and `at_a_glance` after them
/// (`insights.ts:1667-1795`); this port fires the seven through
/// [`super::parallel_map`], then serializes `at_a_glance` because its prompt
/// quotes their replies, and moves it to the front of the result. A section
/// whose reply is `Err` or blank is skipped — legacy logs and returns `null`
/// for that section and keeps going (`:1606-1609`), and an empty result simply
/// leaves the section unrendered. Every kept reply is flattened by
/// [`readable_text`].
pub fn generate_narratives(
    call: super::ModelCall<'_>,
    aggregate: &AggregatedData,
    facets: Option<&[SessionFacet]>,
) -> Vec<NarrativeSection> {
    let mut context = data_context(aggregate);
    context.push_str("\n\nSESSION SUMMARIES:\n");
    context.push_str(&session_summaries(aggregate, facets));
    context.push_str("\n\nFRICTION DETAILS:\n");
    context.push_str(&friction_details(facets));
    context.push_str("\n\nUSER INSTRUCTIONS TO CLAUDE:\n");
    context.push_str(&user_instructions(facets));

    // Legacy fires all seven section calls before awaiting any of them
    // (`insights.ts:1668-1672`), so they run together here; the input order of
    // `PARALLEL_SECTIONS` is the order the calls were dispatched in and the
    // order the report renders them.
    let sections = super::parallel_map(PARALLEL_SECTIONS, PARALLEL_SECTIONS.len(), |spec| {
        ask(call, spec.prompt, &context).map(|content| {
            let (content, fields) = parse_reply(spec.name, &content);
            NarrativeSection {
                name: spec.name,
                title: spec.title,
                content,
                fields,
            }
        })
    });
    let mut sections = sections.into_iter().flatten().collect::<Vec<_>>();

    // Legacy hands `at_a_glance` an empty `dataContext` because its prompt
    // already embeds the session data (`insights.ts:1787`).
    let glance_prompt = at_a_glance_prompt(&context, &sections);
    if let Some(content) = ask(call, &glance_prompt, "") {
        let (content, fields) = parse_reply(AT_A_GLANCE.name, &content);
        sections.insert(
            0,
            NarrativeSection {
                name: AT_A_GLANCE.name,
                title: AT_A_GLANCE.title,
                content,
                fields,
            },
        );
    }

    sections
}

/// Legacy appends the shared context to every section prompt
/// (`insights.ts:1579`); `at_a_glance` passes `""` instead.
fn ask(call: super::ModelCall<'_>, prompt: &str, context: &str) -> Option<String> {
    let request = if context.is_empty() {
        prompt.to_string()
    } else {
        format!("{prompt}\n\nDATA:\n{context}")
    };
    match call(&request) {
        Ok(text) if !text.trim().is_empty() => Some(text),
        _ => None,
    }
}

/// Flatten one section reply into the markdown-ish body the HTML renderer
/// consumes: blank-line paragraphs, `**bold**`, `- ` bullets.
///
/// Legacy parses the reply and renders the parsed fields into cards
/// (`insights.ts:1596-1605`, `:1947-2269`). This port keeps the same fields
/// ([`fields_text`], typed at `:1497-1570`) and emits them as text, so a
/// renderer that has no card for the section still shows its content; the
/// structured copy of the same reply is [`parse_reply`]'s second half. A reply
/// that is not a JSON object — prose, `{}`, broken JSON — is returned
/// unchanged, which is what keeps a section the model answered in plain text
/// from disappearing.
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
fn readable_text(name: &str, reply: &str) -> String {
    parse_reply(name, reply).0
}

/// [`readable_text`] plus the section's structured fields.
///
/// Both come from the same parsed object: `content` is the fallback a renderer
/// uses when `fields` is `None` or carries a shape it does not render, and
/// `fields` is what lets the renderer emit legacy's card instead of the
/// flattened text.
fn parse_reply(name: &str, reply: &str) -> (String, Option<SectionFields>) {
    let Some(root) = reply_object(reply) else {
        return (reply.to_string(), None);
    };
    let text = fields_text(name, &root);
    let content = if text.trim().is_empty() {
        reply.to_string()
    } else {
        text
    };
    (content, section_fields(name, &root))
}

/// The structured half of [`parse_reply`] (`insights.ts:1966-2059`), `None`
/// when the section has no structured card or the reply carried none of its
/// fields.
fn section_fields(name: &str, root: &Map<String, Value>) -> Option<SectionFields> {
    match name {
        "at_a_glance" => {
            let glance = AtAGlance {
                whats_working: field(root, "whats_working").map(str::to_owned),
                whats_hindering: field(root, "whats_hindering").map(str::to_owned),
                quick_wins: field(root, "quick_wins").map(str::to_owned),
                ambitious_workflows: field(root, "ambitious_workflows").map(str::to_owned),
            };
            (!glance.is_empty()).then_some(SectionFields::AtAGlance(glance))
        }
        "project_areas" => {
            let areas = objects(root, "areas")
                .iter()
                .map(|area| ProjectArea {
                    name: field(area, "name").unwrap_or("").to_string(),
                    session_count: integer(area, "session_count"),
                    description: field(area, "description").unwrap_or("").to_string(),
                })
                .collect::<Vec<_>>();
            (!areas.is_empty()).then_some(SectionFields::ProjectAreas(areas))
        }
        "interaction_style" => {
            let narrative = field(root, "narrative")?;
            Some(SectionFields::InteractionStyle(InteractionStyle {
                narrative: narrative.to_string(),
                key_pattern: field(root, "key_pattern").map(str::to_owned),
            }))
        }
        "what_works" => {
            let workflows = objects(root, "impressive_workflows")
                .iter()
                .map(|workflow| BigWin {
                    title: field(workflow, "title").unwrap_or("").to_string(),
                    description: field(workflow, "description").unwrap_or("").to_string(),
                })
                .collect::<Vec<_>>();
            (!workflows.is_empty()).then_some(SectionFields::BigWins(BigWins {
                intro: field(root, "intro").map(str::to_owned),
                workflows,
            }))
        }
        "friction_analysis" => {
            let categories = objects(root, "categories")
                .iter()
                .map(|category| FrictionCategory {
                    category: field(category, "category").unwrap_or("").to_string(),
                    description: field(category, "description").unwrap_or("").to_string(),
                    examples: strings(category, "examples")
                        .iter()
                        .map(|example| (*example).to_string())
                        .collect(),
                })
                .collect::<Vec<_>>();
            (!categories.is_empty()).then_some(SectionFields::Friction(FrictionCategories {
                intro: field(root, "intro").map(str::to_owned),
                categories,
            }))
        }
        "suggestions" => {
            let suggestions = Suggestions {
                claude_md_additions: objects(root, "claude_md_additions")
                    .iter()
                    .map(|addition| ClaudeMdAddition {
                        addition: field(addition, "addition").unwrap_or("").to_string(),
                        why: field(addition, "why").unwrap_or("").to_string(),
                        prompt_scaffold: field(addition, "prompt_scaffold")
                            .or_else(|| field(addition, "where"))
                            .map(str::to_owned),
                    })
                    .collect(),
                features_to_try: objects(root, "features_to_try")
                    .iter()
                    .map(|feature| FeatureToTry {
                        feature: field(feature, "feature").unwrap_or("").to_string(),
                        one_liner: field(feature, "one_liner").unwrap_or("").to_string(),
                        why_for_you: field(feature, "why_for_you").unwrap_or("").to_string(),
                        example_code: field(feature, "example_code").map(str::to_owned),
                    })
                    .collect(),
                usage_patterns: objects(root, "usage_patterns")
                    .iter()
                    .map(|pattern| UsagePattern {
                        title: field(pattern, "title").unwrap_or("").to_string(),
                        suggestion: field(pattern, "suggestion").unwrap_or("").to_string(),
                        detail: field(pattern, "detail").map(str::to_owned),
                        copyable_prompt: field(pattern, "copyable_prompt").map(str::to_owned),
                    })
                    .collect(),
            };
            (!suggestions.is_empty()).then_some(SectionFields::Suggestions(suggestions))
        }
        "on_the_horizon" => {
            let opportunities = objects(root, "opportunities")
                .iter()
                .map(|opportunity| Opportunity {
                    title: field(opportunity, "title").unwrap_or("").to_string(),
                    whats_possible: field(opportunity, "whats_possible")
                        .unwrap_or("")
                        .to_string(),
                    how_to_try: field(opportunity, "how_to_try").map(str::to_owned),
                    copyable_prompt: field(opportunity, "copyable_prompt").map(str::to_owned),
                })
                .collect::<Vec<_>>();
            (!opportunities.is_empty()).then_some(SectionFields::Horizon(Horizon {
                intro: field(root, "intro").map(str::to_owned),
                opportunities,
            }))
        }
        "fun_ending" => {
            let headline = field(root, "headline")?;
            Some(SectionFields::FunEnding(FunEnding {
                headline: headline.to_string(),
                detail: field(root, "detail").map(str::to_owned),
            }))
        }
        _ => None,
    }
}

/// The outermost JSON object in a reply, matching legacy's `/\{[\s\S]*\}/`
/// (`insights.ts:1596-1600`): a reply that wraps the object in prose or a code
/// fence still parses. Empty objects and arrays are rejected so the caller
/// falls back to the reply instead of rendering nothing.
fn reply_object(reply: &str) -> Option<Map<String, Value>> {
    let start = reply.find('{')?;
    let end = reply.rfind('}')?;
    let candidates = [reply[start..=end].trim(), reply.trim()];
    candidates
        .iter()
        .find_map(|candidate| match serde_json::from_str::<Value>(candidate) {
            Ok(Value::Object(map)) if !map.is_empty() => Some(map),
            _ => None,
        })
}

/// Legacy's `InsightResults` fields per section (`insights.ts:1497-1570`),
/// in the order the report renders them (`:1966-2269`). An empty result means
/// the section's reply carried none of its fields.
fn fields_text(name: &str, root: &Map<String, Value>) -> String {
    let blocks = match name {
        "project_areas" => project_area_blocks(root),
        "interaction_style" => interaction_style_blocks(root),
        "what_works" => what_works_blocks(root),
        "friction_analysis" => friction_analysis_blocks(root),
        "suggestions" => suggestion_blocks(root),
        "on_the_horizon" => horizon_blocks(root),
        "fun_ending" => fun_ending_blocks(root),
        "at_a_glance" => at_a_glance_blocks(root),
        _ => Vec::new(),
    };
    blocks.join("\n\n")
}

/// `project_areas.areas[]`: `name` and `description` as one bullet each
/// (`insights.ts:1983-2003`). Legacy also prints the area's session count in
/// the card header; it adds nothing readable to the body.
fn project_area_blocks(root: &Map<String, Value>) -> Vec<String> {
    list_block(
        objects(root, "areas")
            .iter()
            .filter_map(|area| item(field(area, "name"), field(area, "description"), &[]))
            .collect(),
    )
}

/// `interaction_style.narrative` plus its one-sentence `key_pattern`
/// (`insights.ts:2007-2013`).
fn interaction_style_blocks(root: &Map<String, Value>) -> Vec<String> {
    let mut blocks = Vec::new();
    if let Some(narrative) = field(root, "narrative") {
        blocks.push(narrative.to_string());
    }
    if let Some(pattern) = field(root, "key_pattern") {
        blocks.push(format!("**Key pattern:** {pattern}"));
    }
    blocks
}

/// `what_works.intro` and `impressive_workflows[]` (`insights.ts:2020-2034`).
fn what_works_blocks(root: &Map<String, Value>) -> Vec<String> {
    let mut blocks = intro_block(root);
    blocks.extend(list_block(
        objects(root, "impressive_workflows")
            .iter()
            .filter_map(|workflow| {
                item(
                    field(workflow, "title"),
                    field(workflow, "description"),
                    &[],
                )
            })
            .collect(),
    ));
    blocks
}

/// `friction_analysis.intro` and `categories[]` with their `examples[]`
/// (`insights.ts:2041-2059`).
fn friction_analysis_blocks(root: &Map<String, Value>) -> Vec<String> {
    let mut blocks = intro_block(root);
    blocks.extend(list_block(
        objects(root, "categories")
            .iter()
            .filter_map(|category| {
                let mut text = item(
                    field(category, "category"),
                    field(category, "description"),
                    &[],
                )?;
                let examples = strings(category, "examples");
                if !examples.is_empty() {
                    text.push('\n');
                    text.push_str("Examples: ");
                    text.push_str(&examples.join("; "));
                }
                Some(text)
            })
            .collect(),
    ));
    blocks
}

/// `suggestions`' three lists (`insights.ts:2062-2164`). Legacy labels them
/// "Suggested CLAUDE.md Additions", "Existing CC Features to Try" and "New
/// Ways to Use Claude Code"; only fields that are present are rendered.
fn suggestion_blocks(root: &Map<String, Value>) -> Vec<String> {
    let mut blocks = Vec::new();

    let additions = objects(root, "claude_md_additions")
        .iter()
        .filter_map(|addition| {
            item(
                field(addition, "addition"),
                field(addition, "why"),
                &[(
                    "Where: ",
                    field(addition, "prompt_scaffold").or_else(|| field(addition, "where")),
                )],
            )
        })
        .collect::<Vec<_>>();
    if !additions.is_empty() {
        blocks.push("**Suggested CLAUDE.md Additions**".to_string());
        blocks.push(additions.join("\n"));
    }

    let features = objects(root, "features_to_try")
        .iter()
        .filter_map(|feature| {
            item(
                field(feature, "feature"),
                field(feature, "one_liner"),
                &[
                    ("Why for you: ", field(feature, "why_for_you")),
                    ("Example: ", field(feature, "example_code")),
                ],
            )
        })
        .collect::<Vec<_>>();
    if !features.is_empty() {
        blocks.push("**Features to Try**".to_string());
        blocks.push(features.join("\n"));
    }

    let patterns = objects(root, "usage_patterns")
        .iter()
        .filter_map(|pattern| {
            item(
                field(pattern, "title"),
                field(pattern, "suggestion"),
                &[
                    ("", field(pattern, "detail")),
                    (
                        "Paste into Claude Code: ",
                        field(pattern, "copyable_prompt"),
                    ),
                ],
            )
        })
        .collect::<Vec<_>>();
    if !patterns.is_empty() {
        blocks.push("**New Ways to Use Claude Code**".to_string());
        blocks.push(patterns.join("\n"));
    }

    blocks
}

/// `on_the_horizon.intro` and `opportunities[]` (`insights.ts:2167-2188`).
fn horizon_blocks(root: &Map<String, Value>) -> Vec<String> {
    let mut blocks = intro_block(root);
    blocks.extend(list_block(
        objects(root, "opportunities")
            .iter()
            .filter_map(|opportunity| {
                item(
                    field(opportunity, "title"),
                    field(opportunity, "whats_possible"),
                    &[
                        ("Getting started: ", field(opportunity, "how_to_try")),
                        (
                            "Paste into Claude Code: ",
                            field(opportunity, "copyable_prompt"),
                        ),
                    ],
                )
            })
            .collect(),
    ));
    blocks
}

/// `fun_ending.headline` and `detail` (`insights.ts:2262-2269`).
fn fun_ending_blocks(root: &Map<String, Value>) -> Vec<String> {
    let mut blocks = Vec::new();
    if let Some(headline) = field(root, "headline") {
        blocks.push(format!("**{headline}**"));
    }
    if let Some(detail) = field(root, "detail") {
        blocks.push(detail.to_string());
    }
    blocks
}

/// `at_a_glance`'s four coaching paragraphs, each under legacy's bold label
/// (`insights.ts:1972-1975`).
fn at_a_glance_blocks(root: &Map<String, Value>) -> Vec<String> {
    [
        ("whats_working", "What's working"),
        ("whats_hindering", "What's hindering you"),
        ("quick_wins", "Quick wins to try"),
        ("ambitious_workflows", "Ambitious workflows"),
    ]
    .iter()
    .filter_map(|(key, label)| field(root, key).map(|text| format!("**{label}:** {text}")))
    .collect()
}

fn intro_block(root: &Map<String, Value>) -> Vec<String> {
    field(root, "intro")
        .map(|intro| vec![intro.to_string()])
        .unwrap_or_default()
}

/// One bullet: `- **title**: body`, with each labelled extra on its own line.
/// The renderer turns the lines of one paragraph into `<br>`-separated text, so
/// an item's parts stay together.
fn item(
    title: Option<&str>,
    body: Option<&str>,
    extras: &[(&str, Option<&str>)],
) -> Option<String> {
    let mut text = match (title, body) {
        (Some(title), Some(body)) => format!("- **{title}**: {body}"),
        (Some(title), None) => format!("- **{title}**"),
        (None, Some(body)) => format!("- {body}"),
        (None, None) => return None,
    };
    for (label, value) in extras {
        let Some(value) = value else {
            continue;
        };
        text.push('\n');
        text.push_str(label);
        text.push_str(value);
    }
    Some(text)
}

fn list_block(items: Vec<String>) -> Vec<String> {
    if items.is_empty() {
        Vec::new()
    } else {
        vec![items.join("\n")]
    }
}

fn field<'a>(object: &'a Map<String, Value>, key: &str) -> Option<&'a str> {
    object
        .get(key)
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|text| !text.is_empty())
}

/// A count field as an integer. Legacy interpolates the raw JSON value
/// (`insights.ts:1996`); a float or a string therefore stays out of the header
/// rather than being rounded into a number the model never wrote.
fn integer(object: &Map<String, Value>, key: &str) -> Option<u64> {
    object.get(key).and_then(Value::as_u64)
}

fn objects<'a>(object: &'a Map<String, Value>, key: &str) -> Vec<&'a Map<String, Value>> {
    object
        .get(key)
        .and_then(Value::as_array)
        .map(|items| items.iter().filter_map(Value::as_object).collect())
        .unwrap_or_default()
}

fn strings<'a>(object: &'a Map<String, Value>, key: &str) -> Vec<&'a str> {
    object
        .get(key)
        .and_then(Value::as_array)
        .map(|items| {
            items
                .iter()
                .filter_map(Value::as_str)
                .map(str::trim)
                .filter(|text| !text.is_empty())
                .collect()
        })
        .unwrap_or_default()
}

/// Legacy `generateParallelInsights`'s `dataContext` (`insights.ts:1634-1656`).
fn data_context(data: &AggregatedData) -> String {
    format!(
        "{{\n  \"sessions\": {},\n  \"analyzed\": {},\n  \"date_range\": {{\"start\": \"{}\", \"end\": \"{}\"}},\n  \"messages\": {},\n  \"hours\": {},\n  \"commits\": {},\n  \"top_tools\": {},\n  \"top_goals\": {},\n  \"outcomes\": {},\n  \"satisfaction\": {},\n  \"friction\": {},\n  \"success\": {},\n  \"languages\": {}\n}}",
        data.total_sessions,
        data.facets.sessions_with_facets,
        escape_json(&data.date_start),
        escape_json(&data.date_end),
        data.total_messages,
        data.total_duration_hours.round() as i64,
        data.git_commits,
        count_pairs(&data.tool_counts, MAX_CONTEXT_COUNTS),
        count_pairs(&data.facets.goal_categories, MAX_CONTEXT_COUNTS),
        count_pairs(&data.facets.outcomes, MAX_CONTEXT_COUNTS),
        count_pairs(&data.facets.satisfaction, MAX_CONTEXT_COUNTS),
        count_pairs(&data.facets.friction, MAX_CONTEXT_COUNTS),
        count_pairs(&data.facets.success, MAX_CONTEXT_COUNTS),
        count_pairs_ordered(&crate::slash::insights::ordered_top_languages(
            data,
            MAX_CONTEXT_COUNTS,
        )),
    )
}

/// Facet summaries when the caller has them (`insights.ts:1617-1620`), else
/// the aggregate's own session summaries (`super::SessionSummary`), which are
/// all this port can produce without a facet cache.
fn session_summaries(data: &AggregatedData, facets: Option<&[SessionFacet]>) -> String {
    match facets {
        Some(facets) => facets
            .iter()
            .take(MAX_FACET_SUMMARIES)
            .map(|facet| {
                format!(
                    "- {} ({}, {})",
                    facet.brief_summary, facet.outcome, facet.helpfulness
                )
            })
            .collect::<Vec<_>>()
            .join("\n"),
        None => data
            .session_summaries
            .iter()
            .take(MAX_FACET_SUMMARIES)
            .map(summary_line)
            .collect::<Vec<_>>()
            .join("\n"),
    }
}

fn summary_line(summary: &SessionSummary) -> String {
    if summary.date.is_empty() {
        format!("- {}", summary.summary)
    } else {
        format!("- {} ({})", summary.summary, summary.date)
    }
}

fn friction_details(facets: Option<&[SessionFacet]>) -> String {
    facets
        .unwrap_or_default()
        .iter()
        .filter_map(|facet| facet.friction_detail.as_deref())
        .take(MAX_FRICTION_DETAILS)
        .map(|detail| format!("- {detail}"))
        .collect::<Vec<_>>()
        .join("\n")
}

fn user_instructions(facets: Option<&[SessionFacet]>) -> String {
    let lines = facets
        .unwrap_or_default()
        .iter()
        .flat_map(|facet| facet.user_instructions.iter())
        .take(MAX_USER_INSTRUCTIONS)
        .map(|instruction| format!("- {instruction}"))
        .collect::<Vec<_>>()
        .join("\n");
    if lines.is_empty() {
        // Legacy's `userInstructions || 'None captured'` (`insights.ts:1665`).
        "None captured".to_string()
    } else {
        lines
    }
}

/// Fill [`AT_A_GLANCE_TEMPLATE`] with the shared context and the sections
/// generated so far. Legacy rebuilds normalized lists from each section's JSON
/// (`insights.ts:1683-1735`); this port quotes the sections verbatim instead.
fn at_a_glance_prompt(context: &str, sections: &[NarrativeSection]) -> String {
    let text = |name: &str| {
        sections
            .iter()
            .find(|section| section.name == name)
            .map(|section| section.content.as_str())
            .unwrap_or("")
            .to_string()
    };
    AT_A_GLANCE_TEMPLATE
        .replace("{PROJECT_AREAS}", &text("project_areas"))
        .replace("{BIG_WINS}", &text("what_works"))
        .replace("{FRICTION}", &text("friction_analysis"))
        .replace("{FEATURES}", &text("suggestions"))
        // Legacy splits this one reply into `features_to_try` and
        // `usage_patterns` (`insights.ts:1710-1727`); without parsing the
        // reply the heading stays empty rather than quoting it twice.
        .replace("{PATTERNS}", "")
        .replace("{HORIZON}", &text("on_the_horizon"))
        // Last, so model text quoted above is never rescanned for tokens.
        .replace("{SESSION_DATA}", context)
}

/// Legacy sorts each table by count and keeps the top entries
/// (`insights.ts:1642-1647`), printing them as `[name, count]` pairs.
fn count_pairs_ordered(pairs: &[(String, u64)]) -> String {
    pairs
        .iter()
        .map(|(name, count)| format!("[\"{}\", {}]", escape_json(name), count))
        .collect::<Vec<_>>()
        .join(", ")
}

fn count_pairs(counts: &BTreeMap<String, u64>, limit: usize) -> String {
    let mut entries: Vec<(&String, &u64)> = counts.iter().collect();
    entries.sort_by(|a, b| b.1.cmp(a.1).then_with(|| a.0.cmp(b.0)));
    let body = entries
        .iter()
        .take(limit)
        .map(|(name, count)| format!("[\"{}\", {}]", escape_json(name), count))
        .collect::<Vec<_>>()
        .join(", ");
    format!("[{body}]")
}

fn escape_json(text: &str) -> String {
    text.replace('\\', "\\\\").replace('"', "\\\"")
}






































































































































































































































































































































































































































































































































































































 
