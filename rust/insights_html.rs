//! The provider-free HTML half of `/insights`.
//!
//! Legacy's `generateHtmlReport` (`src/commands/insights.ts:1947-2646`) renders
//! the shareable page from `AggregatedData` plus the eight model-written
//! narrative sections, then `generateUsageReport` writes it to
//! `<usage-data>/report.html` (`:3004-3014`). This module is the renderer only:
//! [`render_html`] draws the aggregate half and [`render_html_with_insights`]
//! adds the facet charts and the sections whose replies parsed into
//! [`super::insights_narrative::SectionFields`], using legacy's own card
//! classes for At a Glance, Project Areas, Interaction Style, Impressive Things
//! You Did, Where Things Go Wrong, the three `suggestions` cards, On the
//! Horizon and the closing Fun Ending. Every section the caller did not produce
//! is named instead of leaving a silent hole.
//!
//! [`render_html_with_insights`] is the same page plus the table of contents
//! (`:2499-2507`), legacy's chart grid and the model-written narrative
//! sections (`:1966-2269`) when a caller has them. The aggregate charts are
//! legacy's own: the goal/session-type/success/outcome/friction/satisfaction
//! facet bars (`:2519-2545`, `:2610-2642`), the seven-bucket response-time
//! histogram (`:2553-2560`), the 24-hour message histogram with its timezone
//! selector (`:2587-2601`), the tool-error bars (`:2602-2606`) and the
//! multi-clauding card (`:2562-2584`). The six facet charts pair up in
//! `.charts-row` two-column rows and sit between the narrative sections in
//! legacy's page order, so the facets and the model's prose stay interleaved
//! rather than collected into two blocks.
//! Both arguments are pure data: the facet rollup is [`super::FacetCounts`] and
//! each narrative is a [`NarrativeSection`] — a section name, a markdown-ish
//! body, and optionally the parsed fields of
//! [`super::insights_narrative::SectionFields`]. The name may be legacy's
//! report title (`"At a Glance"`) or the generation pipeline's wire key
//! (`"at_a_glance"`, `"what_works"`); [`section_matches`] resolves both to the
//! same card. A narrative with fields
//! renders legacy's card for that section (glance rows, project areas, key
//! insight, big wins, friction categories, CLAUDE.md additions, feature and
//! usage-pattern cards, horizon cards, fun-ending banner); without them the
//! body renders through the generic `.narrative` card, which is what keeps a
//! prose reply visible. Nothing is re-read from disk, so the functions stay
//! pure and testable. [`render_html`] is the no-extras shorthand the
//! provider-free report still uses.
//!
//! The write itself (`super::write_report_html`) never overwrites an existing
//! report and never fails the command, matching the degrade-don't-throw stance
//! of legacy's surrounding `try`/`catch` (`insights.ts:3004-3008`).

use std::collections::BTreeMap;

use super::insights_narrative::{
    AtAGlance, BigWins, FrictionCategories, FunEnding, Horizon, InteractionStyle, ProjectArea,
    SectionFields, Suggestions,
};
use super::{
    AggregatedData, FacetCounts, NARRATIVE_SECTIONS, date_range, group_thousands, peak_hour,
    top_counts,
};

/// Legacy's `generateBarChart(..., maxItems = 6)` (`insights.ts:1824-1861`)
/// caps every bar chart on the page, and the project rollup — a card this port
/// adds, since legacy charts no project counts — follows it too: 6 is the only
/// cap legacy's HTML applies to a bar list (the text report's 15-row project
/// list is a different view).
const MAX_FACET_BARS: usize = 6;

/// Legacy's response-time buckets and their boundaries
/// (`generateResponseTimeHistogram`, `insights.ts:1863-1900`). The first label
/// reads `2-10s` although every value under ten seconds lands there, which is
/// legacy's own wording.
const RESPONSE_TIME_BUCKETS: [(&str, f64); 7] = [
    ("2-10s", 10.0),
    ("10-30s", 30.0),
    ("30s-1m", 60.0),
    ("1-2m", 120.0),
    ("2-5m", 300.0),
    ("5-15m", 900.0),
    (">15m", f64::INFINITY),
];

/// The bar colour legacy gives each chart (`insights.ts:2520-2642`).
const RESPONSE_TIME_COLOR: &str = "#6366f1";
const TIME_OF_DAY_COLOR: &str = "#8b5cf6";
const TOOL_ERROR_COLOR: &str = "#dc2626";

/// The section name legacy puts above every other card (`insights.ts:2497`)
/// and renders as its own highlighted box (`:1968-1980`).
const AT_A_GLANCE: &str = "At a Glance";

/// Legacy's fixed chart orders (`insights.ts:1807-1823`): outcomes ascend from
/// `not_achieved` and satisfaction from `frustrated`, instead of ranking by
/// count.
const OUTCOME_ORDER: &[&str] = &[
    "not_achieved",
    "partially_achieved",
    "mostly_achieved",
    "fully_achieved",
    "unclear_from_transcript",
];

const SATISFACTION_ORDER: &[&str] = &[
    "frustrated",
    "dissatisfied",
    "likely_satisfied",
    "satisfied",
    "happy",
    "unsure",
];

/// Legacy's `LABEL_MAP` (`insights.ts:352-418`) for the facet category keys.
/// Keys outside the map fall back to `generateBarChart`'s cleanup: underscores
/// become spaces and every word is title-cased.
const LABEL_MAP: &[(&str, &str)] = &[
    // Goal categories
    ("debug_investigate", "Debug/Investigate"),
    ("implement_feature", "Implement Feature"),
    ("fix_bug", "Fix Bug"),
    ("write_script_tool", "Write Script/Tool"),
    ("refactor_code", "Refactor Code"),
    ("configure_system", "Configure System"),
    ("create_pr_commit", "Create PR/Commit"),
    ("analyze_data", "Analyze Data"),
    ("understand_codebase", "Understand Codebase"),
    ("write_tests", "Write Tests"),
    ("write_docs", "Write Docs"),
    ("deploy_infra", "Deploy/Infra"),
    ("warmup_minimal", "Cache Warmup"),
    // Success factors
    ("fast_accurate_search", "Fast/Accurate Search"),
    ("correct_code_edits", "Correct Code Edits"),
    ("good_explanations", "Good Explanations"),
    ("proactive_help", "Proactive Help"),
    ("multi_file_changes", "Multi-file Changes"),
    ("handled_complexity", "Multi-file Changes"),
    ("good_debugging", "Good Debugging"),
    // Friction types
    ("misunderstood_request", "Misunderstood Request"),
    ("wrong_approach", "Wrong Approach"),
    ("buggy_code", "Buggy Code"),
    ("user_rejected_action", "User Rejected Action"),
    ("claude_got_blocked", "Claude Got Blocked"),
    ("user_stopped_early", "User Stopped Early"),
    ("wrong_file_or_location", "Wrong File/Location"),
    ("excessive_changes", "Excessive Changes"),
    ("slow_or_verbose", "Slow/Verbose"),
    ("tool_failed", "Tool Failed"),
    ("user_unclear", "User Unclear"),
    ("external_issue", "External Issue"),
    // Satisfaction labels
    ("frustrated", "Frustrated"),
    ("dissatisfied", "Dissatisfied"),
    ("likely_satisfied", "Likely Satisfied"),
    ("satisfied", "Satisfied"),
    ("happy", "Happy"),
    ("unsure", "Unsure"),
    ("neutral", "Neutral"),
    ("delighted", "Delighted"),
    // Session types
    ("single_task", "Single Task"),
    ("multi_task", "Multi Task"),
    ("iterative_refinement", "Iterative Refinement"),
    ("exploration", "Exploration"),
    ("quick_question", "Quick Question"),
    // Outcomes
    ("fully_achieved", "Fully Achieved"),
    ("mostly_achieved", "Mostly Achieved"),
    ("partially_achieved", "Partially Achieved"),
    ("not_achieved", "Not Achieved"),
    ("unclear_from_transcript", "Unclear"),
    // Helpfulness
    ("unhelpful", "Unhelpful"),
    ("slightly_helpful", "Slightly Helpful"),
    ("moderately_helpful", "Moderately Helpful"),
    ("very_helpful", "Very Helpful"),
    ("essential", "Essential"),
];

/// Legacy's heading and anchor for each [`NARRATIVE_SECTIONS`] entry
/// (`insights.ts:1966-2269`). The section names drive report order; the ids
/// are the ones legacy's table of contents links to (`:2499-2507`).
const NARRATIVE_HEADINGS: &[(&str, &str, &str)] = &[
    ("At a Glance", "section-at-a-glance", "At a Glance"),
    ("Project Areas", "section-work", "What You Work On"),
    (
        "Interaction Style",
        "section-usage",
        "How You Use Claude Code",
    ),
    (
        "Impressive Things You Did",
        "section-wins",
        "Impressive Things You Did",
    ),
    (
        "Where Things Go Wrong",
        "section-friction",
        "Where Things Go Wrong",
    ),
    (
        "Features to Try",
        "section-features",
        "Existing CC Features to Try",
    ),
    ("On the Horizon", "section-horizon", "On the Horizon"),
    ("Fun Ending", "section-fun-ending", "Fun Ending"),
];

/// Legacy's table of contents (`insights.ts:2499-2507`) in link order. The
/// anchors are the ids [`NARRATIVE_HEADINGS`] emits, except `section-patterns`,
/// which is the second heading of the "Features to Try" narrative
/// (`insights.ts:2137`). `section-feedback` is omitted: legacy renders that
/// section only for `ant` builds (`:2191-2198`), and this port never renders
/// it, so the link would always be dead.
const NAV_LINKS: &[(&str, &str)] = &[
    ("section-work", "What You Work On"),
    ("section-usage", "How You Use CC"),
    ("section-wins", "Impressive Things"),
    ("section-friction", "Where Things Go Wrong"),
    ("section-features", "Features to Try"),
    ("section-patterns", "New Usage Patterns"),
    ("section-horizon", "On the Horizon"),
];

