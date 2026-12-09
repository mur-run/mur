//! The model and effort one turn runs with when its caller's session chose
//! them, instead of the agent's own.
//!
//! Several murmur windows talk to one runtime. `/model` in one window must
//! not change the others, so a window's choice is not runner state: the
//! `message/send` handler looks the window's session up
//! ([`crate::protocol::methods::session_overrides`]) and binds the result to
//! THIS turn's future here. Bound like `consult_scope`, so two overlapping
//! turns on one runner each see their own. Every LLM call of a turn runs
//! inside that future (none crosses a `tokio::spawn`), so all of them see it.

use std::future::Future;
use std::sync::Arc;

use crate::llm::LlmClient;

/// What a session overrode. Either half may be absent: a window that only
/// ran `/effort` keeps the agent's model.
#[derive(Clone, Default)]
pub struct TurnOverride {
    pub client: Option<Arc<dyn LlmClient>>,
    pub effort: Option<mur_common::llm::Effort>,
}

// `TaskSpec` derives `Debug`; the client is a trait object, so name it.
impl std::fmt::Debug for TurnOverride {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("TurnOverride")
            .field(
                "model",
                &self.client.as_ref().map(|c| c.model_name().to_string()),
            )
            .field("effort", &self.effort)
            .finish()
    }
}

tokio::task_local! {
    static CURRENT: Option<TurnOverride>;
}

/// Run `fut` with `ov` as the current turn's override.
pub(crate) async fn scope<F: Future>(ov: Option<TurnOverride>, fut: F) -> F::Output {
    CURRENT.scope(ov, fut).await
}

/// The client this turn's session chose, if any.
pub(crate) fn client() -> Option<Arc<dyn LlmClient>> {
    CURRENT
        .try_with(|o| o.as_ref().and_then(|o| o.client.clone()))
        .ok()
        .flatten()
}

/// The effort this turn's session chose, if any.
pub(crate) fn effort() -> Option<mur_common::llm::Effort> {
    CURRENT
        .try_with(|o| o.as_ref().and_then(|o| o.effort))
        .ok()
        .flatten()
}

#[cfg(test)]
mod tests {
    use super::*;
    use mur_common::llm::Effort;

    #[tokio::test]
    async fn outside_a_scope_nothing_is_overridden() {
        assert!(client().is_none());
        assert_eq!(effort(), None);
    }

    #[tokio::test]
    async fn two_concurrent_turns_each_see_their_own_effort() {
        let a = scope(
            Some(TurnOverride {
                client: None,
                effort: Some(Effort::Low),
            }),
            async {
                tokio::task::yield_now().await;
                effort()
            },
        );
        let b = scope(
            Some(TurnOverride {
                client: None,
                effort: Some(Effort::Xhigh),
            }),
            async {
                tokio::task::yield_now().await;
                effort()
            },
        );
        let (a, b) = tokio::join!(a, b);
        assert_eq!(a, Some(Effort::Low));
        assert_eq!(b, Some(Effort::Xhigh));
    }
}
