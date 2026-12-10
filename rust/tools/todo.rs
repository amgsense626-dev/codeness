//! TodoWrite: the session task checklist.
//!
//! Behaviour mirrors `src/tools/TodoWriteTool/TodoWriteTool.ts`: the whole list
//! is replaced on every call, a fully completed list is stored as empty, and
//! the tool result is a fixed confirmation sentence with an optional
//! verification nudge.
use anyhow::{Context, Result, bail};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

/// Matches `VERIFICATION_AGENT_TYPE` in `src/tools/AgentTool/constants.ts`.
pub const VERIFICATION_AGENT_TYPE: &str = "verification";

pub const TODO_WRITE_TOOL_NAME: &str = "TodoWrite";

const RESULT_BASE: &str = "Todos have been modified successfully. Ensure that you continue to use the todo list to track your progress. Please proceed with the current tasks if applicable";

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum TodoStatus {
    Pending,
    InProgress,
    Completed,
}

impl TodoStatus {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Pending => "pending",
            Self::InProgress => "in_progress",
            Self::Completed => "completed",
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct TodoItem {
    pub content: String,
    pub status: TodoStatus,
    pub active_form: String,
}

impl TodoItem {
    fn parse(value: &Value, index: usize) -> Result<Self> {
        let map = value
            .as_object()
            .with_context(|| format!("todos[{index}] must be an object"))?;
        let content = map
            .get("content")
            .and_then(Value::as_str)
            .with_context(|| format!("todos[{index}].content must be a string"))?;
        if content.is_empty() {
            bail!("todos[{index}].content cannot be empty");
        }
        let status = match map
            .get("status")
            .and_then(Value::as_str)
            .with_context(|| format!("todos[{index}].status must be a string"))?
        {
            "pending" => TodoStatus::Pending,
            "in_progress" => TodoStatus::InProgress,
            "completed" => TodoStatus::Completed,
            other => bail!(
                "todos[{index}].status must be pending, in_progress or completed (got {other})"
            ),
        };
        let active_form = map
            .get("activeForm")
            .and_then(Value::as_str)
            .with_context(|| format!("todos[{index}].activeForm must be a string"))?;
        if active_form.is_empty() {
            bail!("todos[{index}].activeForm cannot be empty");
        }
        Ok(Self {
            content: content.to_owned(),
            status,
            active_form: active_form.to_owned(),
        })
    }

    #[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
    fn to_json(&self) -> Value {
        json!({
            "content": self.content,
            "status": self.status.as_str(),
            "activeForm": self.active_form,
        })
    }
}

/// Result of a TodoWrite call, mirroring the legacy tool's output object.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct TodoWriteOutcome {
    pub old_todos: Vec<TodoItem>,
    pub new_todos: Vec<TodoItem>,
    pub verification_nudge_needed: bool,
    /// The exact text the legacy tool returns in its `tool_result` block.
    pub message: String,
}

impl TodoWriteOutcome {
    #[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
    pub fn to_json(&self) -> Value {
        json!({
            "oldTodos": self.old_todos.iter().map(TodoItem::to_json).collect::<Vec<_>>(),
            "newTodos": self.new_todos.iter().map(TodoItem::to_json).collect::<Vec<_>>(),
            "verificationNudgeNeeded": self.verification_nudge_needed,
        })
    }
}

#[derive(Clone, Debug, Default)]
pub struct TodoStore {
    items: Vec<TodoItem>,
    /// Legacy gates the verification nudge behind the `VERIFICATION_AGENT`
    /// build feature and the `tengu_hive_evidence` remote flag. Both default
    /// off, so this defaults off too; the integration owner can turn it on once
    /// the verification agent ships.
    verification_nudge_enabled: bool,
}

impl TodoStore {
    pub fn items(&self) -> &[TodoItem] {
        &self.items
    }

    pub fn set_items(&mut self, items: Vec<TodoItem>) {
        self.items = items;
    }

    #[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
    pub fn set_verification_nudge(&mut self, enabled: bool) {
        self.verification_nudge_enabled = enabled;
    }