/// One model-written narrative section (`insights.ts:1336-1476`) as a caller
/// collects it. `section` is one of [`NARRATIVE_SECTIONS`] (or a custom name,
/// which gets a slugged anchor); `body` is the legacy markdown-ish text —
/// blank-line paragraphs, `**bold**`, `- ` bullets — not HTML. `fields` is the
/// same reply parsed into legacy's card shape; when it is present and matches
/// the section, the renderer emits that card instead of the body, and the body
/// stays the fallback for every other case (no JSON, a reply without the
/// section's fields, or a section whose legacy card is plain prose).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct NarrativeSection<'a> {
    pub section: &'a str,
    pub body: &'a str,
    pub fields: Option<&'a SectionFields>,
}

/// Legacy's page shell (`insights.ts:2484-2646`) condensed to the cards this
/// report actually fills. Class names match legacy's stylesheet (`:2272-2382`)
/// so the two reports read the same.
const CSS: &str = "\
    * { box-sizing: border-box; margin: 0; padding: 0; }\n\
    body { font-family: 'Inter', -apple-system, BlinkMacSystemFont, sans-serif; background: #f8fafc; color: #334155; line-height: 1.65; padding: 48px 24px; }\n\
    .container { max-width: 800px; margin: 0 auto; }\n\
    h1 { font-size: 32px; font-weight: 700; color: #0f172a; margin-bottom: 8px; }\n\
    h2 { font-size: 20px; font-weight: 600; color: #0f172a; margin-top: 48px; margin-bottom: 16px; }\n\
    .subtitle { color: #64748b; font-size: 15px; margin-bottom: 32px; }\n\
    .nav-toc { display: flex; flex-wrap: wrap; gap: 8px; margin: 24px 0 32px 0; padding: 16px; background: white; border-radius: 8px; border: 1px solid #e2e8f0; }\n\
    .nav-toc a { font-size: 12px; color: #64748b; text-decoration: none; padding: 6px 12px; border-radius: 6px; background: #f1f5f9; transition: all 0.15s; }\n\
    .nav-toc a:hover { background: #e2e8f0; color: #334155; }\n\
    .stats-row { display: flex; gap: 24px; margin-bottom: 24px; padding: 20px 0; border-top: 1px solid #e2e8f0; border-bottom: 1px solid #e2e8f0; flex-wrap: wrap; }\n\
    .stat { text-align: center; }\n\
    .stat-value { font-size: 24px; font-weight: 700; color: #0f172a; }\n\
    .stat-label { font-size: 11px; color: #64748b; text-transform: uppercase; }\n\
    .chart-card { background: white; border: 1px solid #e2e8f0; border-radius: 8px; padding: 16px; }\n\
    .chart-title { font-size: 12px; font-weight: 600; color: #64748b; text-transform: uppercase; margin-bottom: 12px; }\n\
    table.counts { width: 100%; border-collapse: collapse; font-size: 13px; }\n\
    table.counts th { text-align: left; font-size: 11px; text-transform: uppercase; color: #64748b; padding: 0 8px 8px 0; }\n\
    table.counts td { padding: 6px 8px 6px 0; border-top: 1px solid #f1f5f9; vertical-align: middle; }\n\
    table.counts td.num { text-align: right; font-weight: 500; color: #475569; white-space: nowrap; }\n\
    code { font-family: monospace; font-size: 12px; color: #1e40af; }\n\
    .charts-row { display: grid; grid-template-columns: 1fr 1fr; gap: 24px; margin: 24px 0; }\n\
    .bar-row { display: flex; align-items: center; margin-bottom: 6px; }\n\
    .bar-label { width: 100px; font-size: 11px; color: #475569; flex-shrink: 0; overflow: hidden; text-overflow: ellipsis; white-space: nowrap; }\n\
    .bar-track { flex: 1; height: 6px; background: #f1f5f9; border-radius: 3px; margin: 0 8px; }\n\
    .bar-fill { height: 100%; border-radius: 3px; }\n\
    .bar-value { width: 28px; font-size: 11px; font-weight: 500; color: #64748b; text-align: right; }\n\
    .empty { color: #94a3b8; font-size: 13px; }\n\
    .note { font-size: 13px; color: #64748b; }\n\
    .mc-row { display: flex; gap: 24px; margin: 12px 0; }\n\
    .mc-stat { text-align: center; }\n\
    .mc-value { font-size: 24px; font-weight: 700; color: #7c3aed; }\n\
    .mc-label { font-size: 11px; color: #64748b; text-transform: uppercase; }\n\
    .at-a-glance { background: linear-gradient(135deg, #fef3c7 0%, #fde68a 100%); border: 1px solid #f59e0b; border-radius: 12px; padding: 20px 24px; margin-bottom: 32px; }\n\
    .glance-title { font-size: 16px; font-weight: 700; color: #92400e; margin-bottom: 16px; }\n\
    .glance-sections { display: flex; flex-direction: column; gap: 12px; }\n\
    .glance-section { font-size: 14px; color: #78350f; line-height: 1.6; }\n\
    .glance-section strong { color: #92400e; }\n\
    .see-more { color: #b45309; text-decoration: none; font-size: 13px; white-space: nowrap; }\n\
    .see-more:hover { text-decoration: underline; }\n\
    .project-areas { display: flex; flex-direction: column; gap: 12px; margin-bottom: 32px; }\n\
    .project-area { background: white; border: 1px solid #e2e8f0; border-radius: 8px; padding: 16px; }\n\
    .area-header { display: flex; justify-content: space-between; align-items: center; margin-bottom: 8px; }\n\
    .area-name { font-weight: 600; font-size: 15px; color: #0f172a; }\n\
    .area-count { font-size: 12px; color: #64748b; background: #f1f5f9; padding: 2px 8px; border-radius: 4px; }\n\
    .area-desc { font-size: 14px; color: #475569; line-height: 1.5; }\n\
    .narrative { background: white; border: 1px solid #e2e8f0; border-radius: 8px; padding: 20px; margin-bottom: 24px; }\n\
    .narrative p { margin-bottom: 12px; font-size: 14px; color: #475569; line-height: 1.7; }\n\
    .key-insight { background: #f0fdf4; border: 1px solid #bbf7d0; border-radius: 8px; padding: 12px 16px; margin-top: 12px; font-size: 14px; color: #166534; }\n\
    .section-intro { font-size: 14px; color: #64748b; margin-bottom: 16px; }\n\
    .big-wins { display: flex; flex-direction: column; gap: 12px; margin-bottom: 24px; }\n\
    .big-win { background: #f0fdf4; border: 1px solid #bbf7d0; border-radius: 8px; padding: 16px; }\n\
    .big-win-title { font-weight: 600; font-size: 15px; color: #166534; margin-bottom: 8px; }\n\
    .big-win-desc { font-size: 14px; color: #15803d; line-height: 1.5; }\n\
    .friction-categories { display: flex; flex-direction: column; gap: 16px; margin-bottom: 24px; }\n\
    .friction-category { background: #fef2f2; border: 1px solid #fca5a5; border-radius: 8px; padding: 16px; }\n\
    .friction-title { font-weight: 600; font-size: 15px; color: #991b1b; margin-bottom: 6px; }\n\
    .friction-desc { font-size: 13px; color: #7f1d1d; margin-bottom: 10px; }\n\
    .friction-examples { margin: 0 0 0 20px; font-size: 13px; color: #334155; }\n\
    .friction-examples li { margin-bottom: 4px; }\n\
    .claude-md-section { background: #eff6ff; border: 1px solid #bfdbfe; border-radius: 8px; padding: 16px; margin-bottom: 20px; }\n\
    .claude-md-section h3 { font-size: 14px; font-weight: 600; color: #1e40af; margin: 0 0 12px 0; }\n\
    .claude-md-actions { margin-bottom: 12px; padding-bottom: 12px; border-bottom: 1px solid #dbeafe; }\n\
    .copy-all-btn { background: #2563eb; color: white; border: none; border-radius: 4px; padding: 6px 12px; font-size: 12px; cursor: pointer; font-weight: 500; transition: all 0.2s; }\n\
    .copy-all-btn:hover { background: #1d4ed8; }\n\
    .copy-all-btn.copied { background: #16a34a; }\n\
    .claude-md-item { display: flex; flex-wrap: wrap; align-items: flex-start; gap: 8px; padding: 10px 0; border-bottom: 1px solid #dbeafe; }\n\
    .claude-md-item:last-child { border-bottom: none; }\n\
    .cmd-checkbox { margin-top: 2px; }\n\
    .cmd-code { background: white; padding: 8px 12px; border-radius: 4px; font-size: 12px; color: #1e40af; border: 1px solid #bfdbfe; font-family: monospace; display: block; white-space: pre-wrap; word-break: break-word; flex: 1; }\n\
    .cmd-why { font-size: 12px; color: #64748b; width: 100%; padding-left: 24px; margin-top: 4px; }\n\
    .features-section, .patterns-section { display: flex; flex-direction: column; gap: 12px; margin: 16px 0; }\n\
    .feature-card { background: #f0fdf4; border: 1px solid #86efac; border-radius: 8px; padding: 16px; }\n\
    .pattern-card { background: #f0f9ff; border: 1px solid #7dd3fc; border-radius: 8px; padding: 16px; }\n\
    .feature-title, .pattern-title { font-weight: 600; font-size: 15px; color: #0f172a; margin-bottom: 6px; }\n\
    .feature-oneliner { font-size: 14px; color: #475569; margin-bottom: 8px; }\n\
    .pattern-summary { font-size: 14px; color: #475569; margin-bottom: 8px; }\n\
    .feature-why, .pattern-detail { font-size: 13px; color: #334155; line-height: 1.5; }\n\
    .feature-examples { margin-top: 12px; }\n\
    .feature-example { padding: 8px 0; border-top: 1px solid #d1fae5; }\n\
    .feature-example:first-child { border-top: none; }\n\
    .example-code-row { display: flex; align-items: flex-start; gap: 8px; }\n\
    .example-code { flex: 1; background: #f1f5f9; padding: 8px 12px; border-radius: 4px; font-family: monospace; font-size: 12px; color: #334155; overflow-x: auto; white-space: pre-wrap; }\n\
    .copyable-prompt-section { margin-top: 12px; padding-top: 12px; border-top: 1px solid #e2e8f0; }\n\
    .copyable-prompt-row { display: flex; align-items: flex-start; gap: 8px; }\n\
    .copyable-prompt { flex: 1; background: #f8fafc; padding: 10px 12px; border-radius: 4px; font-family: monospace; font-size: 12px; color: #334155; border: 1px solid #e2e8f0; white-space: pre-wrap; line-height: 1.5; }\n\
    .pattern-prompt { background: #f8fafc; padding: 12px; border-radius: 6px; margin-top: 12px; border: 1px solid #e2e8f0; }\n\
    .pattern-prompt code { font-family: monospace; font-size: 12px; color: #334155; display: block; white-space: pre-wrap; margin-bottom: 8px; }\n\
    .prompt-label { font-size: 11px; font-weight: 600; text-transform: uppercase; color: #64748b; margin-bottom: 6px; }\n\
    .copy-btn { background: #e2e8f0; border: none; border-radius: 4px; padding: 4px 8px; font-size: 11px; cursor: pointer; color: #475569; flex-shrink: 0; }\n\
    .copy-btn:hover { background: #cbd5e1; }\n\
    .horizon-section { display: flex; flex-direction: column; gap: 16px; }\n\
    .horizon-card { background: linear-gradient(135deg, #faf5ff 0%, #f5f3ff 100%); border: 1px solid #c4b5fd; border-radius: 8px; padding: 16px; }\n\
    .horizon-title { font-weight: 600; font-size: 15px; color: #5b21b6; margin-bottom: 8px; }\n\
    .horizon-possible { font-size: 14px; color: #334155; margin-bottom: 10px; line-height: 1.5; }\n\
    .horizon-tip { font-size: 13px; color: #6b21a8; background: rgba(255,255,255,0.6); padding: 8px 12px; border-radius: 4px; }\n\
    .fun-ending { background: linear-gradient(135deg, #fef3c7 0%, #fde68a 100%); border: 1px solid #fbbf24; border-radius: 12px; padding: 24px; margin-top: 40px; text-align: center; }\n\
    .fun-headline { font-size: 18px; font-weight: 600; color: #78350f; margin-bottom: 8px; }\n\
    .fun-detail { font-size: 14px; color: #92400e; }\n\
    ul.sections { margin: 8px 0 0 20px; font-size: 13px; color: #475569; }\n\
    @media (max-width: 640px) { .charts-row { grid-template-columns: 1fr; } .stats-row, .mc-row { justify-content: center; } }\n";

