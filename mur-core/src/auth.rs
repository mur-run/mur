#![allow(dead_code)]
//! Device code authentication flow for mur community features.

use anyhow::{Context, Result};
use serde::{Deserialize, Serialize};
use std::fs;
use std::path::PathBuf;

/// Stored authentication tokens.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct AuthTokens {
    pub access_token: String,
    pub refresh_token: String,
    pub token_type: String,
    pub expires_in: u64,
    #[serde(default)]
    pub user_id: Option<String>,
}

impl AuthTokens {
    /// The signed-in user. A login saved before `user_id` was stored still
    /// names the user in its access token.
    ///
    /// The token's signature is not checked: use this to tell one's own data
    /// from a teammate's, never to grant access.
    pub fn account_id(&self) -> Option<String> {
        use base64::Engine;
        if let Some(id) = self.user_id.as_ref().filter(|id| !id.is_empty()) {
            return Some(id.clone());
        }
        let payload = self.access_token.split('.').nth(1)?;
        let json = base64::engine::general_purpose::URL_SAFE_NO_PAD
            .decode(payload)
            .ok()?;
        let claims: serde_json::Value = serde_json::from_slice(&json).ok()?;
        claims["user_id"].as_str().map(str::to_string)
    }
}

/// Response from POST /api/v1/core/auth/device/code
#[derive(Debug, Deserialize)]
pub struct DeviceCodeResponse {
    pub device_code: String,
    pub user_code: String,
    pub verification_uri: String,
    pub expires_in: u64,
    pub interval: u64,
}

/// Response from POST /api/v1/core/auth/device/token
#[derive(Debug, Deserialize)]
pub struct DeviceTokenResponse {
    pub access_token: String,
    pub refresh_token: String,
    pub token_type: String,
    pub expires_in: u64,
    #[serde(default)]
    pub user_id: Option<String>,
}

/// Error response from the server.
#[derive(Debug, Deserialize)]
#[allow(dead_code)]
pub struct ErrorResponse {
    pub error: String,
    #[serde(default)]
    pub code: Option<String>,
}

fn auth_path() -> PathBuf {
    // Route through `crate::paths::mur_root` (added in Phase 1 of the
    // Windows CI hardening effort, PR #26). That helper honors `MUR_HOME`
    // authoritatively — needed on Windows because `dirs::home_dir()` uses
    // `SHGetKnownFolderPath` and ignores `HOME` / `USERPROFILE`. Without
    // it, integration tests (and users who relocate their mur root) hit
    // the host profile's `~/.mur/auth.json` and `load_tokens()` returns
    // `None`.
    crate::paths::mur_root(None).join("auth.json")
}

/// Load stored auth tokens, if any.
pub fn load_tokens() -> Option<AuthTokens> {
    let path = auth_path();
    if !path.exists() {
        return None;
    }
    let content = fs::read_to_string(&path).ok()?;
    serde_json::from_str(&content).ok()
}

/// Save auth tokens to ~/.mur/auth.json with restricted permissions (0600).
pub fn save_tokens(tokens: &AuthTokens) -> Result<()> {
    let path = auth_path();
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent)?;
    }
    let json = serde_json::to_string_pretty(tokens)?;
    fs::write(&path, &json)?;

    // Set file permissions to owner-only (0600) to protect the JWT
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let perms = fs::Permissions::from_mode(0o600);
        fs::set_permissions(&path, perms)?;
    }

    Ok(())
}

/// Remove stored auth tokens.
pub fn clear_tokens() -> Result<()> {
    let path = auth_path();
    if path.exists() {
        fs::remove_file(&path)?;
    }
    Ok(())
}

/// Get the server URL from env var or config.
pub fn server_url() -> String {
    if let Ok(url) = std::env::var("MUR_SERVER_URL") {
        return url;
    }
    // Try loading from config
    if let Ok(config) = crate::store::config::load_config() {
        return config.server.url;
    }
    "https://mur-server.fly.dev".to_string()
}