    /// Validate the input and apply the list replacement.
    pub fn apply(&mut self, input: &Value) -> Result<TodoWriteOutcome> {
        let map = super::workspace::Workspace::validate_input(input, &["todos"], &[])?;
        let raw = map
            .get("todos")
            .and_then(Value::as_array)
            .context("tool requires array todos")?;
        let mut todos = Vec::with_capacity(raw.len());
        for (index, value) in raw.iter().enumerate() {
            todos.push(TodoItem::parse(value, index)?);
        }
        let old_todos = std::mem::take(&mut self.items);
        let all_done = todos
            .iter()
            .all(|item| item.status == TodoStatus::Completed);
        // An empty list satisfies `every(...)` in JS, so it also clears storage.
        let stored = if all_done { Vec::new() } else { todos.clone() };
        let verification_nudge_needed = self.verification_nudge_enabled
            && all_done
            && todos.len() >= 3
            && !todos
                .iter()
                .any(|item| item.content.to_ascii_lowercase().contains("verif"));
        self.items = stored;
        let message = if verification_nudge_needed {
            format!(
                "{RESULT_BASE}\n\nNOTE: You just closed out 3+ tasks and none of them was a verification step. Before writing your final summary, spawn the verification agent (subagent_type=\"{VERIFICATION_AGENT_TYPE}\"). You cannot self-assign PARTIAL by listing caveats in your summary — only the verifier issues a verdict."
            )
        } else {
            RESULT_BASE.to_owned()
        };
        Ok(TodoWriteOutcome {
            old_todos,
            new_todos: todos,
            verification_nudge_needed,
            message,
        })
    }
}

/// Legacy's `TodoWriteTool.prompt()` output, verbatim (`PROMPT`,
/// `src/tools/TodoWriteTool/prompt.ts`, returned unchanged by `prompt()` at
/// `TodoWriteTool.ts:39-41` and put on the wire as the tool `description` by
/// `src/utils/api.ts:169-176`).
///
/// **Spliced from the capture, not retyped.** At 9,114 bytes a hand-typed port
/// cannot be trusted to stay byte-exact, so `.tmp-r50l8-splice.py` read
/// `.tmp-vim-probe/r50-l8/todowrite.txt` — the bytes `bun .tmp-r50l8-capture.ts`
/// wrote out of the running legacy module — and embedded them directly into this
/// literal. `bun` reported **9114 chars = 9114 bytes** (pure ASCII), 179 lines,
/// trailing newline, sha256
/// `a973f0bb257fc19d2a303adf8172323ac3da6dc4da051466f53af0daa18a36a0`, which
/// [`todo_write_description_is_the_legacy_prompt_verbatim`] pins as a digest — so
/// neither a silent edit nor a well-meant "clarification" of the wording survives.
///
/// ## The claim that reads like a validation rule, and is one in neither side
///
/// "Task States and Management" says *"Exactly ONE task must be in_progress at
/// any time (not less, not more)"*. It is advisory, not enforced — verified on
/// both implementations rather than assumed:
///
/// * legacy validates through `TodoListSchema` (`src/utils/todo/types.ts`), which
///   is `z.array(TodoItemSchema())` with per-item `content.min(1)`,
///   `status.enum([...])` and `activeForm.min(1)` and **no cross-item
///   constraint**; `call()` (`TodoWriteTool.ts:64-68`) only computes `allDone`.
/// * [`TodoStore::apply`] validates the same three per-item rules
///   ([`TodoItem::parse`]) and never counts `in_progress` items either.
///
/// So porting the sentence needs no executor change, and **adding enforcement
/// would be the bug** — it would refuse input legacy accepts. That direction is
/// pinned instead by
/// [`todo_write_prompt_makes_no_validation_the_executor_does_not_perform`].
///
/// ## Claims that do bind the executor — all PASS
///
/// * The three state spellings: [`TodoStatus::as_str`] emits exactly `pending` /
///   `in_progress` / `completed`, and the advertised schema `enum` is that triple
///   in that order (pinned by `definition_matches_the_legacy_schema_shape`).
/// * The item field names, including the camelCase `activeForm` — which
///   [`TodoItem::parse`] reads by that exact key.
/// * *"Always provide both forms"*: `content` and `activeForm` are both required
///   by the parser and by the advertised `required` list, so the text's promise
///   that a write must carry both is true.
/// * The result the text implies is routine (`RESULT_BASE`) and the
///   all-completed list really does clear storage (`apply`'s `stored`).
pub const TODO_WRITE_DESCRIPTION: &str = r#"Use this tool to create and manage a structured task list for your current coding session. This helps you track progress, organize complex tasks, and demonstrate thoroughness to the user.
It also helps the user understand the progress of the task and overall progress of their requests.

