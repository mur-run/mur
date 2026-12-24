//! A2A server + MCP client protocol surface.
pub mod a2a_server;
pub mod heartbeat;
pub mod http_mcp_client;
pub mod mcp_client;
pub mod mcp_sse;
pub mod methods;
pub mod peer_dial;
pub mod task_submitters;
pub mod turn_queued;
pub mod v1_parts;
pub mod v1_task;