/// The provider-free page: the aggregate only, with every narrative and facet
/// section named as not generated. [`render_html_with_insights`] adds them.
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
pub(crate) fn render_html(data: &AggregatedData) -> String {
    render_html_with_insights(data, None, &[])
}

/// [`render_html`] plus the charts and model-written sections a caller has on
/// hand.
///
/// `facets` fills legacy's six facet bar charts (`insights.ts:2519-2545`,
/// `:2610-2642`); `None` means this run extracted none, so those cards are
/// omitted and the page keeps saying so instead of showing six empty charts.
///
/// `narratives` renders the narrative sections plus the closing Fun Ending in
/// legacy's page order (`insights.ts:1966-2269`), whatever order the caller
/// collected them in. "At a Glance" moves to its legacy slot above the stats
/// row (`:2497`); each other section is placed between the chart rows legacy
/// puts it between (`:2510-2640`), so the facets and the prose stay
/// interleaved. One deviation: legacy opens with the project-area cards and
/// then the goal/tool charts, while this port keeps the two opening chart rows
/// first — the black-box report fixture pins `section-goals` ahead of the
/// project-area text. Sections this page does not have stay listed under "Not
/// generated in this build".
pub(crate) fn render_html_with_insights(
    data: &AggregatedData,
    facets: Option<&FacetCounts>,
    narratives: &[NarrativeSection<'_>],
) -> String {
    let subtitle = format!(
        "{} messages across {} sessions{} | {}",
        group_thousands(data.total_messages),
        group_thousands(data.total_sessions as u64),
        if data.total_sessions_scanned > data.total_sessions {
            format!(
                " ({} total)",
                group_thousands(data.total_sessions_scanned as u64)
            )
        } else {
            String::new()
        },
        date_range(data),
    );

    let missing = missing_narratives(narratives);
    let mut slots = NarrativeSlots::new(narratives);
    let body = [
        "<h1>Claude Code Insights</h1>".to_owned(),
        format!("<p class=\"subtitle\">{subtitle}</p>"),
        at_a_glance_html(narratives),
        nav_toc_html(narratives),
        stats_row(data),
        // This report's extra aggregate cards: legacy's page has no overview,
        // project or session table, so they stay ahead of its own first chart
        // row (`insights.ts:2519`).
        overview_html(data),
        counts_card(
            "Projects",
            "section-projects",
            &data.projects,
            "No project data",
            "#2563eb",
        ),
        sessions_html(data),
        // Legacy's first two chart rows: goals beside the tool counts
        // (`insights.ts:2519-2531`), languages beside session types
        // (`:2533-2545`), then What You Work On and How You Use CC.
        charts_row(&[
            facet_card(
                facets.map(|facets| &facets.goal_categories),
                "What You Wanted",
                "section-goals",
                "#2563eb",
                None,
            ),
            chart_card(
                "Top Tools Used",
                "section-tools",
                &labelled_top_counts(&data.tool_counts, MAX_FACET_BARS),
                "#0891b2",
                "No tool calls recorded",
            ),
        ]),
        charts_row(&[
            chart_card(
                "Languages",
                "section-languages",
                &crate::slash::insights::ordered_top_languages(data, MAX_FACET_BARS)
                    .into_iter()
                    .map(|(key, count)| (facet_label(&key), count))
                    .collect::<Vec<_>>(),
                "#10b981",
                "No file languages recorded",
            ),
            facet_card(
                facets.map(|facets| &facets.session_types),
                "Session Types",
                "section-session-types",
                "#8b5cf6",
                None,
            ),
        ]),
        slots.take("Project Areas"),
        // How You Use CC, then the response-time histogram, the multi-clauding
        // card, and the time-of-day/tool-error pair (`:2547-2606`).
        slots.take("Interaction Style"),
        response_time_html(data),
        multi_clauding_html(data),
        charts_row(&[time_of_day_html(data), tool_errors_html(data)]),
        // Impressive Things, then the success/outcome pair (`:2608-2624`).
        slots.take("Impressive Things You Did"),
        charts_row(&[
            facet_card(
                facets.map(|facets| &facets.success),
                "What Helped Most (Claude's Capabilities)",
                "section-success",
                "#16a34a",
                None,
            ),
            facet_card(
                facets.map(|facets| &facets.outcomes),
                "Outcomes",
                "section-outcomes",
                "#8b5cf6",
                Some(OUTCOME_ORDER),
            ),
        ]),
        // Where Things Go Wrong, then friction beside satisfaction
        // (`:2626-2642`), the suggestions and horizon cards, and the banner.
        slots.take("Where Things Go Wrong"),
        charts_row(&[
            facet_card(
                facets.map(|facets| &facets.friction),
                "Primary Friction Types",
                "section-facet-friction",
                "#dc2626",
                None,
            ),
            facet_card(
                facets.map(|facets| &facets.satisfaction),
                "Inferred Satisfaction (model-estimated)",
                "section-satisfaction",
                "#eab308",
                Some(SATISFACTION_ORDER),
            ),
        ]),
        slots.take("Features to Try"),
        slots.take("On the Horizon"),
        slots.take("Fun Ending"),
        slots.rest(),
        not_generated_html(data, facets.is_none(), &missing),
        page_script_html(data, narratives),
    ]
    .into_iter()
    .filter(|section| !section.is_empty())
    .collect::<Vec<_>>()
    .join("\n");

    format!(
        "<!DOCTYPE html>\n\
         <html>\n\
         <head>\n\
         \x20 <meta charset=\"utf-8\">\n\
         \x20 <title>Claude Code Insights</title>\n\
         \x20 <link href=\"https://fonts.googleapis.com/css2?family=Inter:wght@400;500;600;700&display=swap\" rel=\"stylesheet\">\n\
         \x20 <style>\n{CSS}\x20 </style>\n\
         </head>\n\
         <body>\n\
         <div class=\"container\">\n\
         {body}\n\
         </div>\n\
         </body>\n\
         </html>\n"
    )
}

/// Legacy's five stat cards (`insights.ts:2510-2516`).
fn stats_row(data: &AggregatedData) -> String {
    let cards = [
        (group_thousands(data.total_messages), "Messages"),
        (
            format!(
                "+{}/-{}",
                group_thousands(data.total_lines_added),
                group_thousands(data.total_lines_removed)
            ),
            "Lines",
        ),
        (data.total_files_modified.to_string(), "Files"),
        (data.days_active.to_string(), "Days"),
        // Legacy interpolates the number itself (`insights.ts:2515`), so an
        // even split reads `2`, not `2.0`.
        (format!("{}", data.messages_per_day), "Msgs/Day"),
    ];
    let mut html = String::from("<div class=\"stats-row\">\n");
    for (value, label) in cards {
        html.push_str(&format!(
            "  <div class=\"stat\"><div class=\"stat-value\">{value}</div><div class=\"stat-label\">{label}</div></div>\n"
        ));
    }
    html.push_str("</div>");
    html
}

/// A provider-free "At a Glance" substitute: the numbers legacy's overview
/// charts would otherwise bury (`insights.ts:1652`, `:1241-1323`).
fn overview_html(data: &AggregatedData) -> String {
    let mut rows = vec![
        (
            "Sessions analyzed".to_owned(),
            data.total_sessions.to_string(),
        ),
        (
            "Sessions scanned".to_owned(),
            data.total_sessions_scanned.to_string(),
        ),
        (
            "Duration".to_owned(),
            format!("{:.1}h", data.total_duration_hours),
        ),
        (
            "Tokens".to_owned(),
            format!(
                "{} input / {} output",
                group_thousands(data.total_input_tokens),
                group_thousands(data.total_output_tokens)
            ),
        ),
        ("Git commits".to_owned(), data.git_commits.to_string()),
        ("Git pushes".to_owned(), data.git_pushes.to_string()),
        ("Tool errors".to_owned(), data.total_tool_errors.to_string()),
        (
            "User interruptions".to_owned(),
            data.total_interruptions.to_string(),
        ),
        (
            "Sessions using agents".to_owned(),
            data.sessions_using_task_agent.to_string(),
        ),
        (
            "Sessions using MCP".to_owned(),
            data.sessions_using_mcp.to_string(),
        ),
        (
            "Sessions using web search".to_owned(),
            data.sessions_using_web_search.to_string(),
        ),
        (
            "Sessions using web fetch".to_owned(),
            data.sessions_using_web_fetch.to_string(),
        ),
    ];
    if !data.user_response_times.is_empty() {
        rows.push((
            "Response time".to_owned(),
            format!(
                "median {:.1}s / avg {:.1}s",
                data.median_response_time, data.avg_response_time
            ),
        ));
    }
    if let Some(hour) = peak_hour(&data.message_hours) {
        rows.push(("Peak hour".to_owned(), format!("{hour}:00-{}:00", hour + 1)));
    }

    let mut html = String::from(
        "<h2 id=\"section-overview\">Overview</h2>\n<div class=\"chart-card\">\n<table class=\"counts\">\n",
    );
    for (label, value) in rows {
        html.push_str(&format!(
            "<tr><td>{}</td><td class=\"num\">{}</td></tr>\n",
            escape_html(&label),
            escape_html(&value)
        ));
    }
    html.push_str("</table>\n</div>");
    html
}

/// Legacy's Multi-Clauding card (`insights.ts:2553-2584`), including its
/// `Math.round(100 * during / total)` percentage and the single-session copy.
fn multi_clauding_html(data: &AggregatedData) -> String {
    let mut html = String::from(
        "<h2 id=\"section-multi-clauding\">Multi-Clauding (Parallel Sessions)</h2>\n<div class=\"chart-card\">\n",
    );
    if data.multi_clauding.overlap_events == 0 {
        html.push_str(
            "<p class=\"note\">No parallel session usage detected. You typically work with one \
             Claude Code session at a time.</p>\n",
        );
    } else {
        let percent = if data.total_messages == 0 {
            0
        } else {
            (100.0 * data.multi_clauding.user_messages_during as f64 / data.total_messages as f64)
                .round() as u64
        };
        let cards = [
            (
                data.multi_clauding.overlap_events.to_string(),
                "Overlap Events",
            ),
            (
                data.multi_clauding.sessions_involved.to_string(),
                "Sessions Involved",
            ),
            (format!("{percent}%"), "Of Messages"),
        ];
        html.push_str("<div class=\"mc-row\">\n");
        for (value, label) in cards {
            html.push_str(&format!(
                "  <div class=\"mc-stat\"><div class=\"mc-value\">{value}</div><div class=\"mc-label\">{label}</div></div>\n"
            ));
        }
        html.push_str(
            "</div>\n<p class=\"note\">You run multiple Claude Code sessions simultaneously. \
             Multi-clauding is detected when sessions overlap in time, suggesting parallel \
             workflows.</p>\n",
        );
    }
    html.push_str("</div>");
    html
}

/// Legacy's bar chart markup (`generateBarChart`, `insights.ts:1843-1860`):
/// `.bar-row` holds the label, a `.bar-track` with a width-relative `.bar-fill`
/// in the chart's colour, and the count in `.bar-value`.
///
/// The width is legacy's own expression, `(count / maxVal) * 100`
/// (`insights.ts:1849`) — the division first, because the other grouping lands
/// on a different double (`2/3*100` is `66.66666666666666`, `100*2/3` is
/// `66.66666666666667`) — and it is printed as the full-precision number
/// `Number#toString` produces, so a 100% bar reads `width:100%` and a third
/// reads `width:33.33333333333333%`. Every label is escaped, because project
/// paths and tool names are user-controlled.
fn bar_rows(rows: &[(String, u64)], color: &str) -> String {
    let max = rows
        .iter()
        .map(|(_, count)| *count)
        .max()
        .unwrap_or(0)
        .max(1);
    rows.iter()
        .map(|(label, count)| {
            let width = *count as f64 / max as f64 * 100.0;
            format!(
                "<div class=\"bar-row\">\n  <div class=\"bar-label\">{}</div>\n  \
                 <div class=\"bar-track\"><div class=\"bar-fill\" style=\"width:{width}%;\
                 background:{color}\"></div></div>\n  <div class=\"bar-value\">{count}</div>\n</div>",
                escape_html(label)
            )
        })
        .collect::<Vec<_>>()
        .join("\n")
}

/// Legacy's two-column chart grid (`insights.ts:2519-2642`): `.charts-row` is a
/// `1fr 1fr` grid, so a row with one card leaves the second column empty rather
/// than stretching the card. `cards` may hold empty strings (a chart the caller
/// cannot fill), which drop out before the row is built.
fn charts_row(cards: &[String]) -> String {
    let cards = cards
        .iter()
        .filter(|card| !card.is_empty())
        .map(String::as_str)
        .collect::<Vec<_>>();
    if cards.is_empty() {
        return String::new();
    }
    format!("<div class=\"charts-row\">\n{}\n</div>", cards.join("\n"))
}

/// One chart card as legacy's template writes it: `.chart-card` with an
/// optional anchor id, a `.chart-title`, and the bars — or the empty copy
/// `generateBarChart` answers with when a bucket has no entries.
fn chart_card(title: &str, id: &str, rows: &[(String, u64)], color: &str, empty: &str) -> String {
    let body = if rows.is_empty() {
        format!("<p class=\"empty\">{empty}</p>")
    } else {
        bar_rows(rows, color)
    };
    format!(
        "<div class=\"chart-card\" id=\"{id}\">\n<div class=\"chart-title\">{}</div>\n{body}\n</div>",
        escape_html(title)
    )
}

/// One aggregate bar card under its own `<h2>`. Projects is the only aggregate
/// legacy does not chart, so this port gives it legacy's `generateBarChart`
/// shape — six bars, and a count of what was left out.
fn counts_card(
    heading: &str,
    id: &str,
    counts: &BTreeMap<String, u64>,
    empty: &str,
    color: &str,
) -> String {
    // 6 is legacy's only bar-list cap (`generateBarChart`'s `maxItems`
    // default); project paths keep their raw spelling, because legacy charts
    // no project counts and its `LABEL_MAP` cleanup is for category keys.
    let rows = top_counts(counts, MAX_FACET_BARS);
    let body = if rows.is_empty() {
        format!("<p class=\"empty\">{empty}</p>\n")
    } else {
        format!("{}\n", bar_rows(&rows, color))
    };
    let mut html = format!(
        "<h2 id=\"{id}\">{}</h2>\n<div class=\"chart-card\">\n{body}",
        escape_html(heading)
    );
    if counts.len() > rows.len() {
        html.push_str(&format!(
            "<p class=\"empty\">{} more not shown</p>\n",
            counts.len() - rows.len()
        ));
    }
    html.push_str("</div>");
    html
}

/// One legacy facet bar chart (`generateBarChart`, `insights.ts:1824-1861`):
/// six bars, [`LABEL_MAP`] labels, and an optional fixed category order. A
/// missing facet rollup (`None`) omits the card entirely; a present but empty
/// one keeps legacy's `No data` copy.
fn facet_card(
    counts: Option<&BTreeMap<String, u64>>,
    heading: &str,
    id: &str,
    color: &str,
    order: Option<&[&str]>,
) -> String {
    let Some(counts) = counts else {
        return String::new();
    };
    let rows = match order {
        Some(order) => order
            .iter()
            .filter_map(|key| {
                counts
                    .get(*key)
                    .filter(|count| **count > 0)
                    .map(|count| (facet_label(key), *count))
            })
            .collect::<Vec<_>>(),
        None => top_counts(counts, MAX_FACET_BARS)
            .into_iter()
            .map(|(key, count)| (facet_label(&key), count))
            .collect(),
    };
    chart_card(heading, id, &rows, color, "No data")
}

/// Legacy's response-time histogram card (`insights.ts:2552-2560`) over
/// `generateResponseTimeHistogram` (`:1863-1900`): seven buckets, always
/// followed by the median/average footnote.
fn response_time_html(data: &AggregatedData) -> String {
    let mut counts = [0_u64; RESPONSE_TIME_BUCKETS.len()];
    for seconds in &data.user_response_times {
        let index = RESPONSE_TIME_BUCKETS
            .iter()
            .position(|(_, upper)| seconds < upper)
            .unwrap_or(RESPONSE_TIME_BUCKETS.len() - 1);
        counts[index] += 1;
    }
    let rows = RESPONSE_TIME_BUCKETS
        .iter()
        .zip(counts)
        .map(|((label, _), count)| ((*label).to_owned(), count))
        .collect::<Vec<_>>();
    // Legacy answers an empty sample — and an all-zero bucket set — with the
    // same sentence.
    let body = if data.user_response_times.is_empty() {
        "<p class=\"empty\">No response time data</p>".to_owned()
    } else {
        bar_rows(&rows, RESPONSE_TIME_COLOR)
    };
    format!(
        "<div class=\"chart-card\" id=\"section-response-time\">\n\
         <div class=\"chart-title\">User Response Time Distribution</div>\n\
         {body}\n\
         <div style=\"font-size: 12px; color: #64748b; margin-top: 8px;\">\n\
         Median: {:.1}s &bull; Average: {:.1}s\n\
         </div>\n</div>",
        data.median_response_time, data.avg_response_time
    )
}

/// Legacy's "User Messages by Time of Day" card (`insights.ts:2587-2601`).
///
/// Legacy bins the hours into four periods and rotates them from a timezone
/// selector. This port keeps the same card and selector but draws one bar per
/// hour for all 24 hours, which is the granularity the aggregate already has:
/// `data.message_hours` holds local hour-of-day values, so the selector only
/// relabels the axis. The `.bar-row` markup matches the bars the script
/// re-renders, so a browser without scripting still sees the chart.
fn time_of_day_html(data: &AggregatedData) -> String {
    let counts = hour_counts(&data.message_hours);
    let rows = (0..24_u32)
        .map(|hour| {
            (
                format!("{hour}:00"),
                counts.get(&hour).copied().unwrap_or(0),
            )
        })
        .collect::<Vec<_>>();
    let body = if data.message_hours.is_empty() {
        "<p class=\"empty\">No time data</p>".to_owned()
    } else {
        bar_rows(&rows, TIME_OF_DAY_COLOR)
    };
    format!(
        "<div class=\"chart-card\" id=\"section-time-of-day\">\n\
         <div class=\"chart-title\" style=\"display: flex; align-items: center; gap: 12px;\">\n\
         User Messages by Time of Day\n\
         <select id=\"timezone-select\" style=\"font-size: 12px; padding: 4px 8px; border-radius: 4px; border: 1px solid #e2e8f0;\">\n\
         <option value=\"local\">Local time</option>\n\
         <option value=\"utc\">UTC</option>\n\
         </select>\n\
         </div>\n\
         <div id=\"hour-histogram\">\n{body}\n</div>\n\
         <p class=\"note\" id=\"hour-zone-note\">Hours as recorded in your local time zone.</p>\n\
         </div>"
    )
}

/// Legacy's "Tool Errors Encountered" card (`insights.ts:2602-2606`): the tool
/// error categories as red bars, or `No tool errors` when nothing failed.
fn tool_errors_html(data: &AggregatedData) -> String {
    chart_card(
        "Tool Errors Encountered",
        "section-tool-errors",
        &labelled_top_counts(&data.tool_error_categories, MAX_FACET_BARS),
        TOOL_ERROR_COLOR,
        "No tool errors",
    )
}

/// The hour-of-day rollup shared by the static chart and the script's
/// `rawHourCounts` (`getHourCountsJson`, `insights.ts:1939-1944`).
fn hour_counts(hours: &[u32]) -> BTreeMap<u32, u64> {
    let mut counts = BTreeMap::new();
    for hour in hours {
        *counts.entry(*hour).or_default() += 1;
    }
    counts
}

/// Legacy lists sessions in its markdown header (`insights.ts:927-938`) rather
/// than its HTML page, but the aggregate already caps and shapes them at 50
/// (`MAX_SESSION_SUMMARIES`), so they belong in the shareable page too.
fn sessions_html(data: &AggregatedData) -> String {
    let mut html =
        String::from("<h2 id=\"section-sessions\">Sessions</h2>\n<div class=\"chart-card\">\n");
    if data.session_summaries.is_empty() {
        html.push_str("<p class=\"empty\">No session summaries captured.</p>\n</div>");
        return html;
    }
    html.push_str(
        "<table class=\"counts\">\n<thead><tr><th>Date</th><th>Session</th><th>Summary</th></tr></thead>\n<tbody>\n",
    );
    for summary in &data.session_summaries {
        html.push_str(&format!(
            "<tr><td>{}</td><td><code>{}</code></td><td>{}</td></tr>\n",
            escape_html(&summary.date),
            escape_html(&summary.id),
            escape_html(&summary.summary)
        ));
    }
    html.push_str("</tbody>\n</table>\n</div>");
    html
}

/// `generateBarChart`'s label cleanup (`insights.ts:1847-1850`): the legacy
/// map first, then underscores to spaces with each word title-cased.
fn facet_label(key: &str) -> String {
    if let Some((_, label)) = LABEL_MAP.iter().find(|(name, _)| *name == key) {
        return (*label).to_owned();
    }
    let mut label = String::with_capacity(key.len());
    let mut word_start = true;
    for character in key.chars() {
        if character == '_' {
            label.push(' ');
            word_start = true;
        } else if word_start {
            label.extend(character.to_uppercase());
            word_start = false;
        } else {
            label.push(character);
        }
    }
    label
}

/// [`top_counts`] with `generateBarChart`'s label cleanup (`insights.ts:1847-1854`).
/// Legacy hands every bucket key of a `generateBarChart` call through
/// [`LABEL_MAP`] and the underscore fallback, so a tool reported as
/// `web_search` reads `Web Search` and a language stored as `_ts` loses its
/// leading underscore the same way.
fn labelled_top_counts(counts: &BTreeMap<String, u64>, limit: usize) -> Vec<(String, u64)> {
    top_counts(counts, limit)
        .into_iter()
        .map(|(key, count)| (facet_label(&key), count))
        .collect()
}

/// The "At a Glance" box legacy opens the page with (`insights.ts:1968-1980`,
/// `:2497`): a highlighted card above the stats row, omitted when the caller
/// did not supply that section.
///
/// A structured section renders legacy's four `.glance-section` rows, each
/// labelled and closed with its `.see-more` link into the matching card; a
/// section without fields keeps the flattened body, so prose from a model that
/// ignored the JSON schema still appears.
fn at_a_glance_html(narratives: &[NarrativeSection<'_>]) -> String {
    let Some(narrative) = narratives.iter().find(|narrative| {
        section_matches(narrative.section, AT_A_GLANCE) && !narrative.body.trim().is_empty()
    }) else {
        return String::new();
    };
    let inner = match narrative.fields {
        Some(SectionFields::AtAGlance(glance)) => at_a_glance_sections_html(glance),
        _ => markdown_to_html(narrative.body),
    };
    format!(
        "<div class=\"at-a-glance\" id=\"section-at-a-glance\">\n\
         <div class=\"glance-title\">At a Glance</div>\n\
         <div class=\"glance-sections\">\n{inner}\n</div>\n</div>"
    )
}

/// Legacy's four labelled rows (`insights.ts:1972-1975`), each linking to the
/// section it summarises. The labels and links are fixed; only the model's
/// paragraph is escaped.
fn at_a_glance_sections_html(glance: &AtAGlance) -> String {
    let rows = [
        (
            glance.whats_working.as_deref(),
            "What's working:",
            "#section-wins",
            "Impressive Things You Did",
        ),
        (
            glance.whats_hindering.as_deref(),
            "What's hindering you:",
            "#section-friction",
            "Where Things Go Wrong",
        ),
        (
            glance.quick_wins.as_deref(),
            "Quick wins to try:",
            "#section-features",
            "Features to Try",
        ),
        (
            glance.ambitious_workflows.as_deref(),
            "Ambitious workflows:",
            "#section-horizon",
            "On the Horizon",
        ),
    ];
    rows.iter()
        .filter_map(|(text, label, href, link)| {
            let text = (*text)?;
            Some(format!(
                "<div class=\"glance-section\"><strong>{label}</strong> {} <a href=\"{href}\" \
                 class=\"see-more\">{link} →</a></div>",
                escape_html_with_bold(text)
            ))
        })
        .collect::<Vec<_>>()
        .join("\n")
}

/// Places each narrative at the slot in legacy's page (`insights.ts:1966-2269`)
/// the caller's section belongs to, so the facet charts stay between the
/// sections instead of being collected above or below them.
///
/// A section the caller did not supply — or supplied with a blank body — takes
/// no slot, exactly as legacy omits the card. What is left over after every
/// known slot renders through [`NarrativeSlots::rest`] in
/// [`NARRATIVE_SECTIONS`] order, so a section this layout does not know about
/// still appears.
struct NarrativeSlots<'a, 'b> {
    narratives: &'a [NarrativeSection<'b>],
    rendered: Vec<bool>,
}

impl<'a, 'b> NarrativeSlots<'a, 'b> {
    fn new(narratives: &'a [NarrativeSection<'b>]) -> Self {
        Self {
            narratives,
            rendered: vec![false; narratives.len()],
        }
    }

    /// Render the first narrative with this section name that has body text,
    /// and mark it placed. A section without one renders nothing. Both of
    /// legacy's spellings match (see [`section_matches`]).
    fn take(&mut self, section: &str) -> String {
        let Some(index) = self.narratives.iter().position(|narrative| {
            section_matches(narrative.section, section) && !narrative.body.trim().is_empty()
        }) else {
            return String::new();
        };
        self.rendered[index] = true;
        narrative_html(self.narratives[index])
    }

    /// The sections no slot claimed, in legacy's order; a section name outside
    /// [`NARRATIVE_SECTIONS`] keeps its supplied order after the known ones.
    fn rest(&mut self) -> String {
        let mut html = Vec::new();
        for section in NARRATIVE_SECTIONS {
            if section_matches(section, AT_A_GLANCE) {
                continue;
            }
            html.push(self.take(section));
        }
        for index in 0..self.narratives.len() {
            let narrative = self.narratives[index];
            if self.rendered[index]
                || section_matches(narrative.section, AT_A_GLANCE)
                || narrative.body.trim().is_empty()
            {
                continue;
            }
            self.rendered[index] = true;
            html.push(narrative_html(narrative));
        }
        html.into_iter()
            .filter(|section| !section.is_empty())
            .collect::<Vec<_>>()
            .join("\n")
    }
}

