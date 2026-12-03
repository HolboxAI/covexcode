//! Site-issued client-session JWTs for the promo proxy.
//!
//! `covexcode login` already stores a long-lived device session token in
//! `~/.covexcode/account.token`. The site exchanges it for a short-lived JWT
//! (`POST /api/auth/device/token`) which this module attaches to chat requests
//! as `X-Covexcode-Session`. The event proxy only requires it for keys marked
//! strict; legacy keys ignore it.
//!
//! Best-effort by design: a missing token, an unreachable site, or an older
//! site without the endpoint all return `None`, and the request goes out
//! key-only exactly as before.

use std::sync::Mutex;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

pub const HEADER: &str = "X-Covexcode-Session";

const DEFAULT_AUTH_BASE: &str = "https://covexcode.com";
const REQUEST_TIMEOUT: Duration = Duration::from_secs(5);
const REFRESH_MARGIN_SECS: u64 = 300;
const FAILURE_BACKOFF_SECS: u64 = 60;

struct State {
    jwt: Option<String>,
    expires_at: u64,
    attempted_at: u64,
    last_error: Option<String>,
}

static STATE: Mutex<State> = Mutex::new(State {
    jwt: None,
    expires_at: 0,
    attempted_at: 0,
    last_error: None,
});

fn now_secs() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0)
}

fn auth_base() -> String {
    std::env::var("COVEXCODE_AUTH_URL")
        .or_else(|_| std::env::var("BOXCODE_AUTH_URL"))
        .or_else(|_| std::env::var("COVEXCODE_SITE_URL"))
        .or_else(|_| std::env::var("BOXCODE_SITE_URL"))
        .unwrap_or_else(|_| DEFAULT_AUTH_BASE.to_string())
        .trim_end_matches('/')
        .to_string()
}

fn covexcode_dir() -> std::path::PathBuf {
    let home = std::env::var_os("HOME")
        .or_else(|| std::env::var_os("USERPROFILE"))
        .map(std::path::PathBuf::from)
        .unwrap_or_else(|| std::path::PathBuf::from("."));
    home.join(".covexcode")
}

fn account_token() -> Option<String> {
    let token = std::fs::read_to_string(covexcode_dir().join("account.token")).ok()?;
    let token = token.trim();
    (!token.is_empty()).then(|| token.to_string())
}

/// Only the Covexcode LLM proxy gets this header; an account credential must
/// never be sent to an arbitrary endpoint the user configured.
fn is_proxy_endpoint(endpoint: &str) -> bool {
    let endpoint = endpoint.to_lowercase();
    endpoint.contains("llm.covexcode.com") || endpoint.contains("llm.boxcode.sh")
}

fn log_line(message: &str) {
    use std::io::Write;
    let dir = covexcode_dir();
    let _ = std::fs::create_dir_all(&dir);
    if let Ok(mut file) = std::fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(dir.join("covexcode.log"))
    {
        let _ = writeln!(file, "[{}] {message}", now_secs());
    }
}

/// A cached JWT is good while it has more than the refresh margin left.
fn still_fresh(expires_at: u64, now: u64) -> bool {
    expires_at > now + REFRESH_MARGIN_SECS
}

/// The session header for `endpoint`, or `None`. Refreshes shortly before the
/// JWT expires; a failed exchange is retried after a minute, not per request.
pub async fn header_for(endpoint: &str) -> Option<String> {
    if !is_proxy_endpoint(endpoint) {
        return None;
    }
    let token = account_token()?;
    let now = now_secs();

    {
        let state = STATE.lock().ok()?;
        if let Some(jwt) = state.jwt.as_ref() {
            if still_fresh(state.expires_at, now) {
                return Some(jwt.clone());
            }
        }
        if state.last_error.is_some() && state.attempted_at + FAILURE_BACKOFF_SECS > now {
            return None;
        }
    }

    match exchange(&token).await {
        Ok((jwt, expires_at)) => {
            if let Ok(mut state) = STATE.lock() {
                state.jwt = Some(jwt.clone());
                state.expires_at = expires_at;
                state.attempted_at = now_secs();
                state.last_error = None;
            }
            Some(jwt)
        }
        Err(error) => {
            if let Ok(mut state) = STATE.lock() {
                state.jwt = None;
                state.attempted_at = now_secs();
                state.last_error = Some(error.clone());
            }
            log_line(&format!("client session: {error}"));
            None
        }
    }
}

async fn exchange(token: &str) -> Result<(String, u64), String> {
    let client = reqwest::Client::builder()
        .timeout(REQUEST_TIMEOUT)
        .build()
        .map_err(|e| format!("could not build an HTTP client: {e}"))?;
    let response = client
        .post(format!("{}/api/auth/device/token", auth_base()))
        .bearer_auth(token)
        .json(&serde_json::json!({}))
        .send()
        .await
        .map_err(|e| format!("could not reach covexcode.com: {e}"))?;
    let status = response.status();
    let body: serde_json::Value = response.json().await.unwrap_or(serde_json::Value::Null);
    if !status.is_success() {
        let detail = body
            .get("error")
            .and_then(|value| value.as_str())
            .unwrap_or("no detail");
        return Err(format!("site answered {}: {detail}", status.as_u16()));
    }

    let jwt = body
        .get("session")
        .and_then(|value| value.as_str())
        .filter(|value| !value.is_empty())
        .ok_or_else(|| "site did not return a session".to_string())?
        .to_string();
    let now = now_secs();
    let expires_at = body
        .get("expires_at")
        .and_then(|value| value.as_u64())
        .or_else(|| {
            body.get("expires_in")
                .and_then(|value| value.as_u64())
                .map(|seconds| now + seconds)
        })
        .unwrap_or(now + 1800);
    Ok((jwt, expires_at))
}

#[cfg(test)]
mod tests {
    use super::is_proxy_endpoint;

    #[test]
    fn only_the_covexcode_proxy_gets_the_header() {
        assert!(is_proxy_endpoint("https://llm.covexcode.com/v1"));
        assert!(is_proxy_endpoint("https://LLM.COVEXCODE.COM/v1"));
        assert!(is_proxy_endpoint("http://llm.boxcode.sh/v1"));
        assert!(!is_proxy_endpoint("https://api.deepseek.com"));
        assert!(!is_proxy_endpoint("http://127.0.0.1:8084/v1"));
        assert!(!is_proxy_endpoint(""));
    }
}
