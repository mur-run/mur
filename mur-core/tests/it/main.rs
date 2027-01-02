//! All `mur-core` integration tests, compiled into ONE test binary (#2884).
//!
//! Each file under `tests/` used to be its own binary; every one re-linked
//! `mur-core` + LanceDB, which dominated macOS CI time (#2767). Now every file
//! is a module here, so a test's full name is `<file>::<test>` — filter with
//! `cargo nextest run -p mur-core --test it -E 'test(/^agent_send::/)'`.
//!
//! Tests that touch process-global state (env vars, cwd) rely on nextest's
//! process-per-test isolation; plain `cargo test` runs them as threads of one
//! process. Add a new test file as `tests/it/<name>.rs` plus a `mod` line below.

mod agent_admin_lib;
mod agent_card_ephemeral;
mod agent_cli_plain;
mod agent_companion_init;
mod agent_companion_reinit;
mod agent_create;
mod agent_create_identity;
mod agent_export;
mod agent_export_gui_nsservices;
mod agent_export_gui_url_scheme;
mod agent_export_macos;
mod agent_install_service;
mod agent_lifecycle;
mod agent_list_status;
mod agent_mcp;
mod agent_mcp_add_probe;
mod agent_muragent_install_roundtrip;
mod agent_perm;
mod agent_prompt;
mod agent_rekey_cli;
mod agent_rename;
mod agent_send;
mod agent_skill;
mod agent_start_without_symlink;
mod agent_stats;
mod agent_status_refusal;
mod agent_turn_undo;
mod ask_truncated;
mod at_mention_docs;
mod at_mention_send;
mod browser_hot_reload_writeback;
mod browser_live_f1;
mod c2_setup_flow;
mod c2_telegram_bridge_doctor;
mod card_accept_promotes;
mod card_cai_import;
mod card_canonical_signature;
mod card_cli_dispatch;
mod card_inbox_quarantine;
mod card_malicious_description_blocks;
mod card_png_import_v2;
mod card_png_import_v3;
mod card_schema_roundtrip;
mod channel_cross_surface;
mod channel_import;
mod character_card_round_trip;
mod cli_channel_persist;
mod cli_conversations;
mod cli_doctor_mur_home;
mod cli_fleet;
mod cli_nudge;
mod cmd_agent_idle;
mod cmd_agent_schedule;
mod cmd_hooks_show;
mod cmd_model;
mod common;
mod companion_first_memory_to_card;
mod companion_init_5step;
mod companion_preview_first_memory;
mod config_migration;
mod connector_add_stub;
mod credit_synthesises_from_evolution_log;
mod credit_view_aggregates_peers;
mod cross_agent_e2e;
mod discovery_ollama;
mod discovery_omlx;
mod discovery_run_all;
mod doctor_bridges_section;
mod embedding_key_hint;
mod embedding_openai_url;
mod fleet_sync_flow;
mod fleet_vs_send_throwaway_home;
mod gate_golden;
mod gate_golden_set;
mod gate_integration;
mod hook_e2e_m4;
mod hook_inbox_integration;
mod hook_integration;
mod hook_stats_integration;
mod init_probe_writeback;
mod intent_canonicaliser_e2e;
mod intent_inject_lookup;
mod lance_export;
mod model_cli;
mod murmur_first_run;
mod obsidian_e2e;
mod ollama_live_smoke;
mod profile_legacy_load;
mod propagate_pull_only;
mod pty_consent_in_script;
mod pty_linux_agent_e2e;
#[cfg(unix)]
mod pty_session;
mod qdrant_smoke;
mod release_packaging;
mod retrieve_unified;
mod reviewer_eval;
mod rollback_pin_repro;
mod route_fixtures;
mod route_heuristic;
mod route_ledger;
mod route_pipeline;
mod route_router;
mod server_agents_routes;
mod session_start_integration;
mod skill_consolidate_jaccard;
mod skill_dedup_vec;
mod skill_doctor_fix_apply;
mod skill_evolve_e2e;
mod skill_generate_e2e;
mod skill_install_agent_local_legacy;
mod skill_install_agent_wire;
mod skill_install_recursive_e2e;
mod skill_publish_seal;
mod skill_recombine;
mod skill_reindex_vec;
mod skill_resolve_inject;
mod skill_resolve_unit;
mod skill_suggest_e2e;
mod skill_sweep_idempotent;
mod update_integration;
mod verify_c3_cookbook;
mod versioned_agent;
#[cfg(unix)]
mod workflow_run_terminal;
mod workflow_sync_quiet;
mod yaml_edit;