/// One narrative section with its heading. A section whose parsed fields match
/// its legacy card renders that card (`insights.ts:1983-2269`); every other
/// case keeps the `.narrative` text card, which is what an unstructured or
/// unparseable reply still gets.
///
/// The three closing cards bring their own headings — or none, in the Fun
/// Ending's case — so they bypass the generic `<h2>`.
fn narrative_html(narrative: NarrativeSection<'_>) -> String {
    match narrative.fields {
        Some(SectionFields::Suggestions(suggestions)) => suggestions_html(suggestions),
        Some(SectionFields::Horizon(horizon)) => horizon_html(horizon),
        Some(SectionFields::FunEnding(fun)) => fun_ending_html(fun),
        fields => {
            let (id, heading) = narrative_heading(narrative.section);
            let body = match fields {
                Some(SectionFields::ProjectAreas(areas)) => project_areas_html(areas),
                Some(SectionFields::InteractionStyle(style)) => interaction_style_html(style),
                Some(SectionFields::BigWins(wins)) => big_wins_html(wins),
                Some(SectionFields::Friction(friction)) => friction_html(friction),
                _ => format!(
                    "<div class=\"narrative\">\n{}\n</div>",
                    markdown_to_html(narrative.body)
                ),
            };
            format!("<h2 id=\"{id}\">{}</h2>\n{body}", escape_html(&heading))
        }
    }
}

