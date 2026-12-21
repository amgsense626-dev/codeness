#![cfg(test)]
#![allow(dead_code)]

// Tests supply explicit ToolSpec values and exercise the production executor
// and SDK progress throttle. Unexpected classification calls fail immediately.
mod tools {
    #[derive(Clone, Debug)]
    pub struct ToolCall {
        pub id: String,
        pub name: String,
        pub input: serde_json::Value,
    }

    // Match the existing production ToolResult fields so payload tests cannot
    // silently omit structured content, wire error flags or caller data.
    #[derive(Clone, Debug, PartialEq)]
    pub struct ToolResult {
        pub id: String,
        pub content: String,
        pub is_error: bool,
        pub error_flag: Option<bool>,
        pub content_blocks: Option<Vec<serde_json::Value>>,
        pub data: Option<serde_json::Value>,
    }

    impl ToolResult {
        pub fn success(id: impl Into<String>, content: impl Into<String>) -> Self {
            Self {
                id: id.into(),
                content: content.into(),
                is_error: false,
                error_flag: None,
                content_blocks: None,
                data: None,
            }
        }

        pub fn failure(id: impl Into<String>, error: impl std::fmt::Display) -> Self {
            Self {
                id: id.into(),
                content: format!("{error:#}"),
                is_error: true,
                error_flag: Some(true),
                content_blocks: None,
                data: None,
            }
        }
    }

    pub fn is_concurrency_safe_call(_: &str, _: &serde_json::Value) -> bool {
        panic!("queue tests must supply explicit ToolSpec values")
    }

    // Import compatibility for the source-only candidate. Classification is
    // not under test: explicit ToolSpec values must bypass this, not a fake allowlist.
    pub fn is_parallel_batchable(_: &str) -> bool {
        panic!("tool classification is outside this harness; tests must supply explicit ToolSpec values")
    }
}

#[path = "../../rust/tty/progress_throttle.rs"]
mod progress_throttle;

mod tty {
    pub use crate::progress_throttle::ProgressThrottle as ToolProgressState;
}

mod output {
    pub struct ToolProgressFrame {
        pub tool_use_id: String,
        pub tool_name: String,
        pub parent_tool_use_id: Option<String>,
        pub elapsed_time_seconds: f64,
        pub task_id: Option<String>,
        pub mcp: Option<serde_json::Value>,
    }
}

mod tool_loop {
    pub fn unknown_tool_message(name: &str) -> String {
        format!("<tool_use_error>No such tool available: {name}</tool_use_error>")
    }
}

mod permissions {
    pub const REJECT_MESSAGE: &str = "synthetic rejection";

    pub fn with_memory_correction_hint(message: &str, _: bool, _: bool) -> String {
        message.to_owned()
    }
}

#[path = "../../rust/streaming_tool_executor.rs"]
mod streaming_tool_executor;
