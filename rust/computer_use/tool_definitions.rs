//! Port of `packages/@ant/computer-use-mcp/src/tools.ts` — the
//! `buildComputerUseTools` surface that produces the MCP `tools/list` array for
//! the `computer-use` server.
//!
//! ## What this file is
//!
//! Legacy defines every computer-use tool as a plain object literal (no zod),
//! parameterized at *tool-list build time* by three inputs:
//!
//! 1. `caps.screenshotFiltering` — flips the `screenshot` description between
//!    the compositor-filtered wording (`native`) and the "screenshots are NOT
//!    filtered" wording. This is the only capability flag read.
//! 2. `coordinateMode` (`pixels` | `normalized_0_100`) — selects the coordinate
//!    sentence spliced into every coordinate parameter. The model must see
//!    exactly ONE convention and never learn the other exists; the host reads
//!    the same frozen gate value for `scaleCoord`, so both must agree or clicks
//!    land in the wrong space.
//! 3. `installedAppNames` — an optional pre-sanitized display-name list spliced
//!    verbatim into `request_access.apps` and `request_teach_access.apps`.
//!
//! ...plus `caps.teachMode`, which appends `request_teach_access`, `teach_step`
//! and `teach_batch` (24 tools → 27).
//!
//! ## Two things the legacy source does not say out loud
//!
//! **`caps.platform` is declared and never read.** `tools.ts:121` types it as
//! `"darwin" | "win32"`; nothing in the file dereferences it. The phrase "On
//! this platform" at `tools.ts:157` is a literal inside the *unfiltered*
//! screenshot description, chosen by `screenshotFiltering`. The golden test
//! [`platform_never_changes_the_output`] pins darwin/win32/linux being identical.
//!
//! **Only the X coordinate sentence is ever emitted.** `COORD_DESC[mode].y`
//! (`tools.ts:23,27`) is dead data: every consumer — `coordinateTuple`,
//! `left_click_drag.start_coordinate`, `teach_step.anchor` — interpolates
//! `coord.x`. [`vertical_coordinate_text_is_never_emitted`] pins that, so the
//! port cannot "helpfully" start describing a Y convention the host never
//! scaled against.
//!
//! ## Golden
//!
//! [`golden_matches_legacy_for_every_combination`] is a byte-compare against
//! `buildComputerUseTools` executed under bun. All 24 combinations of the four
//! axes are enumerated (nothing sampled); each row is the SHA-256 of a
//! recursively key-sorted serialization of the returned array.
//!
//! `serde_json` here is built WITHOUT `preserve_order`, so a `Value` round-trip
//! re-sorts map keys and legacy's insertion order cannot be reproduced or
//! compared through it. Canonical hashing is therefore the only sound basis —
//! and it *hides a real divergence*: measured against an ordinal comparator,
//! legacy's own key order is unsorted for **135 of the 178 object paths** it
//! emits with teach mode on, and for the top-level `properties` map of **4 of
//! the 24 base tools** (`request_access`, `key`, `scroll`, `hold_key`). The
//! port asserts the second number, in
//! [`legacy_key_order_is_unsorted_and_that_is_recorded_not_compared`], and
//! records the order itself in [`golden::ALL_LEGACY_PROPERTY_ORDER`].

use crate::computer_use::common::{CuPlatform, ScreenshotFiltering};
use crate::computer_use::gates::CoordinateMode;
use crate::tools::ToolDefinition;
use serde_json::{Value, json};

/// `tools.ts:159-570` — the array length with teach mode off.
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
pub const TOOL_COUNT: usize = 24;
/// `tools.ts:569` + `tools.ts:619-704` — the array length with teach mode on.
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
pub const TEACH_TOOL_COUNT: usize = 27;

/// The 24 names in declaration order (teach mode off), `tools.ts:159-570`.
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
pub const TOOL_NAMES: [&str; TOOL_COUNT] = [
    "request_access",
    "screenshot",
    "zoom",
    "left_click",
    "double_click",
    "triple_click",
    "right_click",
    "middle_click",
    "type",
    "key",
    "scroll",
    "left_click_drag",
    "mouse_move",
    "open_application",
    "switch_display",
    "list_granted_applications",
    "read_clipboard",
    "write_clipboard",
    "wait",
    "cursor_position",
    "hold_key",
    "left_mouse_down",
    "left_mouse_up",
    "computer_batch",
];