/// Legacy's project-area cards (`insights.ts:1983-2003`): name and
/// `~N sessions` on the header row, the description underneath.
fn project_areas_html(areas: &[ProjectArea]) -> String {
    let mut html = String::from("<div class=\"project-areas\">\n");
    for area in areas {
        html.push_str("<div class=\"project-area\">\n<div class=\"area-header\">\n");
        html.push_str(&format!(
            "<span class=\"area-name\">{}</span>\n",
            escape_html(&area.name)
        ));
        if let Some(count) = area.session_count {
            html.push_str(&format!(
                "<span class=\"area-count\">~{count} sessions</span>\n"
            ));
        }
        html.push_str("</div>\n");
        html.push_str(&format!(
            "<div class=\"area-desc\">{}</div>\n</div>\n",
            escape_html(&area.description)
        ));
    }
    html.push_str("</div>");
    html
}

/// Legacy's interaction-style card (`insights.ts:2007-2013`): the narrative
/// through `markdownToHtml`, then the optional green `.key-insight` strip.
fn interaction_style_html(style: &InteractionStyle) -> String {
    let mut html = format!(
        "<div class=\"narrative\">\n{}",
        markdown_to_html(&style.narrative)
    );
    if let Some(pattern) = &style.key_pattern {
        html.push_str(&format!(
            "\n<div class=\"key-insight\"><strong>Key pattern:</strong> {}</div>",
            escape_html(pattern)
        ));
    }
    html.push_str("\n</div>");
    html
}

