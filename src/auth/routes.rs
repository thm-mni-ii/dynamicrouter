use crate::auth::extractor::AuthUser;
use crate::auth::oidc::{
    decode_jwt_payload_unverified, extract_claims_from_json, generate_pkce_pair,
    generate_random_token, OidcClient,
};
use crate::auth::session::SESSIONS;
use crate::config::CONFIG;
use crate::db::user::{create_user, get_user_by_username};
use axum::extract::Query;
use axum::http::header::{
    CONTENT_SECURITY_POLICY, CONTENT_TYPE, HeaderMap, HeaderValue, REFERRER_POLICY, SET_COOKIE,
    X_CONTENT_TYPE_OPTIONS, X_FRAME_OPTIONS,
};
use axum::http::{StatusCode, Uri};
use axum::response::{Html, IntoResponse, Redirect, Response};
use axum::routing::{get, post};
use axum::{Json, Router};
use log::{error, info, warn};
use once_cell::sync::Lazy;
use serde::Deserialize;
use serde_json::json;
use url::Url;

static OIDC: Lazy<OidcClient> = Lazy::new(OidcClient::new);

#[derive(Debug, Deserialize)]
pub struct LoginQuery {
    pub redirect_uri: Option<String>,
    pub json: Option<bool>,
}

#[derive(Debug, Deserialize)]
pub struct CallbackQuery {
    pub code: Option<String>,
    pub state: Option<String>,
    pub error: Option<String>,
    pub error_description: Option<String>,
}

#[derive(Debug, Deserialize)]
pub struct CallbackPayload {
    pub code: String,
    pub state: String,
}

pub fn auth_routes() -> Router {
    Router::new()
        .route("/config", get(auth_config))
        .route("/login", get(auth_login))
        .route("/callback", get(auth_callback_get).post(auth_callback_post))
        .route("/me", get(auth_me))
        .route("/logout", post(auth_logout))
}

async fn auth_config() -> Json<serde_json::Value> {
    Json(json!({
        "oidc_enabled": CONFIG.oidc_enabled,
        "oidc_auto_register": CONFIG.oidc_auto_register,
        "issuer": CONFIG.oidc_issuer_url,
        "client_id": CONFIG.oidc_client_id,
        "scopes": CONFIG.oidc_scopes,
        "redirect_uri": CONFIG.oidc_redirect_uri,
    }))
}

pub fn is_valid_host_against(host: &str, config_host: &str) -> bool {
    let clean_host = host
        .trim()
        .trim_matches(|c| c == '[' || c == ']')
        .to_ascii_lowercase();
    let config_host_clean = config_host
        .trim()
        .trim_matches(|c| c == '[' || c == ']')
        .to_ascii_lowercase();

    if clean_host == "localhost"
        || clean_host == "127.0.0.1"
        || clean_host == "::1"
        || clean_host == "0.0.0.0"
        || clean_host == "::"
    {
        return true;
    }

    if !config_host_clean.is_empty() && clean_host == config_host_clean {
        return true;
    }

    false
}

pub fn is_valid_server_host(host: &str) -> bool {
    is_valid_host_against(host, &CONFIG.host)
}

pub fn extract_host_from_header(host_header: &str) -> Option<String> {
    let trimmed = host_header.trim();
    if trimmed.is_empty()
        || trimmed.contains('/')
        || trimmed.contains('\\')
        || trimmed.contains('@')
        || trimmed.chars().any(|c| c.is_whitespace())
    {
        return None;
    }

    if let Ok(ipv6) = trimmed.parse::<std::net::Ipv6Addr>() {
        return Some(ipv6.to_string());
    }

    if let Ok(parsed) = Url::parse(&format!("http://{trimmed}")) {
        if let Some(host) = parsed.host_str() {
            return Some(host.to_ascii_lowercase());
        }
    }

    None
}

pub fn validate_redirect_uri_with_config(
    redirect_uri: &str,
    configured_redirect_uri: Option<&str>,
    server_host: &str,
) -> Result<(), &'static str> {
    let parsed = Url::parse(redirect_uri).map_err(|_| "redirect_uri is not a valid URL")?;

    if parsed.scheme() != "http" && parsed.scheme() != "https" {
        return Err("redirect_uri must use http or https scheme");
    }

    if parsed.fragment().is_some() {
        return Err("redirect_uri must not contain a fragment");
    }

    if let Some(configured) = configured_redirect_uri {
        if redirect_uri == configured {
            return Ok(());
        }

        let configured_url =
            Url::parse(configured).map_err(|_| "configured OIDC redirect URI is invalid")?;

        if parsed.origin() == configured_url.origin() && parsed.path().ends_with("/auth/callback") {
            return Ok(());
        }

        Err("redirect_uri does not match configured redirect URI or origin")
    } else {
        if !parsed.path().ends_with("/auth/callback") {
            return Err("redirect_uri path must end with /auth/callback");
        }

        let host = parsed.host_str().unwrap_or_default();
        if !is_valid_host_against(host, server_host) {
            return Err("redirect_uri host is not an allowed server host");
        }

        Ok(())
    }
}

pub fn validate_redirect_uri(
    redirect_uri: &str,
    configured_redirect_uri: Option<&str>,
) -> Result<(), &'static str> {
    validate_redirect_uri_with_config(redirect_uri, configured_redirect_uri, &CONFIG.host)
}