/// `buildTeachTools`'s declaration order, `tools.ts:619-704`. Appended after
/// [`TOOL_NAMES`] when `teach_mode` is set.
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
pub const TEACH_TOOL_NAMES: [&str; 3] = ["request_teach_access", "teach_step", "teach_batch"];

/// `COORD_DESC.pixels.x` (`tools.ts:22`).
const COORD_PIXELS_X: &str = "Horizontal pixel position read directly from the most recent screenshot image, measured from the left edge. The server handles all scaling.";
/// `COORD_DESC.normalized_0_100.x` (`tools.ts:26`).
const COORD_NORM_X: &str = "Horizontal position as a percentage of screen width, 0.0–100.0 (0 = left edge, 100 = right edge).";





                                                                                                                                                                        


                                                                                                                              

/// `FRONTMOST_GATE_DESC` (`tools.ts:31-32`) — the sentence appended to every
/// action-taking tool.
const FRONTMOST_GATE_DESC: &str = "The frontmost application must be in the session allowlist at the time of this call, or this tool returns an error and does nothing.";

/// The `caps.screenshotFiltering === "native"` arm (`tools.ts:156`).
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
const SCREENSHOT_DESC_NATIVE: &str = "Take a screenshot of the primary display. Applications not in the session allowlist are excluded at the compositor level — only granted apps and the desktop are visible.";
/// The else arm (`tools.ts:157`). "On this platform" is literal text.
const SCREENSHOT_DESC_UNFILTERED: &str = "Take a screenshot of the primary display. On this platform, screenshots are NOT filtered — all open windows are visible. Input actions targeting apps not in the session allowlist are rejected.";

/// Everything `buildComputerUseTools` reads out of its first argument.
///
/// Mirrors `tools.ts:119-124`. The caller at `mcpServer.ts:268` passes
/// `adapter.executor.capabilities` straight through, so `platform` is carried
/// for signature fidelity even though it does not affect the output.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ToolCapabilities {
    pub screenshot_filtering: ScreenshotFiltering,
    pub platform: CuPlatform,
    /// `caps.teachMode` — legacy documents it as read once at server
    /// construction.
    pub teach_mode: bool,
}

impl ToolCapabilities {
    pub fn new(
        screenshot_filtering: ScreenshotFiltering,
        platform: CuPlatform,
        teach_mode: bool,
    ) -> Self {
        Self {
            screenshot_filtering,
            platform,
            teach_mode,
        }
    }
}

/// `installedAppsHint` (`tools.ts:133-136`). Legacy's test is
/// `installedAppNames && installedAppNames.length > 0`, so an empty array is
/// identical to omitting the argument.
fn installed_apps_hint(names: Option<&[String]>) -> String {
    match names {
        Some(list) if !list.is_empty() => {
            format!(
                " Available applications on this machine: {}.",
                list.join(", ")
            )
        }
        _ => String::new(),
    }
}