/// Legacy's big-wins card (`insights.ts:2020-2034`): the `.section-intro`
/// paragraph, then one green `.big-win` per impressive workflow.
fn big_wins_html(wins: &BigWins) -> String {
    let mut html = String::new();
    if let Some(intro) = &wins.intro {
        html.push_str(&format!(
            "<p class=\"section-intro\">{}</p>\n",
            escape_html(intro)
        ));
    }
    html.push_str("<div class=\"big-wins\">\n");
    for workflow in &wins.workflows {
        html.push_str(&format!(
            "<div class=\"big-win\">\n<div class=\"big-win-title\">{}</div>\n\
             <div class=\"big-win-desc\">{}</div>\n</div>\n",
            escape_html(&workflow.title),
            escape_html(&workflow.description)
        ));
    }
    html.push_str("</div>");
    html
}

/// Legacy's friction card (`insights.ts:2041-2059`): the `.section-intro`
/// paragraph, then one red `.friction-category` per category with its
/// `.friction-examples` list.
fn friction_html(friction: &FrictionCategories) -> String {
    let mut html = String::new();
    if let Some(intro) = &friction.intro {
        html.push_str(&format!(
            "<p class=\"section-intro\">{}</p>\n",
            escape_html(intro)
        ));
    }
    html.push_str("<div class=\"friction-categories\">\n");
    for category in &friction.categories {
        html.push_str(&format!(
            "<div class=\"friction-category\">\n<div class=\"friction-title\">{}</div>\n\
             <div class=\"friction-desc\">{}</div>\n",
            escape_html(&category.category),
            escape_html(&category.description)
        ));
        if !category.examples.is_empty() {
            html.push_str("<ul class=\"friction-examples\">");
            for example in &category.examples {
                html.push_str(&format!("<li>{}</li>", escape_html(example)));
            }
            html.push_str("</ul>\n");
        }
        html.push_str("</div>\n");
    }
    html.push_str("</div>");
    html
}

/// Legacy's three suggestion cards (`insights.ts:2062-2164`): the CLAUDE.md
/// additions and the feature cards under `section-features`, then the usage
/// patterns under `section-patterns`.
///
/// Legacy prints the `section-features` heading only with the CLAUDE.md block,
/// so a reply carrying just `features_to_try` would leave the table of contents
/// with no anchor; this renderer keeps the heading whenever either group has an
/// entry. Each checkbox's `data-text` is the scaffold, a blank line and the
/// addition, which is the text legacy's copy handler reads back
/// (`copyCmdItem`, `:2212-2224`).
fn suggestions_html(suggestions: &Suggestions) -> String {
    let mut html = String::new();
    if !suggestions.claude_md_additions.is_empty() || !suggestions.features_to_try.is_empty() {
        html.push_str("<h2 id=\"section-features\">Existing CC Features to Try</h2>\n");
    }
    if !suggestions.claude_md_additions.is_empty() {
        html.push_str(
            "<div class=\"claude-md-section\">\n\
             <h3>Suggested CLAUDE.md Additions</h3>\n\
             <p style=\"font-size: 12px; color: #64748b; margin-bottom: 12px;\">Just copy this \
             into Claude Code to add it to your CLAUDE.md.</p>\n\
             <div class=\"claude-md-actions\">\n\
             <button class=\"copy-all-btn\" onclick=\"copyAllCheckedClaudeMd()\">Copy All \
             Checked</button>\n\
             </div>\n",
        );
        for (index, addition) in suggestions.claude_md_additions.iter().enumerate() {
            let scaffold = addition
                .prompt_scaffold
                .as_deref()
                .unwrap_or("Add to CLAUDE.md");
            html.push_str(&format!(
                "<div class=\"claude-md-item\">\n\
                 <input type=\"checkbox\" id=\"cmd-{index}\" class=\"cmd-checkbox\" checked \
                 data-text=\"{}\">\n\
                 <label for=\"cmd-{index}\">\n\
                 <code class=\"cmd-code\">{}</code>\n\
                 <button class=\"copy-btn\" onclick=\"copyCmdItem({index})\">Copy</button>\n\
                 </label>\n\
                 <div class=\"cmd-why\">{}</div>\n\
                 </div>\n",
                escape_html(&format!("{scaffold}\n\n{}", addition.addition)),
                escape_html(&addition.addition),
                escape_html(&addition.why)
            ));
        }
        html.push_str("</div>\n");
    }
    if !suggestions.features_to_try.is_empty() {
        html.push_str(
            "<p style=\"font-size: 13px; color: #64748b; margin-bottom: 12px;\">Just copy this \
             into Claude Code and it'll set it up for you.</p>\n\
             <div class=\"features-section\">\n",
        );
        for feature in &suggestions.features_to_try {
            html.push_str("<div class=\"feature-card\">\n");
            html.push_str(&format!(
                "<div class=\"feature-title\">{}</div>\n",
                escape_html(&feature.feature)
            ));
            html.push_str(&format!(
                "<div class=\"feature-oneliner\">{}</div>\n",
                escape_html(&feature.one_liner)
            ));
            html.push_str(&format!(
                "<div class=\"feature-why\"><strong>Why for you:</strong> {}</div>\n",
                escape_html(&feature.why_for_you)
            ));
            if let Some(code) = &feature.example_code {
                html.push_str(
                    "<div class=\"feature-examples\">\n\
                     <div class=\"feature-example\">\n\
                     <div class=\"example-code-row\">\n",
                );
                html.push_str(&format!(
                    "<code class=\"example-code\">{}</code>\n",
                    escape_html(code)
                ));
                html.push_str(
                    "<button class=\"copy-btn\" onclick=\"copyText(this)\">Copy</button>\n\
                     </div>\n</div>\n</div>\n",
                );
            }
            html.push_str("</div>\n");
        }
        html.push_str("</div>\n");
    }
    if !suggestions.usage_patterns.is_empty() {
        html.push_str(
            "<h2 id=\"section-patterns\">New Ways to Use Claude Code</h2>\n\
             <p style=\"font-size: 13px; color: #64748b; margin-bottom: 12px;\">Just copy this \
             into Claude Code and it'll walk you through it.</p>\n\
             <div class=\"patterns-section\">\n",
        );
        for pattern in &suggestions.usage_patterns {
            html.push_str("<div class=\"pattern-card\">\n");
            html.push_str(&format!(
                "<div class=\"pattern-title\">{}</div>\n",
                escape_html(&pattern.title)
            ));
            html.push_str(&format!(
                "<div class=\"pattern-summary\">{}</div>\n",
                escape_html(&pattern.suggestion)
            ));
            if let Some(detail) = &pattern.detail {
                html.push_str(&format!(
                    "<div class=\"pattern-detail\">{}</div>\n",
                    escape_html(detail)
                ));
            }
            if let Some(prompt) = &pattern.copyable_prompt {
                html.push_str(
                    "<div class=\"copyable-prompt-section\">\n\
                     <div class=\"prompt-label\">Paste into Claude Code:</div>\n\
                     <div class=\"copyable-prompt-row\">\n",
                );
                html.push_str(&format!(
                    "<code class=\"copyable-prompt\">{}</code>\n",
                    escape_html(prompt)
                ));
                html.push_str(
                    "<button class=\"copy-btn\" onclick=\"copyText(this)\">Copy</button>\n\
                     </div>\n</div>\n",
                );
            }
            html.push_str("</div>\n");
        }
        html.push_str("</div>\n");
    }
    html
}