pub fn resolve_and_validate_redirect_uri(
    requested_redirect_uri: Option<&str>,
    configured_redirect_uri: Option<&str>,
    headers: &HeaderMap,
    uri: &Uri,
) -> Result<String, (StatusCode, Json<serde_json::Value>)> {
    if let Some(req_uri) = requested_redirect_uri {
        validate_redirect_uri(req_uri, configured_redirect_uri).map_err(|e| {
            warn!("Rejected invalid redirect_uri '{req_uri}': {e}");
            (
                StatusCode::BAD_REQUEST,
                Json(json!({ "error": format!("Invalid redirect_uri: {e}") })),
            )
        })?;
        return Ok(req_uri.to_string());
    }

    if let Some(configured) = configured_redirect_uri {
        return Ok(configured.to_string());
    }

    // Fallback to Host header
    let host_header = headers.get("host").and_then(|h| h.to_str().ok());
    let host = if let Some(h) = host_header {
        if let Some(extracted_host) = extract_host_from_header(h) {
            if !is_valid_server_host(&extracted_host) {
                warn!("Rejected untrusted Host header in auth_login: {h}");
                return Err((
                    StatusCode::BAD_REQUEST,
                    Json(json!({ "error": "Invalid or untrusted Host header" })),
                ));
            }
            h.to_string()
        } else {
            warn!("Rejected malformed Host header in auth_login: {h}");
            return Err((
                StatusCode::BAD_REQUEST,
                Json(json!({ "error": "Malformed Host header" })),
            ));
        }
    } else {
        let default_host = if CONFIG.host == "0.0.0.0" || CONFIG.host == "::" {
            "localhost".to_string()
        } else {
            CONFIG.host.clone()
        };
        format!("{default_host}:{}", CONFIG.port)
    };

    let scheme = if uri.scheme_str() == Some("https")
        || headers
            .get("x-forwarded-proto")
            .and_then(|v| v.to_str().ok())
            .is_some_and(|v| v.eq_ignore_ascii_case("https"))
        || headers.contains_key("x-forwarded-proto")
    {
        "https"
    } else {
        "http"
    };

    Ok(format!("{scheme}://{host}/auth/callback"))
}

async fn auth_login(
    Query(query): Query<LoginQuery>,
    headers: HeaderMap,
    uri: Uri,
) -> Result<Response, (StatusCode, Json<serde_json::Value>)> {
    let redirect_uri = resolve_and_validate_redirect_uri(
        query.redirect_uri.as_deref(),
        CONFIG.oidc_redirect_uri.as_deref(),
        &headers,
        &uri,
    )?;

    let issuer = CONFIG.oidc_issuer_url.as_deref().unwrap_or_default();
    let discovery_url = CONFIG.oidc_discovery_url.as_deref();
    let client_id = CONFIG.oidc_client_id.as_deref().unwrap_or_default();

    if issuer.is_empty() && discovery_url.is_none() {
        return Err((
            StatusCode::BAD_REQUEST,
            Json(json!({ "error": "OIDC is not configured on this server" })),
        ));
    }

    let discovery = OIDC
        .get_discovery(issuer, discovery_url)
        .await
        .map_err(|e| {
            error!("Failed to fetch OIDC discovery: {e}");
            (
                StatusCode::INTERNAL_SERVER_ERROR,
                Json(json!({ "error": format!("Failed to discover OIDC configuration: {e}") })),
            )
        })?;

    let pkce = generate_pkce_pair();
    let state = generate_random_token(24);
    let nonce = generate_random_token(24);

    SESSIONS
        .insert_pkce(
            state.clone(),
            pkce.code_verifier,
            nonce.clone(),
            redirect_uri.clone(),
        )
        .await;

    let auth_url = OidcClient::build_authorization_url(
        &discovery.authorization_endpoint,
        client_id,
        &redirect_uri,
        &CONFIG.oidc_scopes,
        &state,
        &nonce,
        &pkce.code_challenge,
    )
    .map_err(|e| {
        (
            StatusCode::INTERNAL_SERVER_ERROR,
            Json(json!({ "error": format!("Failed to build auth URL: {e}") })),
        )
    })?;

    let wants_json = query.json.unwrap_or(false)
        || headers
            .get("accept")
            .and_then(|a| a.to_str().ok())
            .is_some_and(|a| a.contains("application/json") && !a.contains("text/html"));

    if wants_json {
        Ok(Json(json!({
            "auth_url": auth_url,
            "state": state,
            "redirect_uri": redirect_uri,
        }))
        .into_response())
    } else {
        Ok(Redirect::temporary(&auth_url).into_response())
    }
}

pub const CALLBACK_ERROR_CSP: &str = "default-src 'self'; script-src 'none'; style-src 'self' 'unsafe-inline'; font-src 'self' data:; img-src 'self' data: blob:; connect-src 'self'; media-src 'self'; object-src 'none'; base-uri 'self'; form-action 'self'; frame-ancestors 'none';";

pub fn callback_success_csp(nonce: &str) -> String {
    format!(
        "default-src 'self'; script-src 'self' 'nonce-{nonce}'; style-src 'self' 'unsafe-inline'; font-src 'self' data:; img-src 'self' data: blob:; connect-src 'self'; media-src 'self'; object-src 'none'; base-uri 'self'; form-action 'self'; frame-ancestors 'none';"
    )
}

pub fn html_escape(input: &str) -> String {
    let mut escaped = String::with_capacity(input.len());
    for c in input.chars() {
        match c {
            '&' => escaped.push_str("&amp;"),
            '<' => escaped.push_str("&lt;"),
            '>' => escaped.push_str("&gt;"),
            '"' => escaped.push_str("&quot;"),
            '\'' => escaped.push_str("&#x27;"),
            _ => escaped.push(c),
        }
    }
    escaped
}

pub fn safe_json_string(input: &str) -> String {
    serde_json::to_string(input)
        .unwrap_or_else(|_| "\"\"".to_string())
        .replace('<', "\\u003c")
        .replace('>', "\\u003e")
        .replace('&', "\\u0026")
}

fn html_response_with_csp(status: StatusCode, html: String, csp: &str) -> Response {
    let mut response = (status, Html(html)).into_response();
    let headers = response.headers_mut();
    headers.insert(
        CONTENT_TYPE,
        HeaderValue::from_static("text/html; charset=utf-8"),
    );
    if let Ok(val) = HeaderValue::from_str(csp) {
        headers.insert(CONTENT_SECURITY_POLICY, val);
    }
    headers.insert(X_CONTENT_TYPE_OPTIONS, HeaderValue::from_static("nosniff"));
    headers.insert(X_FRAME_OPTIONS, HeaderValue::from_static("DENY"));
    headers.insert(
        REFERRER_POLICY,
        HeaderValue::from_static("strict-origin-when-cross-origin"),
    );
    response
}

fn html_response(status: StatusCode, html: String) -> Response {
    html_response_with_csp(status, html, CALLBACK_ERROR_CSP)
}

