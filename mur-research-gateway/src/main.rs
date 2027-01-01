// mur-research-gateway/src/main.rs
use tracing_subscriber::EnvFilter;

mod audit;
mod browser;
mod charset;
mod config;
mod fetcher;
mod jsonrpc;
mod mem_cap;
mod net_guard;
mod server;
mod tags;
mod thin;
mod tools;

#[global_allocator]
static ALLOC: mem_cap::CappedAlloc = mem_cap::CappedAlloc;

fn main() {
    // Before the runtime, the logs and the config: the reader needs none of it.
    if std::env::args().nth(1).as_deref() == Some(fetcher::pdf::READ_PDF_FLAG) {
        fetcher::pdf::reader_main();
    }
    serve();
}

#[tokio::main]
async fn serve() {
    tracing_subscriber::fmt()
        .with_env_filter(
            EnvFilter::try_from_default_env().unwrap_or_else(|_| EnvFilter::new("warn")),
        )
        .with_writer(std::io::stderr) // logs to stderr so stdout stays clean for JSON-RPC
        .init();

    tracing::info!("mur-research-gateway starting");

    // First: closes the inherited key fd before any browser can be spawned.
    config::prime_handed_keys();

    // Config (env + ~/.mur/config.yaml's research_gateway: block) is loaded
    // ONCE here, inside McpServer::new — see config.rs. Preflight below reads
    // it back via `browser_cfg()` rather than loading its own copy, so
    // startup logging always reflects the exact config the server will use.
    let mut server = server::McpServer::new();

    // Preflight the browser toolchain once at startup so a missing/stale
    // agent-browser or absent Lightpanda is surfaced explicitly (never
    // silently) — degrade to tier 1 only, not "as if Full" (spec §5).
    match browser::preflight(server.browser_cfg()) {
        browser::Preflight::Full => {
            let engine_desc = match server.browser_cfg().render_engine {
                browser::RenderEngine::Obscura => "full — obscura render engine available",
                browser::RenderEngine::Lightpanda => {
                    "full — native lightpanda render engine available"
                }
                browser::RenderEngine::AgentBrowser => {
                    "full — tiers 2/3 (lightpanda/chrome) available"
                }
            };
            tracing::info!("browser preflight: {}", engine_desc)
        }
        other => tracing::warn!(
            "browser preflight degraded: {:?} — render/search fall back to tier 1 only",
            other
        ),
    }

    while let Some(request) = jsonrpc::read_request() {
        // JSON-RPC notifications (no `id`, e.g. `notifications/initialized`) must
        // NOT receive a response. Compute this before `request` is moved into handle.
        let is_notification = request.id.is_none() && request.method.starts_with("notifications/");
        let response = server.handle(request).await;
        if !is_notification {
            jsonrpc::write_response(&response);
        }
    }

    tracing::info!("mur-research-gateway shutting down");
}
