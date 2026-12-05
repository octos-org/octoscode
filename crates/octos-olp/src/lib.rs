//! OctoLoop (OLP) orchestration crate: CLI tools, OLP-MCP stdio server,
//! observation-only runtime watch, and OS-exclusive outer-duty lock.

pub mod cmd;
pub mod olp_mcp;
#[cfg(any(target_os = "linux", target_os = "macos"))]
pub mod outer_duty;