pub fn render_callback_success_html_with_nonce(
    username: &str,
    is_admin: bool,
    session_token: &str,
    nonce: &str,
) -> (String, String) {
    let csp = callback_success_csp(nonce);
    let escaped_username = html_escape(username);
    let escaped_token = html_escape(session_token);
    let username_json = safe_json_string(username);
    let token_json = safe_json_string(session_token);
    let (badge_class, badge_text) = if is_admin {
        ("badge badge-admin", "Administrator")
    } else {
        ("badge badge-user", "Standard User")
    };

    let html = format!(
        r#"<!DOCTYPE html>
<html lang="en" data-theme="dark">
<head>
  <meta charset="utf-8">
  <meta name="viewport" content="width=device-width, initial-scale=1.0">
  <meta http-equiv="Content-Security-Policy" content="{csp}">
  <title>Authenticating - DynamicRouter</title>
  <style>
    @font-face {{
      font-family: 'Inter';
      font-style: normal;
      font-weight: 100 900;
      font-display: swap;
      src: url('/fonts/inter.woff2') format('woff2');
    }}
    @font-face {{
      font-family: 'Outfit';
      font-style: normal;
      font-weight: 100 900;
      font-display: swap;
      src: url('/fonts/outfit.woff2') format('woff2');
    }}
    :root {{
      --bg-base: #060913;
      --text-main: #f8fafc;
      --text-muted: #94a3b8;
      
      /* Initial White Lighting Glow */
      --glow-primary: #ffffff;
      --glow-rgb: 255, 255, 255;
      --glow-accent: #e2e8f0;
      --glow-gradient: linear-gradient(135deg, #ffffff 0%, #cbd5e1 100%);
      --glow-shadow: 0 0 35px -5px rgba(255, 255, 255, 0.35);
      
      --glass-bg: rgba(15, 23, 42, 0.7);
      --glass-border: rgba(255, 255, 255, 0.12);
    }}
    
    * {{ box-sizing: border-box; margin: 0; padding: 0; }}
    
    body {{
      min-height: 100vh;
      font-family: 'Inter', system-ui, sans-serif;
      background-color: var(--bg-base);
      background-image: radial-gradient(circle at 50% 30%, #111827 0%, #060913 75%);
      color: var(--text-main);
      display: flex;
      align-items: center;
      justify-content: center;
      padding: 1.5rem;
      overflow: hidden;
      position: relative;
    }}
    
    .ambient-glow {{
      position: fixed;
      width: 550px;
      height: 550px;
      border-radius: 50%;
      filter: blur(120px);
      opacity: 0.22;
      background: var(--glow-primary);
      transition: background 800ms cubic-bezier(0.16, 1, 0.3, 1), transform 800ms ease;
      pointer-events: none;
      z-index: 0;
    }}
    
    .glass-card {{
      position: relative;
      z-index: 1;
      width: 100%;
      max-width: 480px;
      background: var(--glass-bg);
      backdrop-filter: blur(24px);
      -webkit-backdrop-filter: blur(24px);
      border: 1px solid var(--glass-border);
      border-radius: 24px;
      padding: 2.5rem 2rem;
      text-align: center;
      box-shadow: 0 20px 50px rgba(0, 0, 0, 0.6), var(--glow-shadow);
      transition: all 600ms cubic-bezier(0.16, 1, 0.3, 1);
    }}
    
    .status-icon-wrapper {{
      width: 64px;
      height: 64px;
      margin: 0 auto 1.5rem;
      border-radius: 20px;
      display: flex;
      align-items: center;
      justify-content: center;
      font-size: 2rem;
      background: rgba(255, 255, 255, 0.08);
      border: 1px solid rgba(255, 255, 255, 0.15);
      transition: all 600ms ease;
    }}
    
    .spinner {{
      width: 32px;
      height: 32px;
      border: 3px solid rgba(255, 255, 255, 0.2);
      border-top-color: #ffffff;
      border-radius: 50%;
      animation: spin 800ms linear infinite;
    }}
    
    @keyframes spin {{
      to {{ transform: rotate(360deg); }}
    }}
    
    .title {{
      font-family: 'Outfit', sans-serif;
      font-size: 1.5rem;
      font-weight: 700;
      margin-bottom: 0.5rem;
      color: var(--text-main);
    }}
    
    .subtitle {{
      font-size: 0.95rem;
      color: var(--text-muted);
      line-height: 1.5;
    }}
    
    .badge {{
      display: inline-block;
      margin-top: 0.75rem;
      padding: 0.25rem 0.85rem;
      border-radius: 9999px;
      font-size: 0.75rem;
      font-weight: 600;
      letter-spacing: 0.04em;
    }}
    
    .badge-admin {{
      background: rgba(16, 185, 129, 0.15);
      border: 1px solid rgba(16, 185, 129, 0.4);
      color: #34d399;
    }}
    
    .badge-user {{
      background: rgba(255, 255, 255, 0.08);
      border: 1px solid rgba(255, 255, 255, 0.2);
      color: #f8fafc;
    }}
    
    .progress-bar {{
      margin-top: 2rem;
      width: 100%;
      height: 4px;
      background: rgba(255, 255, 255, 0.08);
      border-radius: 9999px;
      overflow: hidden;
      position: relative;
    }}
    
    .progress-fill {{
      height: 100%;
      width: 0%;
      background: var(--glow-gradient);
      border-radius: 9999px;
      transition: width 2500ms linear;
    }}
    
    .redirect-hint {{
      margin-top: 0.75rem;
      font-size: 0.8rem;
      color: var(--text-muted);
    }}
    
    .manual-btn {{
      margin-top: 1.25rem;
      display: inline-block;
      padding: 0.5rem 1.25rem;
      border-radius: 10px;
      font-size: 0.85rem;
      font-weight: 600;
      color: #040810;
      background: var(--glow-gradient);
      border: none;
      cursor: pointer;
      text-decoration: none;
      box-shadow: var(--glow-shadow);
      transition: transform 150ms ease;
    }}
    
    .manual-btn:hover {{
      transform: translateY(-1px);
    }}
  </style>
</head>
<body>
  <div class="ambient-glow" id="glow"></div>
  
  <div class="glass-card" id="card">
    <div class="status-icon-wrapper" id="iconBox">
      <div class="spinner" id="spinner"></div>
    </div>
    <h2 class="title" id="title">Authenticating session...</h2>
    <p class="subtitle" id="subtitle">Verifying security token and permissions...</p>
    <div id="badgeContainer" style="display: none;"><span class="{badge_class}">{badge_text}</span></div>
    
    <div class="progress-bar">
      <div class="progress-fill" id="progress"></div>
    </div>
    <p class="redirect-hint" id="redirectHint">Processing authentication...</p>
  </div>

  <div id="authData" data-username="{escaped_username}" data-token="{escaped_token}" data-admin="{is_admin}" style="display: none;"></div>

  <script nonce="{nonce}">
    (function() {{
      const token = {token_json};
      const username = {username_json};
      
      // Store session token in localStorage for frontend client
      try {{
        localStorage.setItem('dr_api_key', token);
      }} catch (e) {{}}

      // Step 1: Initial White background glow light while processing
      // Step 2: Transition to vibrant green light with success message
      setTimeout(function() {{
        // Switch variables to Emerald Green
        document.documentElement.style.setProperty('--glow-primary', '#10b981');
        document.documentElement.style.setProperty('--glow-rgb', '16, 185, 129');
        document.documentElement.style.setProperty('--glow-accent', '#34d399');
        document.documentElement.style.setProperty('--glow-gradient', 'linear-gradient(135deg, #10b981 0%, #34d399 100%)');
        document.documentElement.style.setProperty('--glow-shadow', '0 0 35px -5px rgba(16, 185, 129, 0.45)');
        document.documentElement.style.setProperty('--glass-border', 'rgba(16, 185, 129, 0.3)');
        
        // Update UI
        const iconBox = document.getElementById('iconBox');
        if (iconBox) {{
          iconBox.textContent = '✓';
          iconBox.style.color = '#34d399';
          iconBox.style.background = 'rgba(16, 185, 129, 0.15)';
          iconBox.style.borderColor = 'rgba(16, 185, 129, 0.4)';
        }}
        
        const titleEl = document.getElementById('title');
        if (titleEl) {{
          titleEl.textContent = 'Login was successful as ' + username;
        }}
        const subEl = document.getElementById('subtitle');
        if (subEl) {{
          subEl.textContent = 'Your identity has been verified. Welcome to DynamicRouter!';
        }}
        const badgeContainer = document.getElementById('badgeContainer');
        if (badgeContainer) {{
          badgeContainer.style.display = 'block';
        }}
        const hintEl = document.getElementById('redirectHint');
        if (hintEl) {{
          hintEl.textContent = 'Redirecting to application in 3 seconds...';
        }}
        
        const progress = document.getElementById('progress');
        if (progress) {{
          progress.style.width = '100%';
        }}
        
        // Redirect after 3 seconds
        setTimeout(function() {{
          window.location.replace('/');
        }}, 2800);
      }}, 600);
    }})();
  </script>
</body>
</html>"#
    );
    (html, csp)
}

pub fn render_callback_success_html(
    username: &str,
    is_admin: bool,
    session_token: &str,
) -> (String, String) {
    let nonce = generate_random_token(16);
    render_callback_success_html_with_nonce(username, is_admin, session_token, &nonce)
}

pub fn render_callback_error_html(error_message: &str) -> String {
    let escaped_message = html_escape(error_message);
    format!(
        r#"<!DOCTYPE html>
<html lang="en" data-theme="dark">
<head>
  <meta charset="utf-8">
  <meta name="viewport" content="width=device-width, initial-scale=1.0">
  <meta http-equiv="Content-Security-Policy" content="{CALLBACK_ERROR_CSP}">
  <title>Authentication Failed - DynamicRouter</title>
  <style>
    @font-face {{
      font-family: 'Inter';
      font-style: normal;
      font-weight: 100 900;
      font-display: swap;
      src: url('/fonts/inter.woff2') format('woff2');
    }}
    @font-face {{
      font-family: 'Outfit';
      font-style: normal;
      font-weight: 100 900;
      font-display: swap;
      src: url('/fonts/outfit.woff2') format('woff2');
    }}
    :root {{
      --bg-base: #060913;
      --text-main: #f8fafc;
      --text-muted: #94a3b8;
      --glow-primary: #f43f5e;
      --glow-gradient: linear-gradient(135deg, #f43f5e 0%, #fb7185 100%);
      --glow-shadow: 0 0 35px -5px rgba(244, 63, 94, 0.4);
      --glass-bg: rgba(15, 23, 42, 0.75);
      --glass-border: rgba(244, 63, 94, 0.3);
    }}
    * {{ box-sizing: border-box; margin: 0; padding: 0; }}
    body {{
      min-height: 100vh;
      font-family: 'Inter', system-ui, sans-serif;
      background: radial-gradient(circle at 50% 30%, #1c1017 0%, #060913 75%);
      color: var(--text-main);
      display: flex;
      align-items: center;
      justify-content: center;
      padding: 1.5rem;
    }}
    .ambient-glow {{
      position: fixed;
      width: 500px;
      height: 500px;
      border-radius: 50%;
      filter: blur(120px);
      opacity: 0.25;
      background: var(--glow-primary);
      pointer-events: none;
    }}
    .glass-card {{
      position: relative;
      z-index: 1;
      width: 100%;
      max-width: 460px;
      background: var(--glass-bg);
      backdrop-filter: blur(24px);
      border: 1px solid var(--glass-border);
      border-radius: 24px;
      padding: 2.5rem 2rem;
      text-align: center;
      box-shadow: 0 20px 50px rgba(0, 0, 0, 0.6), var(--glow-shadow);
    }}
    .icon {{
      width: 64px;
      height: 64px;
      margin: 0 auto 1.5rem;
      border-radius: 20px;
      display: flex;
      align-items: center;
      justify-content: center;
      font-size: 2rem;
      background: rgba(244, 63, 94, 0.15);
      border: 1px solid rgba(244, 63, 94, 0.4);
      color: #f87171;
    }}
    .title {{ font-family: 'Outfit', sans-serif; font-size: 1.4rem; font-weight: 700; margin-bottom: 0.5rem; }}
    .subtitle {{ font-size: 0.9rem; color: #fca5a5; line-height: 1.5; margin-bottom: 1.5rem; word-break: break-word; }}
    .btn {{
      display: inline-block;
      padding: 0.65rem 1.5rem;
      border-radius: 12px;
      font-size: 0.9rem;
      font-weight: 600;
      color: #ffffff;
      background: rgba(255, 255, 255, 0.1);
      border: 1px solid rgba(255, 255, 255, 0.2);
      text-decoration: none;
      transition: background 150ms ease;
    }}
    .btn:hover {{ background: rgba(255, 255, 255, 0.2); }}
  </style>
</head>
<body>
  <div class="ambient-glow"></div>
  <div class="glass-card">
    <div class="icon">⚠️</div>
    <h2 class="title">Authentication Error</h2>
    <p class="subtitle">{escaped_message}</p>
    <a href="/" class="btn">Return to Home</a>
  </div>
</body>
</html>"#
    )
}

pub fn is_cookie_secure(headers: Option<&HeaderMap>, uri: Option<&Uri>) -> bool {
    if std::env::var("COOKIE_SECURE")
        .map(|v| v == "1" || v.eq_ignore_ascii_case("true"))
        .unwrap_or(false)
    {
        return true;
    }

    if CONFIG.tls.is_some() {
        return true;
    }

    if let Some(uri) = uri {
        if uri.scheme_str() == Some("https") {
            return true;
        }
    }

    if let Some(headers) = headers {
        if let Some(proto) = headers.get("x-forwarded-proto").and_then(|v| v.to_str().ok()) {
            if proto.split(',').any(|p| p.trim().eq_ignore_ascii_case("https")) {
                return true;
            }
        }
    }

    false
}

pub fn build_session_cookie(session_token: &str, ttl_secs: i64, secure: bool) -> String {
    let secure_flag = if secure { "; Secure" } else { "" };
    format!("session_token={session_token}; Path=/; HttpOnly; SameSite=Lax{secure_flag}; Max-Age={ttl_secs}")
}

pub fn build_logout_cookie(secure: bool) -> String {
    let secure_flag = if secure { "; Secure" } else { "" };
    format!("session_token=; Path=/; HttpOnly; SameSite=Lax{secure_flag}; Max-Age=0")
}

#[allow(clippy::too_many_lines)]
async fn handle_callback(
    code: &str,
    state: &str,
    is_browser_get: bool,
    headers: &HeaderMap,
    uri: &Uri,
) -> Result<Response, (StatusCode, Json<serde_json::Value>)> {
    let pending = match SESSIONS.take_pkce(state).await {
        Some(p) => p,
        None => {
            if is_browser_get {
                let html = render_callback_error_html(
                    "Invalid or expired state parameter. Please try logging in again.",
                );
                return Ok(html_response(StatusCode::BAD_REQUEST, html));
            }
            return Err((
                StatusCode::BAD_REQUEST,
                Json(json!({ "error": "Invalid or expired state parameter" })),
            ));
        }
    };

    let issuer = CONFIG.oidc_issuer_url.as_deref().unwrap_or_default();
    let discovery_url = CONFIG.oidc_discovery_url.as_deref();
    let client_id = CONFIG.oidc_client_id.as_deref().unwrap_or_default();

    let discovery = match OIDC.get_discovery(issuer, discovery_url).await {
        Ok(d) => d,
        Err(e) => {
            if is_browser_get {
                let html = render_callback_error_html(&format!("OIDC discovery failed: {e}"));
                return Ok(html_response(StatusCode::INTERNAL_SERVER_ERROR, html));
            }
            return Err((
                StatusCode::INTERNAL_SERVER_ERROR,
                Json(json!({ "error": format!("OIDC discovery failed: {e}") })),
            ));
        }
    };

    let token_res = match OIDC
        .exchange_code(
            &discovery.token_endpoint,
            client_id,
            CONFIG.oidc_client_secret.as_ref(),
            code,
            &pending.code_verifier,
            &pending.redirect_uri,
        )
        .await
    {
        Ok(t) => t,
        Err(e) => {
            error!("Token exchange failed: {e}");
            if is_browser_get {
                let html = render_callback_error_html(&format!("Token exchange failed: {e}"));
                return Ok(html_response(StatusCode::BAD_REQUEST, html));
            }
            return Err((
                StatusCode::BAD_REQUEST,
                Json(json!({ "error": format!("Token exchange failed: {e}") })),
            ));
        }
    };

    let mut raw_claims_map = serde_json::Map::new();
    let mut claims = None;
    if let Some(ref id_token) = token_res.id_token
        && let Some(payload) = decode_jwt_payload_unverified(id_token)
    {
        if let Some(obj) = payload.as_object() {
            raw_claims_map.extend(obj.clone());
        }
        claims = Some(extract_claims_from_json(&payload));
    }

    if let Some(ref userinfo_endpoint) = discovery.userinfo_endpoint
        && let Ok((u_claims, u_val)) = OIDC
            .fetch_userinfo_raw(userinfo_endpoint, &token_res.access_token)
            .await
    {
        if let Some(obj) = u_val.as_object() {
            raw_claims_map.extend(obj.clone());
        }
        if let Some(ref mut c) = claims {
            if c.preferred_username.is_none() {
                c.preferred_username = u_claims.preferred_username;
            }
            if c.email.is_none() {
                c.email = u_claims.email;
            }
            if c.name.is_none() {
                c.name = u_claims.name;
            }
            if let (Some(r1), Some(r2)) = (&mut c.roles, u_claims.roles) {
                r1.extend(r2);
            }
            if let (Some(g1), Some(g2)) = (&mut c.groups, u_claims.groups) {
                g1.extend(g2);
            }
        } else {
            claims = Some(u_claims);
        }
    }

    let claims = claims.unwrap_or_default();
    let preferred_username = claims.preferred_username.clone();
    let email = claims.email.clone();
    let name = claims.name.clone();
    let sub = claims.sub.clone();
    let roles = claims.roles.unwrap_or_default();

    let username = preferred_username
        .as_deref()
        .or(email.as_deref())
        .or(sub.as_deref())
        .unwrap_or("oidc_user")
        .to_string();

    // Check admin status against all potential identifier claims
    let config_admin = CONFIG.is_user_admin_by_config(&username)
        || preferred_username
            .as_deref()
            .is_some_and(|u| CONFIG.is_user_admin_by_config(u))
        || email
            .as_deref()
            .is_some_and(|e| CONFIG.is_user_admin_by_config(e))
        || sub
            .as_deref()
            .is_some_and(|s| CONFIG.is_user_admin_by_config(s))
        || name
            .as_deref()
            .is_some_and(|n| CONFIG.is_user_admin_by_config(n));

    // Check admin status against roles (case-insensitively)
    let role_admin = roles.iter().any(|r| {
        let r_clean = r.trim().to_lowercase();
        r_clean == "admin"
            || r_clean == "administrator"
            || CONFIG
                .oidc_admin_roles
                .iter()
                .any(|ar| ar.trim().eq_ignore_ascii_case(r.trim()))
    });

    let existing_db_user = get_user_by_username(&username).await.ok().flatten();

    // 1. Check auto-registration if user does not exist in DB
    if existing_db_user.is_none() && !CONFIG.oidc_auto_register {
        warn!(
            "User '{username}' attempted OIDC login but is not registered and auto-registration is disabled"
        );
        if is_browser_get {
            let html = render_callback_error_html(&format!(
                "User registration is disabled and account '{username}' does not exist. Please contact an administrator."
            ));
            return Ok(html_response(StatusCode::FORBIDDEN, html));
        }
        return Err((
            StatusCode::FORBIDDEN,
            Json(
                json!({ "error": format!("User '{username}' is not registered and auto-registration is disabled") }),
            ),
        ));
    }

    // 2. Check user expiration if user exists in DB
    if let Some(ref db_user) = existing_db_user
        && db_user.is_expired()
    {
        warn!("User '{username}' attempted OIDC login but account has expired");
        if is_browser_get {
            let html = render_callback_error_html(&format!(
                "User account '{username}' has expired. Please contact an administrator."
            ));
            return Ok(html_response(StatusCode::FORBIDDEN, html));
        }
        return Err((
            StatusCode::FORBIDDEN,
            Json(json!({ "error": format!("User account '{username}' has expired") })),
        ));
    }

    let db_admin = existing_db_user.as_ref().is_some_and(|u| u.is_admin);

    let is_admin = db_admin || config_admin || role_admin;

    info!("User '{username}' successfully authenticated via OIDC (is_admin: {is_admin})");

    // Create or update user in database with full admin flag & preserved expires_at
    if let Err(e) = create_user(
        &username,
        existing_db_user
            .as_ref()
            .and_then(|u| u.limit_to_models.as_ref()),
        existing_db_user.as_ref().and_then(|u| u.log_request_body),
        is_admin,
        existing_db_user.as_ref().and_then(|u| u.expires_at),
    )
    .await
    {
        error!("Failed to auto-create/update user in database: {e}");
    }

    let id_groups = claims.groups.clone().unwrap_or_default();
    let rule_ctx = crate::auth::cel::OidcRuleContext {
        sub: sub.clone(),
        name: name.clone(),
        preferred_username: preferred_username.clone(),
        email: email.clone(),
        roles: roles.clone(),
        groups: id_groups,
        claims: serde_json::Value::Object(raw_claims_map),
    };

    let mut session_groups = std::collections::HashSet::new();
    let mut matched_oidc_groups = std::collections::HashSet::new();
    if let Ok(active_rules) = crate::db::group::get_all_active_group_oidc_rules().await {
        for rule in active_rules {
            if let Ok(program) = crate::auth::cel::compile_cel(&rule.cel_expression) {
                match crate::auth::cel::evaluate_cel(&program, &rule_ctx) {
                    Ok(true) => {
                        matched_oidc_groups.insert(rule.group_name.clone());
                        session_groups.insert(rule.group_name);
                    }
                    Ok(false) => {}
                    Err(e) => {
                        warn!(
                            "Error evaluating CEL rule '{}' ({}) for user '{}': {e}",
                            rule.id, rule.cel_expression, username
                        );
                    }
                }
            } else {
                warn!(
                    "Invalid compiled CEL expression for rule '{}': {}",
                    rule.id, rule.cel_expression
                );
            }
        }
    }

    if let Err(e) = crate::db::group::sync_user_oidc_groups(&username, &matched_oidc_groups).await {
        warn!("Failed to persist OIDC groups for user '{username}': {e}");
    }

    if let Ok(active_user_groups) = crate::db::group::get_user_groups(&username).await {
        for g in active_user_groups {
            session_groups.insert(g);
        }
    }

    let ttl_secs = CONFIG.session_ttl_secs;
    let session_token = SESSIONS
        .create_session_with_groups(
            username.clone(),
            email.clone(),
            name.clone(),
            roles.clone(),
            is_admin,
            session_groups.clone(),
            ttl_secs,
        )
        .await;

    info!(
        "User '{username}' successfully authenticated via OIDC (is_admin: {is_admin}, groups: {session_groups:?})"
    );

    let is_secure = is_cookie_secure(Some(headers), Some(uri));
    let cookie_header = build_session_cookie(&session_token, ttl_secs, is_secure);

    if is_browser_get {
        let (html, csp) = render_callback_success_html(&username, is_admin, &session_token);
        let mut response = html_response_with_csp(StatusCode::OK, html, &csp);

        response
            .headers_mut()
            .insert(SET_COOKIE, cookie_header.parse().unwrap());
        Ok(response)
    } else {
        let mut response = Json(json!({
            "token": session_token,
            "user": {
                "username": username,
                "email": email,
                "name": name,
                "is_admin": is_admin,
                "roles": roles.into_iter().collect::<Vec<_>>(),
                "groups": session_groups.into_iter().collect::<Vec<_>>(),
            },
            "expires_in": ttl_secs,
        }))
        .into_response();

        response
            .headers_mut()
            .insert(SET_COOKIE, cookie_header.parse().unwrap());
        Ok(response)
    }
}

async fn auth_callback_get(
    Query(query): Query<CallbackQuery>,
    headers: HeaderMap,
    uri: Uri,
) -> Result<Response, (StatusCode, Json<serde_json::Value>)> {
    if let Some(err) = query.error {
        let desc = query.error_description.unwrap_or_default();
        let html = render_callback_error_html(&format!("OIDC authorization error: {err} ({desc})"));
        return Ok(html_response(StatusCode::BAD_REQUEST, html));
    }

    let code = match query.code {
        Some(c) => c,
        None => {
            let html = render_callback_error_html("Missing code parameter from identity provider.");
            return Ok(html_response(StatusCode::BAD_REQUEST, html));
        }
    };

    let state = match query.state {
        Some(s) => s,
        None => {
            let html =
                render_callback_error_html("Missing state parameter from identity provider.");
            return Ok(html_response(StatusCode::BAD_REQUEST, html));
        }
    };

    handle_callback(&code, &state, true, &headers, &uri).await
}

async fn auth_callback_post(
    headers: HeaderMap,
    uri: Uri,
    Json(payload): Json<CallbackPayload>,
) -> Result<Response, (StatusCode, Json<serde_json::Value>)> {
    handle_callback(&payload.code, &payload.state, false, &headers, &uri).await
}

async fn auth_me(user: AuthUser) -> Json<serde_json::Value> {
    Json(json!({
        "username": user.username,
        "email": user.email,
        "is_admin": user.is_admin,
        "is_token_login": user.is_token_login(),
        "is_cookie_auth": user.is_cookie_auth(),
        "token_hash": user.token_hash,
        "groups": user.groups,
        "models": user.user.as_ref().and_then(|u| u.limit_to_models.clone()),
        "log_request_body": user.user.as_ref().and_then(|u| u.log_request_body),
        "expires_at": user.user.as_ref().and_then(|u| u.expires_at),
        "is_expired": user.user.as_ref().is_some_and(crate::db::user::User::is_expired),
    }))
}

async fn auth_logout(
    user: AuthUser,
    headers: HeaderMap,
    uri: Uri,
) -> Response {
    SESSIONS.remove_session(&user.token).await;
    let mut resp = Json(json!({ "status": "logged_out" })).into_response();
    let is_secure = is_cookie_secure(Some(&headers), Some(&uri));
    let cookie_header = build_logout_cookie(is_secure);
    resp.headers_mut().insert(
        SET_COOKIE,
        cookie_header.parse().unwrap(),
    );
    resp
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_html_escape() {
        assert_eq!(
            html_escape("<script>alert('xss' & \"test\")</script>"),
            "&lt;script&gt;alert(&#x27;xss&#x27; &amp; &quot;test&quot;)&lt;/script&gt;"
        );
        assert_eq!(html_escape("normal text 123"), "normal text 123");
    }

    #[test]
    fn test_safe_json_string() {
        let payload = "</script><script>alert('xss')</script>";
        let encoded = safe_json_string(payload);
        assert!(!encoded.contains("</script>"));
        assert!(!encoded.contains('<'));
        assert!(!encoded.contains('>'));
        assert!(encoded.contains("\\u003c/script\\u003e"));
    }

    #[test]
    fn test_render_callback_error_html_escapes_xss() {
        let payload = "<script>alert('reflected-xss')</script><img src=x onerror=alert(1)>";
        let html = render_callback_error_html(payload);
        assert!(!html.contains(payload));
        assert!(!html.contains("<script>alert"));
        assert!(html.contains("&lt;script&gt;alert(&#x27;reflected-xss&#x27;)&lt;/script&gt;"));
        assert!(html.contains("&lt;img src=x onerror=alert(1)&gt;"));
        assert!(html.contains("script-src 'none'"));
        assert!(!html.contains("script-src 'unsafe-inline'"));
        assert!(!html.contains("script-src 'self' 'unsafe-inline'"));
    }

    #[test]
    fn test_render_callback_success_html_prevents_federated_xss() {
        let evil_username = "admin\"; alert('xss'); // </script><script>alert(2)</script>";
        let token = "test_token_123\"'; <script>";
        let (html, csp) = render_callback_success_html(evil_username, true, token);

        // Ensure no raw unescaped script tag breakout
        assert!(!html.contains("</script><script>alert(2)</script>"));
        assert!(!html.contains("<script>alert(2)"));
        // Ensure CSP uses nonce and has no unsafe-inline in script-src
        assert!(csp.contains("script-src 'self' 'nonce-"));
        assert!(!csp.contains("script-src 'self' 'unsafe-inline'"));
        // Ensure script tag has nonce attribute
        assert!(html.contains("<script nonce=\""));
        // Ensure no dangerous innerHTML usage for dynamic username or badge
        assert!(!html.contains(".innerHTML = '"));
    }

    #[test]
    fn test_is_valid_host_against() {
        assert!(is_valid_host_against("localhost", "0.0.0.0"));
        assert!(is_valid_host_against("127.0.0.1", "0.0.0.0"));
        assert!(is_valid_host_against("::1", "0.0.0.0"));
        assert!(is_valid_host_against("[::1]", "0.0.0.0"));
        assert!(is_valid_host_against("0.0.0.0", "0.0.0.0"));
        assert!(is_valid_host_against("::", "0.0.0.0"));
        assert!(is_valid_host_against("myrouter.internal", "myrouter.internal"));
        assert!(is_valid_host_against("MYROUTER.INTERNAL", "myrouter.internal"));

        assert!(!is_valid_host_against("attacker.com", "0.0.0.0"));
        assert!(!is_valid_host_against("evil.com", "myrouter.internal"));
        assert!(!is_valid_host_against("localhost.attacker.com", "0.0.0.0"));
        assert!(!is_valid_host_against("127.0.0.1.attacker.com", "0.0.0.0"));
    }

    #[test]
    fn test_extract_host_from_header() {
        assert_eq!(extract_host_from_header("localhost:3000").as_deref(), Some("localhost"));
        assert_eq!(extract_host_from_header("localhost").as_deref(), Some("localhost"));
        assert_eq!(extract_host_from_header("127.0.0.1:8080").as_deref(), Some("127.0.0.1"));
        assert_eq!(extract_host_from_header("[::1]:3000").as_deref(), Some("[::1]"));
        assert_eq!(extract_host_from_header("attacker.com").as_deref(), Some("attacker.com"));

        assert_eq!(extract_host_from_header("evil.com/callback"), None);
        assert_eq!(extract_host_from_header("evil.com\\callback"), None);
        assert_eq!(extract_host_from_header("user@evil.com"), None);
        assert_eq!(extract_host_from_header("evil.com:notaport"), None);
        assert_eq!(extract_host_from_header(""), None);
        assert_eq!(extract_host_from_header("   "), None);
    }

    #[test]
    fn test_validate_redirect_uri_with_configured() {
        let configured = "https://auth.company.com/auth/callback";

        // Exact match
        assert!(validate_redirect_uri_with_config(
            "https://auth.company.com/auth/callback",
            Some(configured),
            "0.0.0.0"
        ).is_ok());

        // Matching origin and ending with /auth/callback
        assert!(validate_redirect_uri_with_config(
            "https://auth.company.com/subpath/auth/callback",
            Some(configured),
            "0.0.0.0"
        ).is_ok());

        // External attacker redirect URI rejected
        assert!(validate_redirect_uri_with_config(
            "https://attacker.com/auth/callback",
            Some(configured),
            "0.0.0.0"
        ).is_err());

        // Origin scheme mismatch (http vs https) rejected
        assert!(validate_redirect_uri_with_config(
            "http://auth.company.com/auth/callback",
            Some(configured),
            "0.0.0.0"
        ).is_err());

        // Origin port mismatch rejected
        assert!(validate_redirect_uri_with_config(
            "https://auth.company.com:8443/auth/callback",
            Some(configured),
            "0.0.0.0"
        ).is_err());

        // Path not ending with /auth/callback rejected
        assert!(validate_redirect_uri_with_config(
            "https://auth.company.com/steal_code",
            Some(configured),
            "0.0.0.0"
        ).is_err());

        // Fragment component rejected
        assert!(validate_redirect_uri_with_config(
            "https://auth.company.com/auth/callback#token=123",
            Some(configured),
            "0.0.0.0"
        ).is_err());

        // Invalid URI scheme rejected
        assert!(validate_redirect_uri_with_config(
            "javascript:alert(1)",
            Some(configured),
            "0.0.0.0"
        ).is_err());
    }

    #[test]
    fn test_validate_redirect_uri_unconfigured_fallback() {
        // Valid local hosts allowed when ending with /auth/callback
        assert!(validate_redirect_uri_with_config(
            "http://localhost:3000/auth/callback",
            None,
            "0.0.0.0"
        ).is_ok());
        assert!(validate_redirect_uri_with_config(
            "http://127.0.0.1:3000/auth/callback",
            None,
            "0.0.0.0"
        ).is_ok());
        assert!(validate_redirect_uri_with_config(
            "http://[::1]:3000/auth/callback",
            None,
            "0.0.0.0"
        ).is_ok());
        assert!(validate_redirect_uri_with_config(
            "https://router.internal/auth/callback",
            None,
            "router.internal"
        ).is_ok());

        // External redirect URIs rejected
        assert!(validate_redirect_uri_with_config(
            "https://attacker.com/auth/callback",
            None,
            "0.0.0.0"
        ).is_err());
        assert!(validate_redirect_uri_with_config(
            "https://evil.com/auth/callback",
            None,
            "router.internal"
        ).is_err());

        // Path not ending with /auth/callback rejected
        assert!(validate_redirect_uri_with_config(
            "http://localhost:3000/api/steal",
            None,
            "0.0.0.0"
        ).is_err());
    }

    #[test]
    fn test_resolve_and_validate_redirect_uri() {
        let uri: Uri = "/auth/login".parse().unwrap();

        // 1. Valid query redirect_uri when configured
        let mut headers = HeaderMap::new();
        headers.insert("host", "localhost:3000".parse().unwrap());
        let res = resolve_and_validate_redirect_uri(
            Some("https://trusted.org/auth/callback"),
            Some("https://trusted.org/auth/callback"),
            &headers,
            &uri,
        );
        assert_eq!(res.unwrap(), "https://trusted.org/auth/callback");

        // 2. Untrusted query redirect_uri rejected
        let res_evil = resolve_and_validate_redirect_uri(
            Some("https://attacker.com/auth/callback"),
            Some("https://trusted.org/auth/callback"),
            &headers,
            &uri,
        );
        assert!(res_evil.is_err());
        assert_eq!(res_evil.unwrap_err().0, StatusCode::BAD_REQUEST);

        // 3. Fallback to configured oidc_redirect_uri when query is None
        let res_conf = resolve_and_validate_redirect_uri(
            None,
            Some("https://trusted.org/auth/callback"),
            &headers,
            &uri,
        );
        assert_eq!(res_conf.unwrap(), "https://trusted.org/auth/callback");

        // 4. Fallback to valid Host header when unconfigured
        let res_host = resolve_and_validate_redirect_uri(
            None,
            None,
            &headers,
            &uri,
        );
        assert_eq!(res_host.unwrap(), "http://localhost:3000/auth/callback");

        // 5. Fallback with untrusted Host header rejected
        let mut evil_headers = HeaderMap::new();
        evil_headers.insert("host", "attacker.com".parse().unwrap());
        let res_evil_host = resolve_and_validate_redirect_uri(
            None,
            None,
            &evil_headers,
            &uri,
        );
        assert!(res_evil_host.is_err());
        assert_eq!(res_evil_host.unwrap_err().0, StatusCode::BAD_REQUEST);
    }

    #[test]
    fn test_is_cookie_secure_and_cookie_generation() {
        let https_uri: Uri = "https://example.com/auth/callback".parse().unwrap();
        let http_uri: Uri = "http://example.com/auth/callback".parse().unwrap();

        // 1. HTTPS scheme in Uri -> secure
        assert!(is_cookie_secure(None, Some(&https_uri)));

        // 2. HTTP scheme without headers -> not secure (assuming TLS not configured in test)
        if CONFIG.tls.is_none() && std::env::var("COOKIE_SECURE").is_err() {
            assert!(!is_cookie_secure(None, Some(&http_uri)));
        }

        // 3. X-Forwarded-Proto: https -> secure
        let mut fwd_headers = HeaderMap::new();
        fwd_headers.insert("x-forwarded-proto", "https".parse().unwrap());
        assert!(is_cookie_secure(Some(&fwd_headers), Some(&http_uri)));

        // Multi-hop X-Forwarded-Proto containing https
        let mut multi_fwd = HeaderMap::new();
        multi_fwd.insert("x-forwarded-proto", "http, https".parse().unwrap());
        assert!(is_cookie_secure(Some(&multi_fwd), Some(&http_uri)));

        // 4. COOKIE_SECURE environment variable
        unsafe {
            std::env::set_var("COOKIE_SECURE", "1");
        }
        assert!(is_cookie_secure(None, Some(&http_uri)));
        unsafe {
            std::env::remove_var("COOKIE_SECURE");
        }

        // 5. build_session_cookie output format
        let cookie_sec = build_session_cookie("tok123", 3600, true);
        assert_eq!(
            cookie_sec,
            "session_token=tok123; Path=/; HttpOnly; SameSite=Lax; Secure; Max-Age=3600"
        );
        let cookie_insec = build_session_cookie("tok123", 3600, false);
        assert_eq!(
            cookie_insec,
            "session_token=tok123; Path=/; HttpOnly; SameSite=Lax; Max-Age=3600"
        );

        // 6. build_logout_cookie output format
        let logout_sec = build_logout_cookie(true);
        assert_eq!(
            logout_sec,
            "session_token=; Path=/; HttpOnly; SameSite=Lax; Secure; Max-Age=0"
        );
        let logout_insec = build_logout_cookie(false);
        assert_eq!(
            logout_insec,
            "session_token=; Path=/; HttpOnly; SameSite=Lax; Max-Age=0"
        );
    }
}