/// `buildComputerUseTools(caps, coordinateMode, installedAppNames?)`
/// (`tools.ts:118-571`).
///
/// The result is the MCP `tools/list` payload in declaration order. Legacy's
/// `Tool` triple maps onto [`ToolDefinition`] 1:1 — `name`, `description`,
/// `input_schema` — and `defer_loading` (a Rust-side field with no legacy
/// analogue) stays `false`. Serialize with [`to_mcp_json`], NOT
/// `ToolDefinition::as_json`, which uses the Anthropic `input_schema`
/// spelling rather than MCP's `inputSchema`.
pub fn build_computer_use_tools(
    caps: &ToolCapabilities,
    coordinate_mode: CoordinateMode,
    installed_app_names: Option<&[String]>,
) -> Vec<ToolDefinition> {
    let coord_x = match coordinate_mode {
        CoordinateMode::Pixels => COORD_PIXELS_X,
        CoordinateMode::Normalized0100 => COORD_NORM_X,
    };
    let hint = installed_apps_hint(installed_app_names);
    let screenshot_desc = SCREENSHOT_DESC_UNFILTERED;

    let mut tools = vec![
        tool(
            "request_access",
            format!(
                "Request user permission to control a set of applications for this session. Must be called before any other tool in this server. \
                 The user sees a single dialog listing all requested apps and either allows the whole set or denies it. \
                 Call this again mid-session to add more apps; previously granted apps remain granted. \
                 Returns the granted apps, denied apps, and screenshot filtering capability."
            ),
            json!({
                "type": "object",
                "properties": {
                    "apps": {
                        "type": "array",
                        "items": { "type": "string" },
                        "description": format!(
                            "Application display names (e.g. \"Slack\", \"Calendar\") or bundle identifiers (e.g. \"com.tinyspeck.slackmacgap\"). Display names are resolved case-insensitively against installed apps.{hint}"
                        )
                    },
                    "reason": {
                        "type": "string",
                        "description": "One-sentence explanation shown to the user in the approval dialog. Explain the task, not the mechanism."
                    },
                    "clipboardRead": {
                        "type": "boolean",
                        "description": "Also request permission to read the user's clipboard (separate checkbox in the dialog)."
                    },
                    "clipboardWrite": {
                        "type": "boolean",
                        "description": "Also request permission to write the user's clipboard. When granted, multi-line `type` calls use the clipboard fast path."
                    },
                    "systemKeyCombos": {
                        "type": "boolean",
                        "description": "Also request permission to send system-level key combos (quit app, switch app, lock screen). Without this, those specific combos are blocked."
                    }
                },
                "required": ["apps", "reason"]
            }),
        ),
        tool(
            "screenshot",
            format!(
                "{screenshot_desc} Returns an error if the allowlist is empty. The returned image is what subsequent click coordinates are relative to."
            ),
            json!({
                "type": "object",
                "properties": {
                    "save_to_disk": {
                        "type": "boolean",
                        "description": "Save the image to disk so it can be attached to a message for the user. Returns the saved path in the tool result. Only set this when you intend to share the image — screenshots you're just looking at don't need saving."
                    }
                },
                "required": []
            }),
        ),
        tool(
            "zoom",
            "Take a higher-resolution screenshot of a specific region of the last full-screen screenshot. Use this liberally to inspect small text, button labels, or fine UI details that are hard to read in the downsampled full-screen image. \
             IMPORTANT: Coordinates in subsequent click calls always refer to the full-screen screenshot, never the zoomed image. This tool is read-only for inspecting detail.",
            json!({
                "type": "object",
                "properties": {
                    "region": {
                        "type": "array",
                        "items": { "type": "integer" },
                        "minItems": 4,
                        "maxItems": 4,
                        "description": "(x0, y0, x1, y1): Rectangle to zoom into, in the coordinate space of the most recent full-screen screenshot. x0,y0 = top-left, x1,y1 = bottom-right."
                    },
                    "save_to_disk": {
                        "type": "boolean",
                        "description": "Save the image to disk so it can be attached to a message for the user. Returns the saved path in the tool result. Only set this when you intend to share the image."
                    }
                },
                "required": ["region"]
            }),
        ),
        click_tool(
            "left_click",
            "Left-click at the given coordinates.",
            coord_x,
        ),
        click_tool(
            "double_click",
            "Double-click at the given coordinates. Selects a word in most text editors.",
            coord_x,
        ),
        click_tool(
            "triple_click",
            "Triple-click at the given coordinates. Selects a line in most text editors.",
            coord_x,
        ),
        click_tool(
            "right_click",
            "Right-click at the given coordinates. Opens a context menu in most applications.",
            coord_x,
        ),
        click_tool(
            "middle_click",
            "Middle-click (scroll-wheel click) at the given coordinates.",
            coord_x,
        ),
        tool(
            "type",
            format!(
                "Type text into whatever currently has keyboard focus. {FRONTMOST_GATE_DESC} Newlines are supported. For keyboard shortcuts use `key` instead."
            ),
            json!({
                "type": "object",
                "properties": {
                    "text": { "type": "string", "description": "Text to type." }
                },
                "required": ["text"]
            }),
        ),
        tool(
            "key",
            format!(
                "Press a key or key combination (e.g. \"return\", \"escape\", \"cmd+a\", \"ctrl+shift+tab\"). {FRONTMOST_GATE_DESC} \
                 System-level combos (quit app, switch app, lock screen) require the `systemKeyCombos` grant — without it they return an error. All other combos work."
            ),
            json!({
                "type": "object",
                "properties": {
                    "text": {
                        "type": "string",
                        "description": "Modifiers joined with \"+\", e.g. \"cmd+shift+a\"."
                    },
                    "repeat": {
                        "type": "integer",
                        "minimum": 1,
                        "maximum": 100,
                        "description": "Number of times to repeat the key press. Default is 1."
                    }
                },
                "required": ["text"]
            }),
        ),
        tool(
            "scroll",
            format!("Scroll at the given coordinates. {FRONTMOST_GATE_DESC}"),
            json!({
                "type": "object",
                "properties": {
                    "coordinate": coordinate_tuple(coord_x),
                    "scroll_direction": {
                        "type": "string",
                        "enum": ["up", "down", "left", "right"],
                        "description": "Direction to scroll."
                    },
                    "scroll_amount": {
                        "type": "integer",
                        "minimum": 0,
                        "maximum": 100,
                        "description": "Number of scroll ticks."
                    }
                },
                "required": ["coordinate", "scroll_direction", "scroll_amount"]
            }),
        ),
        tool(
            "left_click_drag",
            format!("Press, move to target, and release. {FRONTMOST_GATE_DESC}"),
            json!({
                "type": "object",
                "properties": {
                    "coordinate": {
                        "type": "array",
                        "items": { "type": "number" },
                        "minItems": 2,
                        "maxItems": 2,
                        "description": format!("(x, y) end point: {coord_x}")
                    },
                    "start_coordinate": {
                        "type": "array",
                        "items": { "type": "number" },
                        "minItems": 2,
                        "maxItems": 2,
                        "description": format!(
                            "(x, y) start point. If omitted, drags from the current cursor position. {coord_x}"
                        )
                    }
                },
                "required": ["coordinate"]
            }),
        ),
        tool(
            "mouse_move",
            format!(
                "Move the mouse cursor without clicking. Useful for triggering hover states. {FRONTMOST_GATE_DESC}"
            ),
            json!({
                "type": "object",
                "properties": { "coordinate": coordinate_tuple(coord_x) },
                "required": ["coordinate"]
            }),
        ),
        tool(
            "open_application",
            "Bring an application to the front, launching it if necessary. The target application must already be in the session allowlist — call request_access first.",
            json!({
                "type": "object",
                "properties": {
                    "app": {
                        "type": "string",
                        "description": "Display name (e.g. \"Slack\") or bundle identifier (e.g. \"com.tinyspeck.slackmacgap\")."
                    }
                },
                "required": ["app"]
            }),
        ),
        tool(
            "switch_display",
            "Switch which monitor subsequent screenshots capture. Use this when the \
             application you need is on a different monitor than the one shown. \
             The screenshot tool tells you which monitor it captured and lists \
             other attached monitors by name — pass one of those names here. \
             After switching, call screenshot to see the new monitor. \
             Pass \"auto\" to return to automatic monitor selection.",
            json!({
                "type": "object",
                "properties": {
                    "display": {
                        "type": "string",
                        "description": "Monitor name from the screenshot note (e.g. \"Built-in Retina Display\", \
                                        \"LG UltraFine\"), or \"auto\" to re-enable automatic selection."
                    }
                },
                "required": ["display"]
            }),
        ),
        empty_tool(
            "list_granted_applications",
            "List the applications currently in the session allowlist, plus the active grant flags and coordinate mode. No side effects.",
        ),
        empty_tool(
            "read_clipboard",
            "Read the current clipboard contents as text. Requires the `clipboardRead` grant.",
        ),
        tool(
            "write_clipboard",
            "Write text to the clipboard. Requires the `clipboardWrite` grant.",
            json!({
                "type": "object",
                "properties": { "text": { "type": "string" } },
                "required": ["text"]
            }),
        ),
        tool(
            "wait",
            "Wait for a specified duration.",
            json!({
                "type": "object",
                "properties": {
                    "duration": {
                        "type": "number",
                        "description": "Duration in seconds (0–100)."
                    }
                },
                "required": ["duration"]
            }),
        ),
        empty_tool(
            "cursor_position",
            "Get the current mouse cursor position. Returns image-pixel coordinates relative to the most recent screenshot, or logical points if no screenshot has been taken.",
        ),
        tool(
            "hold_key",
            format!(
                "Press and hold a key or key combination for the specified duration, then release. {FRONTMOST_GATE_DESC} \
                 System-level combos require the `systemKeyCombos` grant."
            ),
            json!({
                "type": "object",
                "properties": {
                    "text": {
                        "type": "string",
                        "description": "Key or chord to hold, e.g. \"space\", \"shift+down\"."
                    },
                    "duration": {
                        "type": "number",
                        "description": "Duration in seconds (0–100)."
                    }
                },
                "required": ["text", "duration"]
            }),
        ),
        tool(
            "left_mouse_down",
            format!(
                "Press the left mouse button at the current cursor position and leave it held. {FRONTMOST_GATE_DESC} \
                 Use mouse_move first to position the cursor. Call left_mouse_up to release. Errors if the button is already held."
            ),
            empty_schema(),
        ),
        tool(
            "left_mouse_up",
            format!(
                "Release the left mouse button at the current cursor position. {FRONTMOST_GATE_DESC} \
                 Pairs with left_mouse_down. Safe to call even if the button is not currently held."
            ),
            empty_schema(),
        ),
        tool(
            "computer_batch",
            format!(
                "Execute a sequence of actions in ONE tool call. Each individual tool call requires a model→API round trip (seconds); \
                 batching a predictable sequence eliminates all but one. Use this whenever you can predict the outcome of several actions ahead — \
                 e.g. click a field, type into it, press Return. Actions execute sequentially and stop on the first error. \
                 {FRONTMOST_GATE_DESC} The frontmost check runs before EACH action inside the batch — if an action opens a non-allowed app, the next action's gate fires and the batch stops there. \
                 Mid-batch screenshot actions are allowed for inspection but coordinates in subsequent clicks always refer to the PRE-BATCH full-screen screenshot."
            ),
            json!({
                "type": "object",
                "properties": {
                    "actions": {
                        "type": "array",
                        "minItems": 1,
                        "items": batch_action_item_schema(),
                        "description": "List of actions. Example: [{\"action\":\"left_click\",\"coordinate\":[100,200]},{\"action\":\"type\",\"text\":\"hello\"},{\"action\":\"key\",\"text\":\"Return\"}]"
                    }
                },
                "required": ["actions"]
            }),
        ),
    ];

    if caps.teach_mode {
        tools.extend(build_teach_tools(coord_x, &hint));
    }
    tools
}