/// Run the device code authentication flow.
/// Returns the tokens on success.
pub async fn device_code_flow(client: &reqwest::Client) -> Result<AuthTokens> {
    let base = server_url();

    // Step 1: Request device code
    let resp = client
        .post(format!("{}/api/v1/core/auth/device/code", base))
        .send()
        .await
        .context("Failed to connect to mur server")?;

    if !resp.status().is_success() {
        let err: ErrorResponse = resp.json().await.unwrap_or(ErrorResponse {
            error: "unknown error".to_string(),
            code: None,
        });
        anyhow::bail!("Failed to get device code: {}", err.error);
    }

    let device: DeviceCodeResponse = resp.json().await.context("Invalid device code response")?;

    println!();
    println!("  Open this URL in your browser:");
    println!("  {}", device.verification_uri);
    println!();
    println!("  Enter code: {}", device.user_code);
    println!();

    // Try to open the URL in the browser
    let _ = open_url(&device.verification_uri);

    // Step 2: Poll for token
    let interval = std::time::Duration::from_secs(device.interval.max(5));
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(device.expires_in);

    print!("  Waiting for authorization...");
    let _ = std::io::Write::flush(&mut std::io::stdout());

    loop {
        if std::time::Instant::now() > deadline {
            println!();
            anyhow::bail!("Device code expired. Please try again.");
        }

        tokio::time::sleep(interval).await;

        let resp = client
            .post(format!("{}/api/v1/core/auth/device/token", base))
            .json(&serde_json::json!({
                "device_code": device.device_code,
            }))
            .send()
            .await;

        let resp = match resp {
            Ok(r) => r,
            Err(e) => {
                tracing::debug!("Token poll network error: {}", e);
                continue;
            }
        };

        let status = resp.status();

        // Read the body once as text so we can inspect and re-parse
        let body = resp.text().await.unwrap_or_default();
        tracing::debug!("Token poll response: status={}, body={}", status, body);

        if status.is_success() {
            // Try to parse the token response
            let token_resp: DeviceTokenResponse =
                serde_json::from_str(&body).with_context(|| {
                    format!(
                        "Server returned 200 but response could not be parsed as token. Body: {}",
                        body
                    )
                })?;
            println!(" done!");
            return Ok(AuthTokens {
                access_token: token_resp.access_token,
                refresh_token: token_resp.refresh_token,
                token_type: token_resp.token_type,
                expires_in: token_resp.expires_in,
                user_id: token_resp.user_id,
            });
        }

        // Non-success status — parse error to decide whether to keep polling
        if let Ok(err) = serde_json::from_str::<ErrorResponse>(&body) {
            match err.error.as_str() {
                // RFC 8628: user hasn't completed auth yet — keep polling
                "authorization_pending" => {}
                // RFC 8628: polling too fast — back off and keep polling
                "slow_down" => {
                    tokio::time::sleep(std::time::Duration::from_secs(5)).await;
                }
                // Token expired — stop
                "expired_token" => {
                    println!();
                    anyhow::bail!("Device code expired. Please try again.");
                }
                // User denied access — stop
                "access_denied" => {
                    println!();
                    anyhow::bail!("Authorization denied by user.");
                }
                // Unknown error — log and keep polling (may be transient)
                other => {
                    tracing::warn!("Unexpected auth error: {}", other);
                }
            }
        } else {
            tracing::warn!(
                "Token poll returned non-JSON error (status {}): {}",
                status,
                body
            );
        }

        print!(".");
        let _ = std::io::Write::flush(&mut std::io::stdout());
    }
}

/// Get a stable device ID based on hostname.
pub fn get_device_id() -> String {
    use std::collections::hash_map::DefaultHasher;
    use std::hash::{Hash, Hasher};
    let hostname = hostname::get()
        .unwrap_or_default()
        .to_string_lossy()
        .to_string();
    let mut hasher = DefaultHasher::new();
    hostname.hash(&mut hasher);
    format!("{:x}", hasher.finish())
}

