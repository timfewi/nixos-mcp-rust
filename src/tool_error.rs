//! Typed tool failures, rendered as plain text at the MCP boundary.

use std::fmt;

pub type ToolResult = Result<String, ToolError>;

#[derive(Debug)]
pub struct ToolError {
    code: &'static str,
    message: String,
}

impl fmt::Display for ToolError {
    fn fmt(&self, out: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(out, "Error ({}): {}", self.code, self.message)
    }
}

impl std::error::Error for ToolError {}

pub fn error(message: impl fmt::Display, code: &'static str) -> ToolError {
    ToolError { code, message: message.to_string() }
}

pub fn err(message: impl fmt::Display) -> ToolError {
    error(message, "ERROR")
}