/// Legacy's On the Horizon cards (`insights.ts:2167-2188`): the
/// `.section-intro` paragraph, then one purple `.horizon-card` per
/// opportunity with its `.horizon-tip` and `.pattern-prompt` paste box.
fn horizon_html(horizon: &Horizon) -> String {
    let mut html = String::from("<h2 id=\"section-horizon\">On the Horizon</h2>\n");
    if let Some(intro) = &horizon.intro {
        html.push_str(&format!(
            "<p class=\"section-intro\">{}</p>\n",
            escape_html(intro)
        ));
    }
    html.push_str("<div class=\"horizon-section\">\n");
    for opportunity in &horizon.opportunities {
        html.push_str(&format!(
            "<div class=\"horizon-card\">\n<div class=\"horizon-title\">{}</div>\n\
             <div class=\"horizon-possible\">{}</div>\n",
            escape_html(&opportunity.title),
            escape_html(&opportunity.whats_possible)
        ));
        if let Some(tip) = &opportunity.how_to_try {
            html.push_str(&format!(
                "<div class=\"horizon-tip\"><strong>Getting started:</strong> {}</div>\n",
                escape_html(tip)
            ));
        }
        if let Some(prompt) = &opportunity.copyable_prompt {
            html.push_str(&format!(
                "<div class=\"pattern-prompt\"><div class=\"prompt-label\">Paste into Claude \
                 Code:</div><code>{}</code><button class=\"copy-btn\" \
                 onclick=\"copyText(this)\">Copy</button></div>\n",
                escape_html(prompt)
            ));
        }
        html.push_str("</div>\n");
    }
    html.push_str("</div>");
    html
}

/// Legacy's closing banner (`insights.ts:2262-2269`): the quoted headline and
/// the optional detail, with no `<h2>` above it. The `section-fun-ending` id
/// keeps the anchor the text fallback uses, so a deep link works either way.
fn fun_ending_html(fun: &FunEnding) -> String {
    let mut html = format!(
        "<div class=\"fun-ending\" id=\"section-fun-ending\">\n\
         <div class=\"fun-headline\">\"{}\"</div>\n",
        escape_html(&fun.headline)
    );
    if let Some(detail) = &fun.detail {
        html.push_str(&format!(
            "<div class=\"fun-detail\">{}</div>\n",
            escape_html(detail)
        ));
    }
    html.push_str("</div>");
    html
}