/// Get the device name (hostname).
pub fn get_device_name() -> String {
    hostname::get()
        .unwrap_or_default()
        .to_string_lossy()
        .to_string()
}

/// Get the OS name.
pub fn get_device_os() -> String {
    std::env::consts::OS.to_string()
}

/// Build a reqwest client with auth header if tokens are available.
pub fn authenticated_client() -> Result<(reqwest::Client, Option<AuthTokens>)> {
    let tokens = load_tokens();
    let client = reqwest::Client::new();
    Ok((client, tokens))
}

/// Make an authenticated request, refreshing the token on 401 if needed.
/// Returns the response.
pub async fn auth_request(
    client: &reqwest::Client,
    method: reqwest::Method,
    url: &str,
) -> Result<reqwest::RequestBuilder> {
    let tokens = load_tokens()
        .ok_or_else(|| anyhow::anyhow!("Not logged in. Run `mur auth login` first."))?;

    Ok(client
        .request(method, url)
        .header("Authorization", format!("Bearer {}", tokens.access_token))
        .header("X-Device-ID", get_device_id())
        .header("X-Device-Name", get_device_name())
        .header("X-Device-OS", get_device_os()))
}

/// Fire-and-forget heartbeat ping to register device activity.
/// Uses a background thread with reqwest blocking client to avoid needing async.
pub fn heartbeat() {
    let tokens = match load_tokens() {
        Some(t) => t,
        None => return,
    };
    let base = server_url();
    let url = format!("{}/api/v1/core/devices/heartbeat", base);
    let device_id = get_device_id();
    let device_name = get_device_name();
    let device_os = get_device_os();

    std::thread::spawn(move || {
        let client = reqwest::blocking::Client::builder()
            .timeout(std::time::Duration::from_secs(5))
            .build();
        if let Ok(client) = client {
            let _ = client
                .post(&url)
                .header("Authorization", format!("Bearer {}", tokens.access_token))
                .header("X-Device-ID", device_id)
                .header("X-Device-Name", device_name)
                .header("X-Device-OS", device_os)
                .send();
        }
    });
}

fn open_url(url: &str) -> Result<()> {
    #[cfg(target_os = "macos")]
    {
        std::process::Command::new("open").arg(url).spawn()?;
    }
    #[cfg(target_os = "linux")]
    {
        std::process::Command::new("xdg-open").arg(url).spawn()?;
    }
    #[cfg(target_os = "windows")]
    {
        std::process::Command::new("cmd")
            .args(["/C", "start", url])
            .spawn()?;
    }
    Ok(())
}

// ── Fleet sync Pro entitlement ──────────────────────────────────────

#[derive(serde::Deserialize)]
struct MeResponse {
    effective_plan: String,
}

/// GET /api/v1/core/auth/me and return the user's effective plan
/// ("free" | "trial" | "pro" | "team" | "enterprise").
pub async fn fetch_effective_plan(base: &str, token: &str) -> anyhow::Result<String> {
    let client = reqwest::Client::new();
    let resp = client
        .get(format!("{}/api/v1/core/auth/me", base))
        .timeout(std::time::Duration::from_secs(10))
        .bearer_auth(token)
        .send()
        .await?
        .error_for_status()?
        .json::<MeResponse>()
        .await?;
    Ok(resp.effective_plan)
}