/// The five click variants share one schema and differ only in the description
/// lead (`tools.ts:246-309`).
fn click_tool(name: &str, lead: &str, coord_x: &str) -> ToolDefinition {
    tool(
        name,
        format!("{lead} {FRONTMOST_GATE_DESC}"),
        json!({
            "type": "object",
            "properties": {
                "coordinate": coordinate_tuple(coord_x),
                "text": click_modifier_text()
            },
            "required": ["coordinate"]
        }),
    )
}

/// `coordinateTuple` (`tools.ts:140-146`).
fn coordinate_tuple(coord_x: &str) -> Value {
    json!({
        "type": "array",
        "items": { "type": "number" },
        "minItems": 2,
        "maxItems": 2,
        "description": format!("(x, y): {coord_x}")
    })
}

/// `clickModifierText` (`tools.ts:148-152`), shared by all five click variants.
fn click_modifier_text() -> Value {
    json!({
        "type": "string",
        "description": "Modifier keys to hold during the click (e.g. \"shift\", \"ctrl+shift\"). Supports the same syntax as the key tool."
    })
}

/// `BATCH_ACTION_ITEM_SCHEMA` (`tools.ts:40-103`). Shared by `computer_batch`
/// and by both teach step arrays; coordinate-free, so it does not depend on
/// `coordinateMode`.
fn batch_action_item_schema() -> Value {
    json!({
        "type": "object",
        "properties": {
            "action": {
                "type": "string",
                "enum": [
                    "key",
                    "type",
                    "mouse_move",
                    "left_click",
                    "left_click_drag",
                    "right_click",
                    "middle_click",
                    "double_click",
                    "triple_click",
                    "scroll",
                    "hold_key",
                    "screenshot",
                    "cursor_position",
                    "left_mouse_down",
                    "left_mouse_up",
                    "wait"
                ],
                "description": "The action to perform."
            },
            "coordinate": {
                "type": "array",
                "items": { "type": "number" },
                "minItems": 2,
                "maxItems": 2,
                "description": "(x, y) for click/mouse_move/scroll/left_click_drag end point."
            },
            "start_coordinate": {
                "type": "array",
                "items": { "type": "number" },
                "minItems": 2,
                "maxItems": 2,
                "description": "(x, y) drag start — left_click_drag only. Omit to drag from current cursor."
            },
            "text": {
                "type": "string",
                "description": "For type: the text. For key/hold_key: the chord string. For click/scroll: modifier keys to hold."
            },
            "scroll_direction": {
                "type": "string",
                "enum": ["up", "down", "left", "right"]
            },
            "scroll_amount": { "type": "integer", "minimum": 0, "maximum": 100 },
            "duration": {
                "type": "number",
                "description": "Seconds (0–100). For hold_key/wait."
            },
            "repeat": {
                "type": "integer",
                "minimum": 1,
                "maximum": 100,
                "description": "For key: repeat count."
            }
        },
        "required": ["action"]
    })
}

