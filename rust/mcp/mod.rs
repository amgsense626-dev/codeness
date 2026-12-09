//! MCP (Model Context Protocol) implementation.
//!
//! This module implements the Model Context Protocol for tool integration,
//! supporting multiple transports (stdio, HTTP, SSE, WebSocket) and providing
//! a unified interface for external tool servers.
//!
//! The implementation is currently concentrated in [`legacy`]; this module
//! preserves the existing public import paths through its re-export.
mod legacy;

pub use legacy::*;