/// True when the plan permits Pro features (fleet sync).
pub fn plan_allows_fleet(plan: &str) -> bool {
    matches!(plan, "pro" | "team" | "enterprise")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn device_token_response_parse_with_user_id() {
        let j = r#"{"access_token":"a","refresh_token":"r","token_type":"Bearer","expires_in":3600,"user_id":"alice-uuid"}"#;
        let t: DeviceTokenResponse = serde_json::from_str(j).unwrap();
        assert_eq!(t.access_token, "a");
        assert_eq!(t.refresh_token, "r");
        assert_eq!(t.token_type, "Bearer");
        assert_eq!(t.expires_in, 3600);
        assert_eq!(t.user_id.as_deref(), Some("alice-uuid"));
    }

    #[test]
    fn device_token_response_parse_without_user_id_backward_compat() {
        let j =
            r#"{"access_token":"a","refresh_token":"r","token_type":"Bearer","expires_in":3600}"#;
        let t: DeviceTokenResponse = serde_json::from_str(j).unwrap();
        assert_eq!(t.access_token, "a");
        assert_eq!(t.refresh_token, "r");
        assert_eq!(t.token_type, "Bearer");
        assert_eq!(t.expires_in, 3600);
        assert_eq!(t.user_id, None);
    }

    #[test]
    fn auth_tokens_conversion_includes_user_id() {
        let token_resp = DeviceTokenResponse {
            access_token: "access-token-value".to_string(),
            refresh_token: "refresh-token-value".to_string(),
            token_type: "Bearer".to_string(),
            expires_in: 3600,
            user_id: Some("user-uuid-123".to_string()),
        };
        let tokens = AuthTokens {
            access_token: token_resp.access_token.clone(),
            refresh_token: token_resp.refresh_token.clone(),
            token_type: token_resp.token_type.clone(),
            expires_in: token_resp.expires_in,
            user_id: token_resp.user_id.clone(),
        };
        assert_eq!(tokens.user_id.as_deref(), Some("user-uuid-123"));
    }

    #[test]
    fn auth_tokens_conversion_backward_compat() {
        let token_resp = DeviceTokenResponse {
            access_token: "access-token-value".to_string(),
            refresh_token: "refresh-token-value".to_string(),
            token_type: "Bearer".to_string(),
            expires_in: 3600,
            user_id: None,
        };
        let tokens = AuthTokens {
            access_token: token_resp.access_token.clone(),
            refresh_token: token_resp.refresh_token.clone(),
            token_type: token_resp.token_type.clone(),
            expires_in: token_resp.expires_in,
            user_id: token_resp.user_id.clone(),
        };
        assert_eq!(tokens.user_id, None);
    }

    #[test]
    fn auth_tokens_serde_with_user_id() {
        let tokens = AuthTokens {
            access_token: "at".to_string(),
            refresh_token: "rt".to_string(),
            token_type: "Bearer".to_string(),
            expires_in: 3600,
            user_id: Some("user-123".to_string()),
        };
        let json = serde_json::to_string(&tokens).unwrap();
        let parsed: AuthTokens = serde_json::from_str(&json).unwrap();
        assert_eq!(parsed.user_id.as_deref(), Some("user-123"));
    }

    #[test]
    fn auth_tokens_serde_without_user_id() {
        let tokens = AuthTokens {
            access_token: "at".to_string(),
            refresh_token: "rt".to_string(),
            token_type: "Bearer".to_string(),
            expires_in: 3600,
            user_id: None,
        };
        let json = serde_json::to_string(&tokens).unwrap();
        let parsed: AuthTokens = serde_json::from_str(&json).unwrap();
        assert_eq!(parsed.user_id, None);
    }

    #[test]
    fn account_id_falls_back_to_the_access_token() {
        use base64::Engine;
        let payload =
            base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(r#"{"user_id":"from-token"}"#);
        let tokens = |access: &str, user_id: Option<&str>| AuthTokens {
            access_token: access.into(),
            refresh_token: "r".into(),
            token_type: "Bearer".into(),
            expires_in: 3600,
            user_id: user_id.map(Into::into),
        };
        let jwt = format!("h.{payload}.s");
        let id = |access: &str, user_id| tokens(access, user_id).account_id();
        assert_eq!(id(&jwt, Some("saved")).as_deref(), Some("saved"));
        assert_eq!(id(&jwt, None).as_deref(), Some("from-token"));
        assert_eq!(id(&jwt, Some("")).as_deref(), Some("from-token"));
        assert_eq!(id("mur_apikey", None), None);
        assert_eq!(id("a.%%.b", None), None);
    }
}