## When to Use This Tool
Use this tool proactively in these scenarios:

1. Complex multi-step tasks - When a task requires 3 or more distinct steps or actions
2. Non-trivial and complex tasks - Tasks that require careful planning or multiple operations
3. User explicitly requests todo list - When the user directly asks you to use the todo list
4. User provides multiple tasks - When users provide a list of things to be done (numbered or comma-separated)
5. After receiving new instructions - Immediately capture user requirements as todos
6. When you start working on a task - Mark it as in_progress BEFORE beginning work. Ideally you should only have one todo as in_progress at a time
7. After completing a task - Mark it as completed and add any new follow-up tasks discovered during implementation

## When NOT to Use This Tool

Skip using this tool when:
1. There is only a single, straightforward task
2. The task is trivial and tracking it provides no organizational benefit
3. The task can be completed in less than 3 trivial steps
4. The task is purely conversational or informational

NOTE that you should not use this tool if there is only one trivial task to do. In this case you are better off just doing the task directly.

## Examples of When to Use the Todo List

<example>
User: I want to add a dark mode toggle to the application settings. Make sure you run the tests and build when you're done!
Assistant: *Creates todo list with the following items:*
1. Creating dark mode toggle component in Settings page
2. Adding dark mode state management (context/store)
3. Implementing CSS-in-JS styles for dark theme
4. Updating existing components to support theme switching
5. Running tests and build process, addressing any failures or errors that occur
*Begins working on the first task*

<reasoning>
The assistant used the todo list because:
1. Adding dark mode is a multi-step feature requiring UI, state management, and styling changes
2. The user explicitly requested tests and build be run afterward
3. The assistant inferred that tests and build need to pass by adding "Ensure tests and build succeed" as the final task
</reasoning>
</example>

<example>
User: Help me rename the function getCwd to getCurrentWorkingDirectory across my project
Assistant: *Uses grep or search tools to locate all instances of getCwd in the codebase*
I've found 15 instances of 'getCwd' across 8 different files.
*Creates todo list with specific items for each file that needs updating*

<reasoning>
The assistant used the todo list because:
1. First, the assistant searched to understand the scope of the task
2. Upon finding multiple occurrences across different files, it determined this was a complex task with multiple steps
3. The todo list helps ensure every instance is tracked and updated systematically
4. This approach prevents missing any occurrences and maintains code consistency
</reasoning>
</example>


<example>
User: I need to implement these features for my e-commerce site: user registration, product catalog, shopping cart, and checkout flow.
Assistant: *Creates a todo list breaking down each feature into specific tasks based on the project architecture*
Let's start with user registration. This will involve creating database models, API endpoints, and frontend forms that integrate with your existing authentication system.

<reasoning>
The assistant used the todo list because:
1. The user provided multiple complex features to implement in a comma separated list
2. The todo list helps organize these large features into manageable tasks
3. This approach allows for tracking progress across the entire implementation
</reasoning>
</example>

<example>
User: Can you help optimize my React application? It's rendering slowly and has performance issues.
Assistant: *Reviews component structure, render patterns, state management, and data fetching*
After analyzing your codebase, I've identified several performance issues.
*Creates todo list with items like: 1) Implementing memoization for expensive calculations in ProductList, 2) Adding virtualization for long lists in Dashboard, 3) Optimizing image loading in Gallery component, 4) Fixing state update loops in ShoppingCart, 5) Reviewing bundle size and implementing code splitting*
Let's start by implementing memoization for the expensive calculations in your ProductList component.

<reasoning>
The assistant used the todo list because:
1. First, the assistant examined the codebase to identify specific performance issues
2. Based on this analysis, it identified multiple optimization opportunities
3. Performance optimization is a non-trivial task requiring multiple steps
4. The todo list helps methodically track improvements across different components
5. This systematic approach ensures all performance bottlenecks are addressed
</reasoning>
</example>

## Examples of When NOT to Use the Todo List

<example>
User: How do I print 'Hello World' in Python?
Assistant: In Python, you can print "Hello World" with this simple code:

python
print("Hello World")

This will output the text "Hello World" to the console when executed.

