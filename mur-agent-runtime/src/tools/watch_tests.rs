use super::*;
use crate::watch::World;

/// Co-watching that is ready, or not for the given reason.
struct Ready(Result<(), String>);

#[async_trait::async_trait]
impl World for Ready {
    async fn check(&self) -> Result<(), String> {
        self.0.clone()
    }
    async fn frame(&self) -> Result<Option<Vec<u8>>, String> {
        Ok(None)
    }
    async fn describe(&self, _: Vec<u8>) -> Result<String, String> {
        Err("unused".into())
    }
    async fn busy(&self, _: &str) -> bool {
        false
    }
    async fn say(&self, _: &str, _: &str) -> Result<(), String> {
        Ok(())
    }
}

fn watch(ready: Result<(), String>) -> Arc<CoWatch> {
    Arc::new(CoWatch::new(Arc::new(Ready(ready))))
}

async fn start_in(
    watch: &Arc<CoWatch>,
    channel: Option<&str>,
    input: serde_json::Value,
) -> Result<ToolOutput, ToolError> {
    let tool = WatchStart(watch.clone());
    crate::task_runner::origin_channel::scope(channel.map(String::from), tool.execute(input)).await
}

#[tokio::test]
async fn start_uses_the_default_interval_and_mute_silences_it() {
    let w = watch(Ok(()));
    start_in(&w, Some("chat"), serde_json::json!({}))
        .await
        .unwrap();
    let on = w.state.status();
    assert!(on.active && !on.muted);
    assert_eq!(on.interval_secs, Some(150));

    WatchMute(w.clone())
        .execute(serde_json::json!({}))
        .await
        .unwrap();
    assert!(w.state.status().muted);
}

#[tokio::test]
async fn without_a_conversation_nothing_starts() {
    let w = watch(Ok(()));
    let err = start_in(&w, None, serde_json::json!({})).await.unwrap_err();
    assert!(err.to_string().contains("conversation"), "{err}");
    assert!(!w.state.status().active);
}

#[tokio::test]
async fn a_failed_check_is_reported_and_nothing_starts() {
    let w = watch(Err("VLC is not running".into()));
    let err = start_in(&w, Some("chat"), serde_json::json!({}))
        .await
        .unwrap_err();
    assert!(err.to_string().contains("VLC is not running"), "{err}");
    assert!(!w.state.status().active);
}

#[test]
fn only_quieting_and_reading_skip_approval() {
    use crate::task_runner::effective_tool_policy;
    use mur_common::agent::ToolPolicy;
    for name in [WATCH_STOP, WATCH_MUTE, WATCH_STATUS] {
        assert_eq!(effective_tool_policy(&[], name), ToolPolicy::Allow);
    }
    assert_eq!(effective_tool_policy(&[], WATCH_START), ToolPolicy::Ask);
}

#[test]
fn without_the_grant_only_start_is_offered() {
    let names = |granted| -> Vec<String> {
        tools(&watch(Ok(())), granted)
            .iter()
            .map(|t| t.name().to_owned())
            .collect()
    };
    assert_eq!(names(false), [WATCH_START]);
    assert_eq!(names(true).len(), 4);
}