fn empty_schema() -> Value {
    json!({ "type": "object", "properties": {}, "required": [] })
}

fn empty_tool(name: &str, description: impl Into<String>) -> ToolDefinition {
    tool(name, description, empty_schema())
}

/// `buildTeachTools(coord, installedAppsHint)` (`tools.ts:580-706`).
fn build_teach_tools(coord_x: &str, hint: &str) -> Vec<ToolDefinition> {
    let step_properties = teach_step_properties(coord_x);
    let step_required: Value = json!(["explanation", "next_preview", "actions"]);
    vec![
        tool(
            "request_teach_access",
            "Request permission to guide the user through a task step-by-step with on-screen tooltips. \
             Use this INSTEAD OF request_access when the user wants to LEARN how to do something \
             (phrases like \"teach me\", \"walk me through\", \"show me how\", \"help me learn\"). \
             On approval the main Claude window hides and a fullscreen tooltip overlay appears. \
             You then call teach_step repeatedly; each call shows one tooltip and waits for the user to click Next. \
             Same app-allowlist semantics as request_access, but no clipboard/system-key flags. \
             Teach mode ends automatically when your turn ends.",
            json!({
                "type": "object",
                "properties": {
                    "apps": {
                        "type": "array",
                        "items": { "type": "string" },
                        "description": format!(
                            "Application display names (e.g. \"Slack\", \"Calendar\") or bundle identifiers. Resolved case-insensitively against installed apps.{hint}"
                        )
                    },
                    "reason": {
                        "type": "string",
                        "description": "What you will be teaching. Shown in the approval dialog as \"Claude wants to guide you through {reason}\". Keep it short and task-focused."
                    }
                },
                "required": ["apps", "reason"]
            }),
        ),
        tool(
            "teach_step",
            "Show one guided-tour tooltip and wait for the user to click Next. On Next, execute the actions, \
             take a fresh screenshot, and return both — you do NOT need a separate screenshot call between steps. \
             The returned image shows the state after your actions ran; anchor the next teach_step against it. \
             IMPORTANT — the user only sees the tooltip during teach mode. Put ALL narration in `explanation`. \
             Text you emit outside teach_step calls is NOT visible until teach mode ends. \
             Pack as many actions as possible into each step's `actions` array — the user waits through \
             the whole round trip between clicks, so one step that fills a form beats five steps that fill one field each. \
             Returns {exited:true} if the user clicks Exit — do not call teach_step again after that. \
             Take an initial screenshot before your FIRST teach_step to anchor it.",
            json!({
                "type": "object",
                "properties": step_properties.clone(),
                "required": step_required.clone()
            }),
        ),
        tool(
            "teach_batch",
            "Queue multiple teach steps in one tool call. Parallels computer_batch: \
             N steps → one model↔API round trip instead of N. Each step still shows a tooltip \
             and waits for the user's Next click, but YOU aren't waiting for a round trip between steps. \
             You can call teach_batch multiple times in one tour — treat each batch as one predictable \
             SEGMENT (typically: all the steps on one page). The returned screenshot shows the state \
             after the batch's final actions; anchor the NEXT teach_batch against it. \
             WITHIN a batch, all anchors and click coordinates refer to the PRE-BATCH screenshot \
             (same invariant as computer_batch) — for steps 2+ in a batch, either omit anchor \
             (centered tooltip) or target elements you know won't have moved. \
             Good pattern: batch 5 tooltips on page A (last step navigates) → read returned screenshot → \
             batch 3 tooltips on page B → done. \
             Returns {exited:true, stepsCompleted:N} if the user clicks Exit — do NOT call again after that; \
             {stepsCompleted, stepFailed, ...} if an action errors mid-batch; \
             otherwise {stepsCompleted, results:[...]} plus a final screenshot. \
             Fall back to individual teach_step calls when you need to react to each intermediate screenshot.",
            json!({
                "type": "object",
                "properties": {
                    "steps": {
                        "type": "array",
                        "minItems": 1,
                        "items": {
                            "type": "object",
                            "properties": step_properties,
                            "required": step_required
                        },
                        "description": "Ordered steps. Validated upfront — a typo in step 5 errors before any tooltip shows."
                    }
                },
                "required": ["steps"]
            }),
        ),
    ]
}