/// Legacy's `.nav-toc` block (`insights.ts:2499-2507`), between the At a Glance
/// box and the stats row. Legacy always emits it; this renderer emits it only
/// when the page has a narrative section to jump to, so the provider-free
/// aggregate page carries no dead links.
fn nav_toc_html(narratives: &[NarrativeSection<'_>]) -> String {
    let has_section = narratives
        .iter()
        .any(|narrative| narrative.section != AT_A_GLANCE && !narrative.body.trim().is_empty());
    if !has_section {
        return String::new();
    }
    let links = NAV_LINKS
        .iter()
        .map(|(id, label)| format!("<a href=\"#{id}\">{label}</a>"))
        .collect::<Vec<_>>()
        .join("\n");
    format!("<nav class=\"nav-toc\">\n{links}\n</nav>")
}

/// The page's single `<script>` block (`insights.ts:2384-2491`): the copy
/// handlers the suggestion and horizon cards call, and the timezone selector
/// that re-renders the hour histogram.
///
/// Legacy always emits its script; this port emits one block when any card
/// needs it — the copy handlers only when a card carries a copy target, the
/// histogram handlers always, because the time-of-day card is always on the
/// page. One block keeps the page to a single `<script>`.
fn page_script_html(data: &AggregatedData, narratives: &[NarrativeSection<'_>]) -> String {
    let mut script = String::new();
    if copy_target_present(narratives) {
        script.push_str(COPY_HANDLERS);
    }
    script.push_str(&HOUR_HISTOGRAM_SCRIPT.replace("__HOUR_COUNTS__", &hour_counts_json(data)));
    format!("<script>\n{script}</script>")
}

/// Whether any rendered card carries something a copy button can read.
fn copy_target_present(narratives: &[NarrativeSection<'_>]) -> bool {
    narratives.iter().any(|narrative| match narrative.fields {
        Some(SectionFields::Suggestions(suggestions)) => {
            !suggestions.claude_md_additions.is_empty()
                || suggestions
                    .features_to_try
                    .iter()
                    .any(|feature| feature.example_code.is_some())
                || suggestions
                    .usage_patterns
                    .iter()
                    .any(|pattern| pattern.copyable_prompt.is_some())
        }
        Some(SectionFields::Horizon(horizon)) => horizon
            .opportunities
            .iter()
            .any(|opportunity| opportunity.copyable_prompt.is_some()),
        _ => false,
    })
}

/// `getHourCountsJson` (`insights.ts:1939-1944`): the hour-of-day rollup as the
/// object literal the script rotates. Hours are integers from the aggregate, so
/// no escaping is needed.
fn hour_counts_json(data: &AggregatedData) -> String {
    let entries = hour_counts(&data.message_hours)
        .iter()
        .map(|(hour, count)| format!("\"{hour}\":{count}"))
        .collect::<Vec<_>>()
        .join(",");
    format!("{{{entries}}}")
}

/// Legacy's `updateHourHistogram` (`insights.ts:2427-2486`): rotate the hour
/// buckets by an offset and rebuild the same `.bar-row` markup in the DOM, plus
/// the selector that feeds it. The offset is the browser's own UTC offset, so
/// switching between local time and UTC needs no timezone library; the note
/// under the chart names which one is showing.
const HOUR_HISTOGRAM_SCRIPT: &str = "    const rawHourCounts = __HOUR_COUNTS__;\n\
    function renderHourHistogram(offset) {\n\
      const container = document.getElementById('hour-histogram');\n\
      if (!container) { return; }\n\
      const counts = {};\n\
      for (const [hour, count] of Object.entries(rawHourCounts)) {\n\
        const shifted = ((parseInt(hour, 10) + offset) % 24 + 24) % 24;\n\
        counts[shifted] = (counts[shifted] || 0) + count;\n\
      }\n\
      let max = 1;\n\
      for (const count of Object.values(counts)) {\n\
        if (count > max) { max = count; }\n\
      }\n\
      container.textContent = '';\n\
      for (let hour = 0; hour < 24; hour++) {\n\
        const count = counts[hour] || 0;\n\
        const row = document.createElement('div');\n\
        row.className = 'bar-row';\n\
        const label = document.createElement('div');\n\
        label.className = 'bar-label';\n\
        label.textContent = hour + ':00';\n\
        const track = document.createElement('div');\n\
        track.className = 'bar-track';\n\
        const fill = document.createElement('div');\n\
        fill.className = 'bar-fill';\n\
        fill.style.width = (count / max) * 100 + '%';\n\
        fill.style.background = '#8b5cf6';\n\
        track.appendChild(fill);\n\
        const value = document.createElement('div');\n\
        value.className = 'bar-value';\n\
        value.textContent = count;\n\
        row.appendChild(label);\n\
        row.appendChild(track);\n\
        row.appendChild(value);\n\
        container.appendChild(row);\n\
      }\n\
    }\n\
    const timezoneSelect = document.getElementById('timezone-select');\n\
    if (timezoneSelect) {\n\
      timezoneSelect.addEventListener('change', function() {\n\
        const utcOffset = Math.round(-new Date().getTimezoneOffset() / 60);\n\
        const offset = this.value === 'utc' ? utcOffset : 0;\n\
        renderHourHistogram(offset);\n\
        const note = document.getElementById('hour-zone-note');\n\
        if (note) {\n\
          note.textContent = this.value === 'utc'\n\
            ? 'Hours converted from your local time to UTC.'\n\
            : 'Hours as recorded in your local time zone.';\n\
        }\n\
      });\n\
    }\n";

/// The three handlers [`suggestions_html`] and [`horizon_html`] reference, kept
/// byte-for-byte free of interpolated data.
const COPY_HANDLERS: &str = "    function copyText(btn) {\n\
    function copyText(btn) {\n\
      const code = btn.previousElementSibling;\n\
      navigator.clipboard.writeText(code.textContent).then(() => {\n\
        btn.textContent = 'Copied!';\n\
        setTimeout(() => { btn.textContent = 'Copy'; }, 2000);\n\
      });\n\
    }\n\
    function copyCmdItem(idx) {\n\
      const checkbox = document.getElementById('cmd-' + idx);\n\
      if (!checkbox) { return; }\n\
      navigator.clipboard.writeText(checkbox.dataset.text).then(() => {\n\
        const btn = checkbox.nextElementSibling.querySelector('.copy-btn');\n\
        if (btn) {\n\
          btn.textContent = 'Copied!';\n\
          setTimeout(() => { btn.textContent = 'Copy'; }, 2000);\n\
        }\n\
      });\n\
    }\n\
    function copyAllCheckedClaudeMd() {\n\
      const texts = [];\n\
      document.querySelectorAll('.cmd-checkbox:checked').forEach(cb => {\n\
        if (cb.dataset.text) { texts.push(cb.dataset.text); }\n\
      });\n\
      const btn = document.querySelector('.copy-all-btn');\n\
      if (!btn) { return; }\n\
      navigator.clipboard.writeText(texts.join('\\n')).then(() => {\n\
        btn.textContent = 'Copied ' + texts.length + ' items!';\n\
        btn.classList.add('copied');\n\
        setTimeout(() => {\n\
          btn.textContent = 'Copy All Checked';\n\
          btn.classList.remove('copied');\n\
        }, 2000);\n\
      });\n\
    }\n\
";

fn narrative_heading(section: &str) -> (String, String) {
    match NARRATIVE_HEADINGS
        .iter()
        .find(|(name, _, _)| section_matches(section, name))
    {
        Some((_, id, heading)) => ((*id).to_owned(), (*heading).to_owned()),
        None => (format!("section-{}", slug(section)), section.to_owned()),
    }
}

/// Whether a caller's label names `section`. Legacy names each section by its
/// report title (`"At a Glance"`, `"Project Areas"`), while the generation
/// pipeline labels the same sections by their wire key (`insights_narrative`'s
/// `PARALLEL_SECTIONS`: `"at_a_glance"`, `"what_works"`), so both spellings
/// resolve to the same card.
fn section_matches(label: &str, section: &str) -> bool {
    canonical_section(label) == canonical_section(section)
}

/// The wire keys whose spelling differs from the report title it renders.
/// `insights_narrative::PARALLEL_SECTIONS` names a section by its
/// `INSIGHT_SECTIONS` key, and three of those keys never resemble their title.
const SECTION_ALIASES: &[(&str, &str)] = &[
    ("what_works", "Impressive Things You Did"),
    ("friction_analysis", "Where Things Go Wrong"),
    ("suggestions", "Features to Try"),
];

/// `label` through [`SECTION_ALIASES`], then normalized: `what_works`,
/// `What_Works` and `Impressive Things You Did` all land on the same section.
fn canonical_section(label: &str) -> String {
    let normalized = normalized_section(label);
    SECTION_ALIASES
        .iter()
        .find(|(key, _)| normalized_section(key) == normalized)
        .map(|(_, title)| normalized_section(title))
        .unwrap_or(normalized)
}

/// Case-folded, separator-folded form of a section label: `at_a_glance`,
/// `At-A-Glance` and `At a Glance` all normalize to `at a glance`.
fn normalized_section(label: &str) -> String {
    label
        .chars()
        .map(|character| match character {
            '_' | '-' => ' ',
            other => other.to_ascii_lowercase(),
        })
        .collect::<String>()
        .split_whitespace()
        .collect::<Vec<_>>()
        .join(" ")
}

/// Legacy's `markdownToHtml` (`insights.ts:1953-1966`): escape first, then
/// `**bold**`, then `- ` bullets and single newlines. Escaping before the
/// markup pass is what keeps a body from injecting HTML.
fn markdown_to_html(body: &str) -> String {
    if body.is_empty() {
        return String::new();
    }
    body.split("\n\n")
        .map(|paragraph| {
            let escaped = escape_html(paragraph);
            let bold = bold_html(&escaped);
            let bullet_body = bold
                .split('\n')
                .map(|line| match line.strip_prefix("- ") {
                    Some(rest) => format!("• {rest}"),
                    None => line.to_owned(),
                })
                .collect::<Vec<_>>()
                .join("<br>");
            format!("<p>{bullet_body}</p>")
        })
        .collect::<Vec<_>>()
        .join("\n")
}

/// `escapeHtmlWithBold` (`insights.ts:1800-1804`): the escape pass first, then
/// the same `**bold**` pass [`markdown_to_html`] runs.
fn escape_html_with_bold(text: &str) -> String {
    bold_html(&escape_html(text))
}

/// `**bold**` to `<strong>` on already-escaped text (`escapeHtmlWithBold`,
/// `insights.ts:1800-1804`, and `markdownToHtml`'s own pass). An unmatched
/// pair stays literal; an empty `****` does too, as legacy's `.+?` requires a
/// character between the markers.
fn bold_html(escaped: &str) -> String {
    let mut html = String::with_capacity(escaped.len());
    let mut rest = escaped;
    while let Some(start) = rest.find("**") {
        html.push_str(&rest[..start]);
        let after = &rest[start + 2..];
        match after.find("**") {
            Some(end) if end > 0 => {
                html.push_str("<strong>");
                html.push_str(&after[..end]);
                html.push_str("</strong>");
                rest = &after[end + 2..];
            }
            Some(_) => {
                html.push_str("****");
                rest = &after[2..];
            }
            None => {
                html.push_str("**");
                rest = after;
            }
        }
    }
    html.push_str(rest);
    html
}

/// Anchor ids for custom section names, matching legacy's lowercase-hyphen
/// convention (`section-features`, `section-work`).
fn slug(text: &str) -> String {
    let mut slug = String::with_capacity(text.len());
    for character in text.chars() {
        if character.is_ascii_alphanumeric() {
            slug.push(character.to_ascii_lowercase());
        } else if !slug.is_empty() && !slug.ends_with('-') {
            slug.push('-');
        }
    }
    slug.trim_end_matches('-').to_owned()
}

/// The [`NARRATIVE_SECTIONS`] names the caller did not supply with body text.
fn missing_narratives(narratives: &[NarrativeSection<'_>]) -> Vec<&'static str> {
    NARRATIVE_SECTIONS
        .iter()
        .copied()
        .filter(|section| {
            !narratives.iter().any(|narrative| {
                section_matches(narrative.section, section) && !narrative.body.trim().is_empty()
            })
        })
        .collect()
}

/// What this run did not generate: the page names the missing pieces instead
/// of pretending the aggregate is the whole report.
///
/// `facets_missing` says whether the caller had no [`FacetCounts`]; `missing`
/// is the narrative sections still absent, so a partial report names only
/// what is actually not there. Every aggregate chart — including the
/// response-time, time-of-day and tool-error cards — is drawn from
/// [`AggregatedData`] and is therefore always present, so only the facet
/// rollup and the model's own sections can be missing.
fn not_generated_html(data: &AggregatedData, facets_missing: bool, missing: &[&str]) -> String {
    if !facets_missing && missing.is_empty() {
        return String::new();
    }
    let facets = "facet extraction (goal categories, outcomes, satisfaction, friction)";
    let sections_missing = "the narrative sections listed below";
    let subject = match (facets_missing, missing.is_empty()) {
        (true, false) => format!("{facets} and {sections_missing}"),
        (true, true) => facets.to_owned(),
        (false, false) => sections_missing.to_owned(),
        (false, true) => return String::new(),
    };
    let facet_note = if facets_missing && data.facets.sessions_with_facets > 0 {
        format!(
            " Counts from {} cached facet file(s) are included in the prompt data, but no facet \
             extraction ran in this build.",
            data.facets.sessions_with_facets
        )
    } else {
        String::new()
    };
    let sections = if missing.is_empty() {
        String::new()
    } else {
        let items = missing
            .iter()
            .map(|section| format!("<li>{}</li>", escape_html(section)))
            .collect::<Vec<_>>()
            .join("\n");
        format!("<ul class=\"sections\">\n{items}\n</ul>\n")
    };
    format!(
        "<h2 id=\"section-not-generated\">Not generated in this build</h2>\n\
         <div class=\"chart-card\">\n\
         <p class=\"note\">This run did not produce {subject}. Every chart above is drawn from \
         the local aggregate, so only these parts are absent rather than empty.{facet_note}</p>\n\
         {sections}</div>"
    )
}

/// Escape the five HTML-significant characters. Legacy relies on `escapeHtml`
/// (`insights.ts:286`), which is `escapeXmlAttr` (`src/utils/xml.ts:15`) — so
/// the single quote becomes `&apos;`, not the more common `&#39;`. Project
/// names, tool names and summaries are all user-controlled, so every
/// interpolated string goes through here.
fn escape_html(text: &str) -> String {
    let text = crate::error_log::sanitize_terminal_text(text);
    let mut escaped = String::with_capacity(text.len());
    for character in text.chars() {
        match character {
            '&' => escaped.push_str("&amp;"),
            '<' => escaped.push_str("&lt;"),
            '>' => escaped.push_str("&gt;"),
            '"' => escaped.push_str("&quot;"),
            '\'' => escaped.push_str("&apos;"),
            _ => escaped.push(character),
        }
    }
    escaped
}























































































































































































































































































































































































































































































































































































































































































































































































































































































































































































































































































































































































































































































































 