<reasoning>
The assistant did not use the todo list because this is a single, trivial task that can be completed in one step. There's no need to track multiple tasks or steps for such a straightforward request.
</reasoning>
</example>

<example>
User: What does the git status command do?
Assistant: The git status command shows the current state of your working directory and staging area. It displays which changes have been staged, which haven't, and which files aren't being tracked by Git. This is a fundamental command for understanding the current state of your repository before making commits.

<reasoning>
The assistant did not use the todo list because this is an informational request with no actual coding task to complete. The user is simply asking for an explanation, not for the assistant to perform multiple steps or tasks.
</reasoning>
</example>

<example>
User: Can you add a comment to the calculateTotal function to explain what it does?
Assistant: Sure, let me add a comment to the calculateTotal function to explain what it does.
* Uses the Edit tool to add a comment to the calculateTotal function *

<reasoning>
The assistant did not use the todo list because this is a single, straightforward task confined to one location in the code. Adding a comment doesn't require tracking multiple steps or systematic organization.
</reasoning>
</example>

<example>
User: Run npm install for me and tell me what happens.
Assistant: I'll run the npm install command for you.

*Executes: npm install*

The command completed successfully. Here's the output:
[Output of npm install command]

All dependencies have been installed according to your package.json file.

<reasoning>
The assistant did not use the todo list because this is a single command execution with immediate results. There are no multiple steps to track or organize, making the todo list unnecessary for this straightforward task.
</reasoning>
</example>

## Task States and Management

1. **Task States**: Use these states to track progress:
   - pending: Task not yet started
   - in_progress: Currently working on (limit to ONE task at a time)
   - completed: Task finished successfully

   **IMPORTANT**: Task descriptions must have two forms:
   - content: The imperative form describing what needs to be done (e.g., "Run tests", "Build the project")
   - activeForm: The present continuous form shown during execution (e.g., "Running tests", "Building the project")

2. **Task Management**:
   - Update task status in real-time as you work
   - Mark tasks complete IMMEDIATELY after finishing (don't batch completions)
   - Exactly ONE task must be in_progress at any time (not less, not more)
   - Complete current tasks before starting new ones
   - Remove tasks that are no longer relevant from the list entirely

3. **Task Completion Requirements**:
   - ONLY mark a task as completed when you have FULLY accomplished it
   - If you encounter errors, blockers, or cannot finish, keep the task as in_progress
   - When blocked, create a new task describing what needs to be resolved
   - Never mark a task as completed if:
     - Tests are failing
     - Implementation is partial
     - You encountered unresolved errors
     - You couldn't find necessary files or dependencies

4. **Task Breakdown**:
   - Create specific, actionable items
   - Break complex tasks into smaller, manageable steps
   - Use clear, descriptive task names
   - Always provide both forms:
     - content: "Fix authentication bug"
     - activeForm: "Fixing authentication bug"

When in doubt, use this tool. Being proactive with task management demonstrates attentiveness and ensures you complete all requirements successfully.
"#;

pub(crate) fn definition() -> super::ToolDefinition {
    super::ToolDefinition::new(
        TODO_WRITE_TOOL_NAME,
        // `prompt()`, not `description()`, is what reaches the wire
        // (`src/utils/api.ts:169-176`); see [`TODO_WRITE_DESCRIPTION`] for how
        // these bytes were captured and which claims were checked against
        // [`TodoStore::apply`].
        TODO_WRITE_DESCRIPTION,
        json!({
            "type": "object",
            "properties": {
                "todos": {
                    "type": "array",
                    "description": "The updated todo list",
                    "items": {
                        "type": "object",
                        "properties": {
                            "content": {"type": "string", "minLength": 1},
                            "status": {"type": "string", "enum": ["pending", "in_progress", "completed"]},
                            "activeForm": {"type": "string", "minLength": 1}
                        },
                        "required": ["content", "status", "activeForm"],
                        "additionalProperties": false
                    }
                }
            },
            "required": ["todos"],
            "additionalProperties": false
        }),
    )
    .with_function_description("Track complex or explicitly requested tasks by replacing the session's todo list. Skip this tool for a single straightforward action or a conversational reply. Give each item an imperative content and a present-continuous activeForm. Keep one item in_progress while working, mark completed work promptly, and leave unfinished work open. Remove obsolete items when updating the list.")
}






































































































































































































































































 
