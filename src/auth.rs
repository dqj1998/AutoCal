use crate::config::{Result, private_file};
use oauth2::{
    AuthUrl, AuthorizationCode, ClientId, ClientSecret, CsrfToken, PkceCodeChallenge, RedirectUrl,
    RefreshToken, Scope, TokenResponse, TokenUrl, basic::BasicClient,
};
use serde::{Deserialize, Serialize};
use std::io::Write;
use std::path::{Path, PathBuf};
use std::time::{Duration, SystemTime, UNIX_EPOCH};
use tokio::io::{AsyncReadExt, AsyncWriteExt};

const SCOPES: [&str; 4] = [
    "https://www.googleapis.com/auth/calendar.app.created",
    "https://www.googleapis.com/auth/calendar.acls.readonly",
    "openid",
    "https://www.googleapis.com/auth/userinfo.email",
];
const DRIVE_SCOPE: &str = "https://www.googleapis.com/auth/drive.readonly";
const LOGIN_SCOPES: [&str; 5] = [SCOPES[0], SCOPES[1], SCOPES[2], SCOPES[3], DRIVE_SCOPE];

fn has_scope(token: &TokenSet, scope: &str) -> bool {
    token.scope.split_whitespace().any(|value| value == scope)
}

#[derive(Clone, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct Credentials {
    pub client_file: PathBuf,
    pub token_file: PathBuf,
}

#[derive(Deserialize)]
struct ClientFile {
    installed: InstalledClient,
}

#[derive(Deserialize)]
struct InstalledClient {
    client_id: String,
    client_secret: String,
}

// Compatible with the independently copied AgentCalTokenSet, not its keychain.
#[derive(Deserialize, Serialize)]
struct TokenSet {
    access_token: String,
    refresh_token: Option<String>,
    expires_at: f64,
    scope: String,
    token_type: String,
}

fn now() -> Result<f64> {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|value| value.as_secs_f64())
        .map_err(|_| "oauth_clock_unavailable".into())
}

pub(crate) fn durable_json(path: &Path, value: &impl Serialize) -> Result<()> {
    let parent = path.parent().ok_or("private_parent_required")?;
    crate::supervisor::private_directory(parent).map_err(|_| "private_parent_unavailable")?;
    if path.exists() {
        private_file(path)?;
    }
    let mut file = tempfile::NamedTempFile::new_in(parent).map_err(|_| "private_write_failed")?;
    serde_json::to_writer(&mut file, value).map_err(|_| "private_write_failed")?;
    file.flush().map_err(|_| "private_flush_failed")?;
    file.as_file()
        .sync_all()
        .map_err(|_| "private_sync_failed")?;
    file.persist(path).map_err(|_| "private_replace_failed")?;
    std::fs::File::open(parent)
        .and_then(|directory| directory.sync_all())
        .map_err(|_| "private_directory_sync_failed".into())
}

fn http() -> Result<reqwest::Client> {
    reqwest::Client::builder()
        .redirect(reqwest::redirect::Policy::none())
        .retry(reqwest::retry::never())
        .no_proxy()
        .timeout(Duration::from_secs(30))
        .build()
        .map_err(|_| "oauth_http_unavailable".into())
}

fn validate_response(response: &oauth2::basic::BasicTokenResponse) -> Result<()> {
    let access = response.access_token().secret();
    if access.trim().is_empty()
        || access.len() > 16_384
        || access.contains(['\r', '\n'])
        || response.token_type() != &oauth2::basic::BasicTokenType::Bearer
        || response
            .expires_in()
            .is_none_or(|duration| duration.is_zero())
    {
        return Err("invalid_oauth_response_old_credentials_preserved".into());
    }
    Ok(())
}

impl Credentials {
    fn client(&self) -> Result<InstalledClient> {
        let file: ClientFile = serde_json::from_slice(&private_file(&self.client_file)?)
            .map_err(|_| "invalid_installed_oauth_client")?;
        if file.installed.client_id.is_empty() || file.installed.client_secret.is_empty() {
            return Err("invalid_installed_oauth_client".into());
        }
        Ok(file.installed)
    }

    fn token(&self) -> Result<TokenSet> {
        let token: TokenSet = serde_json::from_slice(&private_file(&self.token_file)?)
            .map_err(|_| "invalid_oauth_token_file")?;
        if token.access_token.is_empty()
            || !token.expires_at.is_finite()
            || !token.token_type.eq_ignore_ascii_case("bearer")
            || !SCOPES[..2].iter().all(|required| {
                token
                    .scope
                    .split_whitespace()
                    .any(|scope| scope == *required)
            })
        {
            return Err("oauth_token_or_calendar_scopes_invalid".into());
        }
        Ok(token)
    }

