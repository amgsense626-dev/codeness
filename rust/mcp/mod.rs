//! MCP (Model Context Protocol) implementation.
//!
//! This module implements the Model Context Protocol for tool integration,
//! supporting multiple transports (stdio, HTTP, SSE, WebSocket) and providing
//! a unified interface for external tool servers.
//!
//! The implementation is split between focused submodules (such as
//! [`elicitation_validation`]) and [`legacy`]; this module preserves the
//! existing public import paths through its re-exports.
mod elicitation_validation;
mod legacy;

pub use elicitation_validation::*;
pub use legacy::*;
