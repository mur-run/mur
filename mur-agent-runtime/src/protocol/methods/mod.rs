//! A2A method handlers.
pub mod card;
pub mod channel_consult;
pub mod channel_delegate;
pub mod effort_set;
pub mod egress_grant;
pub mod hitl_memory;
pub mod hitl_pending;
pub mod hitl_shadow;
pub mod hitl_shadow_skip;
pub mod hitl_undo;
#[cfg(test)]
mod live_task_id_tests;
pub mod memory_reload;
pub mod message_send;
pub mod model_set;
pub mod secret_set;
pub mod session_overrides;
pub mod shim;
pub mod skills;
pub mod stream_v1;
pub(crate) mod stream_v1_sink;
pub mod subscribe_v1;
pub mod tasks;
mod tasks_list;
pub mod tools;
pub mod turn;