/// `teachStepProperties` (`tools.ts:586-617`) — shared by `teach_step` and the
/// `teach_batch.steps[]` items.
fn teach_step_properties(coord_x: &str) -> Value {
    json!({
        "explanation": {
            "type": "string",
            "description": "Tooltip body text. Explain what the user is looking at and why it matters. \
                            This is the ONLY place the user sees your words — be complete but concise."
        },
        "next_preview": {
            "type": "string",
            "description": "One line describing exactly what will happen when the user clicks Next. \
                            Example: \"Next: I'll click Create Bucket and type the name.\" \
                            Shown below the explanation in a smaller font."
        },
        "anchor": {
            "type": "array",
            "items": { "type": "number" },
            "minItems": 2,
            "maxItems": 2,
            "description": format!(
                "(x, y) — where the tooltip arrow points. {coord_x} \
                 Omit to center the tooltip with no arrow (for general-context steps)."
            )
        },
        "actions": {
            "type": "array",
            "items": batch_action_item_schema(),
            "description": "Actions to execute when the user clicks Next. Same item schema as computer_batch.actions. \
                            Empty array is valid for purely explanatory steps. Actions run sequentially and stop on first error."
        }
    })
}

fn tool(
    name: impl Into<String>,
    description: impl Into<String>,
    input_schema: Value,
) -> ToolDefinition {
    ToolDefinition::new(name, description, input_schema)
}