    pub(crate) fn status(&self) -> Result<serde_json::Value> {
        self.client()?;
        let token = self.token()?;
        Ok(serde_json::json!({
            "configured": true, "expired": token.expires_at <= now()? + 60.0,
            "refresh_available": token.refresh_token.as_ref().is_some_and(|v| !v.is_empty()),
            "calendar_scopes_valid": true,
            "drive_scope_valid": has_scope(&token, DRIVE_SCOPE),
            "note": "Testing-mode consent may expire after seven days; invalid_grant requires explicit login; Calendar attachments require drive.readonly (run auth login again to grant it)"
        }))
    }

    pub(crate) async fn access_token(&self) -> Result<String> {
        self.refresh(false).await
    }

    pub(crate) async fn refresh(&self, force: bool) -> Result<String> {
        // Serializes refresh with login and other AutoCal invocations; no stale-token overwrite.
        let parent = self.token_file.parent().ok_or("token_parent_required")?;
        let _lock = crate::supervisor::exclusive_lock(&parent.join("oauth-lock"))
            .map_err(|_| "oauth_credentials_busy")?;
        let old = self.token()?;
        if !force && old.expires_at > now()? + 60.0 {
            return Ok(old.access_token);
        }
        let refresh = old
            .refresh_token
            .as_ref()
            .filter(|value| !value.is_empty())
            .ok_or("oauth_login_required_no_refresh_token")?;
        let installed = self.client()?;
        let client = BasicClient::new(ClientId::new(installed.client_id))
            .set_client_secret(ClientSecret::new(installed.client_secret))
            .set_token_uri(
                TokenUrl::new("https://oauth2.googleapis.com/token".into())
                    .map_err(|_| "invalid_oauth_endpoint")?,
            );
        let response = client
            .exchange_refresh_token(&RefreshToken::new(refresh.clone()))
            .request_async(&http()?)
            .await
            .map_err(|_| "oauth_refresh_failed_expired_or_revoked_consent_requires_auth_login")?;
        validate_response(&response)?;
        let next = TokenSet {
            access_token: response.access_token().secret().clone(),
            refresh_token: response
                .refresh_token()
                .filter(|value| !value.secret().is_empty())
                .map(|value| value.secret().clone())
                .or(old.refresh_token),
            expires_at: now()?
                + response
                    .expires_in()
                    .ok_or("oauth_expiry_missing")?
                    .as_secs_f64(),
            scope: response
                .scopes()
                .map(|values| {
                    values
                        .iter()
                        .map(|s| s.as_str())
                        .collect::<Vec<_>>()
                        .join(" ")
                })
                .unwrap_or(old.scope),
            token_type: "Bearer".into(),
        };
        if !SCOPES[..2].iter().all(|required| {
            next.scope
                .split_whitespace()
                .any(|scope| scope == *required)
        }) {
            return Err("oauth_refresh_scope_lost_old_token_preserved".into());
        }
        durable_json(&self.token_file, &next)?;
        Ok(next.access_token)
    }

    pub(crate) async fn login(&self) -> Result<()> {
        let installed = self.client()?;
        let parent = self.token_file.parent().ok_or("token_parent_required")?;
        let _lock = crate::supervisor::exclusive_lock(&parent.join("oauth-lock"))
            .map_err(|_| "oauth_credentials_busy")?;
        let listener = tokio::net::TcpListener::bind(("127.0.0.1", 0))
            .await
            .map_err(|_| "oauth_loopback_unavailable")?;
        let address = listener
            .local_addr()
            .map_err(|_| "oauth_loopback_unavailable")?;
        let redirect = format!("http://{address}/callback");
        let client = BasicClient::new(ClientId::new(installed.client_id))
            .set_client_secret(ClientSecret::new(installed.client_secret))
            .set_auth_uri(
                AuthUrl::new("https://accounts.google.com/o/oauth2/v2/auth".into()).unwrap(),
            )
            .set_token_uri(TokenUrl::new("https://oauth2.googleapis.com/token".into()).unwrap())
            .set_redirect_uri(RedirectUrl::new(redirect.clone()).unwrap());
        let (challenge, verifier) = PkceCodeChallenge::new_random_sha256();
        let mut request = client
            .authorize_url(CsrfToken::new_random)
            .set_pkce_challenge(challenge)
            .add_extra_param("access_type", "offline")
            .add_extra_param("prompt", "consent")
            .add_extra_param("include_granted_scopes", "false");
        for scope in LOGIN_SCOPES {
            request = request.add_scope(Scope::new(scope.into()));
        }
        let (url, state) = request.url();
        println!("Open this Google consent URL within 5 minutes:\n{url}");
        let (mut stream, _) = tokio::time::timeout(Duration::from_secs(300), listener.accept())
            .await
            .map_err(|_| "oauth_login_timed_out")?
            .map_err(|_| "oauth_callback_failed")?;
        let mut bytes = vec![0; 8192];
        let length = tokio::time::timeout(Duration::from_secs(5), stream.read(&mut bytes))
            .await
            .map_err(|_| "oauth_callback_timed_out")?
            .map_err(|_| "oauth_callback_failed")?;
        let code = callback(&bytes[..length], state.secret())?;
        let body = "Consent received. Return to the AutoCal terminal.";
        let reply = format!(
            "HTTP/1.1 200 OK\r\nContent-Type: text/plain\r\nConnection: close\r\nContent-Length: {}\r\n\r\n{body}",
            body.len()
        );
        stream
            .write_all(reply.as_bytes())
            .await
            .map_err(|_| "oauth_callback_failed")?;
        let response = client
            .exchange_code(AuthorizationCode::new(code))
            .set_pkce_verifier(verifier)
            .request_async(&http()?)
            .await
            .map_err(|_| "oauth_exchange_failed_old_credentials_preserved")?;
        validate_response(&response)?;
        let scope = response.scopes().ok_or("oauth_granted_scopes_missing")?;
        if !SCOPES[..2]
            .iter()
            .all(|required| scope.iter().any(|scope| scope.as_str() == *required))
        {
            return Err("oauth_calendar_consent_missing_old_credentials_preserved".into());
        }
        let token = TokenSet {
            access_token: response.access_token().secret().clone(),
            refresh_token: Some(
                response
                    .refresh_token()
                    .filter(|value| !value.secret().is_empty())
                    .ok_or("oauth_refresh_missing_old_credentials_preserved")?
                    .secret()
                    .clone(),
            ),
            expires_at: now()?
                + response
                    .expires_in()
                    .ok_or("oauth_expiry_missing")?
                    .as_secs_f64(),
            scope: scope
                .iter()
                .map(|scope| scope.as_str())
                .collect::<Vec<_>>()
                .join(" "),
            token_type: "Bearer".into(),
        };
        durable_json(&self.token_file, &token)?;
        println!("OAuth credentials saved privately. No calendar or event was created.");
        Ok(())
    }
}

