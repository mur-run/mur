//! How many tokens of stored history a model gets (#1200, #3372).
//!
//! A registry entry that names its `context_window` gets a share of it. Most
//! entries name none, and a guess that is too high fails the turn, so the
//! larger default is only for models known to be hosted with a large window.

use std::path::Path;

use mur_common::model::ModelEntry;

/// Share of the model's context window that stored history may occupy: the
/// window also has to hold the system prompt, injected skills, the tool
/// inventory, this turn's tool traffic and the reply, so history gets a quarter.
const CONV_BUDGET_DIVISOR: u64 = 4;

/// Budget when nothing is known about the model, or it runs on this machine.
/// Sized for the smallest window still in common use (32k) under the same
/// quarter share.
pub(crate) const DEFAULT_CONV_BUDGET_TOKENS: u64 = 8_000;

/// The most history a model gets when its entry names no window. Every stored
/// token is sent again on each call, so the quarter share of a 1M window is
/// not taken without being asked for; `context_window:` on the entry does that.
pub(crate) const HOSTED_CONV_BUDGET_TOKENS: u64 = 32_000;

/// Providers that serve only hosted models with a window of at least
/// `HOSTED_CONV_BUDGET_TOKENS * CONV_BUDGET_DIVISOR`. `openai` is not one: it
/// is a wire protocol, and a small server on the local network speaks it too.
const LARGE_WINDOW_PROVIDERS: &[&str] = &["anthropic", "claude", "codex"];

/// The history budget for `entry`.
pub(crate) fn history_budget(entry: &ModelEntry, mur_home: &Path) -> u64 {
    budget(entry, || {
        crate::llm::max_tokens::listed_context(entry, mur_home)
    })
}

fn budget(entry: &ModelEntry, listed_context: impl FnOnce() -> Option<u64>) -> u64 {
    let share = |window: u64| (window / CONV_BUDGET_DIVISOR).max(1);
    if let Some(window) = entry.context_window.filter(|w| *w > 0) {
        return share(window);
    }
    // Before the catalog: it lists the model, not the window the local server
    // was started with.
    if entry.runs_on_this_machine() {
        return DEFAULT_CONV_BUDGET_TOKENS;
    }
    if let Some(window) = listed_context() {
        return share(window).min(HOSTED_CONV_BUDGET_TOKENS);
    }
    if LARGE_WINDOW_PROVIDERS.contains(&entry.provider.as_str()) {
        HOSTED_CONV_BUDGET_TOKENS
    } else {
        DEFAULT_CONV_BUDGET_TOKENS
    }
}

/// The budget for a fallback chain, primary first. A primary that names its
/// window keeps its share. Otherwise the budget is a guess, and it must not be
/// one that the next model in the chain cannot take.
pub(crate) fn chain_budget(chain: &[&ModelEntry], mur_home: &Path) -> Option<u64> {
    let primary = chain.first()?;
    if primary.context_window.is_some_and(|w| w > 0) {
        return Some(history_budget(primary, mur_home));
    }
    chain.iter().map(|e| history_budget(e, mur_home)).min()
}

#[cfg(test)]
mod tests {
    use super::*;
    use mur_common::model::BillingMode;

    fn entry(provider: &str, context_window: Option<u64>) -> ModelEntry {
        ModelEntry {
            provider: provider.into(),
            model: "m".into(),
            context_window,
            ..Default::default()
        }
    }

    #[test]
    fn a_recorded_window_gives_a_quarter_of_it() {
        let listed = || Some(1_000_000);
        assert_eq!(budget(&entry("claude", Some(200_000)), listed), 50_000);
        assert_eq!(budget(&entry("ollama", Some(8_192)), listed), 2_048);
        assert_eq!(
            budget(&entry("claude", Some(0)), || None),
            HOSTED_CONV_BUDGET_TOKENS,
            "a zero is a typo, not a window"
        );
    }

    #[test]
    fn a_hosted_model_without_a_window_gets_the_larger_default() {
        for p in LARGE_WINDOW_PROVIDERS {
            assert_eq!(budget(&entry(p, None), || None), HOSTED_CONV_BUDGET_TOKENS);
        }
        let openai = entry("openai", None);
        assert_eq!(
            budget(&openai, || Some(1_000_000)),
            HOSTED_CONV_BUDGET_TOKENS
        );
    }

    #[test]
    fn a_small_listed_window_is_believed() {
        assert_eq!(budget(&entry("openai", None), || Some(16_000)), 4_000);
    }

    #[test]
    fn a_local_or_unknown_model_keeps_the_small_default() {
        let mlx = ModelEntry {
            billing: Some(BillingMode::Local),
            ..entry("openai", None)
        };
        for e in [&mlx, &entry("ollama", None)] {
            assert_eq!(
                budget(e, || Some(1_000_000)),
                DEFAULT_CONV_BUDGET_TOKENS,
                "the catalog does not know how a local server was started"
            );
        }
        assert_eq!(
            budget(&entry("openai", None), || None),
            DEFAULT_CONV_BUDGET_TOKENS,
            "an unlisted model behind the openai protocol may be any size"
        );
    }

    #[test]
    fn a_guessed_budget_fits_every_model_in_the_chain() {
        let home = tempfile::tempdir().unwrap();
        let of = |chain: &[&ModelEntry]| chain_budget(chain, home.path());
        let (hosted, local) = (entry("claude", None), entry("ollama", None));
        let known = entry("claude", Some(1_000_000));
        assert_eq!(of(&[]), None);
        assert_eq!(of(&[&hosted, &known]), Some(HOSTED_CONV_BUDGET_TOKENS));
        assert_eq!(of(&[&hosted, &local]), Some(DEFAULT_CONV_BUDGET_TOKENS));
        assert_eq!(of(&[&known, &local]), Some(250_000));
    }
}