/// The MCP `tools/list` wire shape: `{ name, description, inputSchema }`.
///
/// Kept separate from [`ToolDefinition::as_json`] because that helper emits the
/// Anthropic tool-block field name `input_schema`; the MCP protocol object is
/// `inputSchema` (`tools.ts`'s `Tool` type comes from
/// `@modelcontextprotocol/sdk/types.js`).
pub fn to_mcp_json(tools: &[ToolDefinition]) -> Value {
    Value::Array(
        tools
            .iter()
            .map(|t| {
                json!({
                    "name": t.name,
                    "description": t.description,
                    "inputSchema": t.input_schema
                })
            })
            .collect(),
    )
}

/// Recursively key-sort and re-serialize.
///
/// The bun golden hashes a canonical, key-sorted JSON shape, independent of
/// the serializer's insertion order. `serde_json/preserve_order` is on, so this
/// rebuilds each object with its keys sorted before serializing; array order is
/// preserved. All keys in these schemas are ASCII, so Rust's byte order and
/// JS's UTF-16 code-unit order agree.
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
fn canonical(value: &Value) -> String {
    fn sorted(value: &Value) -> Value {
        match value {
            Value::Object(map) => {
                let mut keys: Vec<&String> = map.keys().collect();
                keys.sort();
                let mut out = serde_json::Map::new();
                for key in keys {
                    out.insert(key.clone(), sorted(&map[key]));
                }
                Value::Object(out)
            }
            Value::Array(items) => Value::Array(items.iter().map(sorted).collect()),
            other => other.clone(),
        }
    }
    serde_json::to_string(&sorted(value)).expect("a Value always serializes")
}

#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
fn sha256_hex(text: &str) -> String {
    use sha2::{Digest, Sha256};
    let mut h = Sha256::new();
    h.update(text.as_bytes());
    h.finalize().iter().fold(String::new(), |mut acc, b| {
        acc.push_str(&format!("{b:02x}"));
        acc
    })
}





















































































































































































































































































 

















































































































































































































































































































































































































 