fn callback(bytes: &[u8], expected: &str) -> Result<String> {
    let line = std::str::from_utf8(bytes)
        .map_err(|_| "invalid_oauth_callback")?
        .lines()
        .next()
        .ok_or("invalid_oauth_callback")?;
    let mut parts = line.split_whitespace();
    if parts.next() != Some("GET") {
        return Err("invalid_oauth_callback_method".into());
    }
    let path = parts.next().ok_or("invalid_oauth_callback")?;
    if !path.starts_with("/callback?") {
        return Err("invalid_oauth_callback_path".into());
    }
    let url = reqwest::Url::parse(&format!("http://127.0.0.1{path}"))
        .map_err(|_| "invalid_oauth_callback")?;
    let values: Vec<_> = url.query_pairs().collect();
    let state: Vec<_> = values.iter().filter(|(key, _)| key == "state").collect();
    let code: Vec<_> = values.iter().filter(|(key, _)| key == "code").collect();
    if state.len() != 1
        || code.len() != 1
        || CsrfToken::new(state[0].1.to_string()) != CsrfToken::new(expected.to_owned())
        || code[0].1.is_empty()
        || values.iter().any(|(key, _)| key == "error")
    {
        return Err("oauth_state_or_code_invalid_old_credentials_preserved".into());
    }
    Ok(code[0].1.to_string())
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn malformed_successful_oauth_response_is_rejected_before_credentials_can_be_replaced() {
        use oauth2::{AccessToken, EmptyExtraTokenFields};
        let response = |token: &str| {
            let mut response = oauth2::basic::BasicTokenResponse::new(
                AccessToken::new(token.into()),
                oauth2::basic::BasicTokenType::Bearer,
                EmptyExtraTokenFields {},
            );
            response.set_expires_in(Some(&Duration::from_secs(3600)));
            response
        };
        assert!(validate_response(&response("")).is_err());
        assert!(validate_response(&response("token\nheader")).is_err());
        let mut expired = response("valid");
        expired.set_expires_in(Some(&Duration::ZERO));
        assert!(validate_response(&expired).is_err());
        assert!(validate_response(&response("valid")).is_ok());
    }
    #[test]
    fn callback_requires_exact_state_and_unambiguous_code() {
        assert_eq!(
            callback(b"GET /callback?code=ok&state=nonce HTTP/1.1\r\n", "nonce").unwrap(),
            "ok"
        );
        for request in [
            "GET /callback?code=ok&state=other HTTP/1.1",
            "GET /callback?code=ok&code=duplicate&state=nonce HTTP/1.1",
            "GET /callback?code=ok&state=nonce&state=nonce HTTP/1.1",
            "GET /else?code=ok&state=nonce HTTP/1.1",
            "GET /callback?error=denied&state=nonce HTTP/1.1",
        ] {
            assert!(callback(request.as_bytes(), "nonce").is_err());
        }
    }
}
