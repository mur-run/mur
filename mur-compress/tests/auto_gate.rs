//! The auto-compression size gate: its default, and how a model's context
//! window lowers it.

use mur_compress::auto::DEFAULT_MIN_TOKENS;
use mur_compress::{AutoCfg, CompressConfig, CompressEngine, auto_compress};

const SMALL_WINDOW: u64 = 32_000;
const LARGE_WINDOW: u64 = 1_000_000;

#[test]
fn a_small_window_lowers_the_gate_and_a_large_one_never_raises_it() {
    let cfg = AutoCfg::default();
    assert_eq!(cfg.min_tokens_for(Some(SMALL_WINDOW)), 3_200);
    assert_eq!(cfg.min_tokens_for(Some(LARGE_WINDOW)), DEFAULT_MIN_TOKENS);
    // Unknown is not small.
    assert_eq!(cfg.min_tokens_for(None), DEFAULT_MIN_TOKENS);
    assert_eq!(cfg.min_tokens_for(Some(0)), DEFAULT_MIN_TOKENS);
}

#[test]
fn a_configured_gate_below_the_window_share_wins() {
    let cfg = AutoCfg {
        min_tokens: 1_000,
        ..AutoCfg::default()
    };
    assert_eq!(cfg.min_tokens_for(Some(SMALL_WINDOW)), 1_000);
}

/// Ordinary command output (a few thousand tokens) reaches the model whole by
/// default, and is still offloaded for a model it would crowd.
#[test]
fn mid_size_output_is_whole_by_default_but_not_on_a_small_window() {
    let dir = tempfile::tempdir().unwrap();
    let eng = CompressEngine::new(dir.path().to_path_buf(), CompressConfig::default()).unwrap();
    let items: Vec<String> = (0..300)
        .map(|i| format!("{{\"id\":{i},\"name\":\"item-{i}\",\"value\":{}}}", i * 7))
        .collect();
    let text = format!("[{}]", items.join(","));
    let cfg = AutoCfg::default();

    let whole = auto_compress(&eng, &text, None, cfg.min_tokens_for(None));
    let small_gate = cfg.min_tokens_for(Some(SMALL_WINDOW));
    assert!(whole.original_tokens > small_gate, "fixture too small");
    assert!(!whole.fired);
    assert_eq!(whole.text, text);

    assert!(auto_compress(&eng, &text, None, small_gate).fired);
}
