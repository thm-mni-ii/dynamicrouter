use crate::auth::session::SESSIONS;
use crate::config::CONFIG;
use crate::db::user::{
    User, create_user, get_user_and_token_by_token_hash, get_user_by_username, hash_token,
};
use axum::Json;
use axum::extract::FromRequestParts;
use axum::http::request::Parts;
use axum::http::{StatusCode, header};
use axum::response::{IntoResponse, Response};
use serde::{Deserialize, Serialize};
use serde_json::json;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum AuthKind {
    Session,
    Token,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct AuthUser {
    pub username: String,
    pub email: Option<String>,
    pub is_admin: bool,
    pub user: Option<User>,
    pub token: String,
    pub auth_kind: AuthKind,
    pub token_hash: Option<String>,
    pub groups: Vec<String>,
    #[serde(default)]
    pub is_cookie_auth: bool,
}

impl AuthUser {
    pub fn is_token_login(&self) -> bool {
        self.auth_kind == AuthKind::Token
    }

    pub fn is_cookie_auth(&self) -> bool {
        self.is_cookie_auth
    }
}

#[derive(Debug, Clone)]
pub struct AdminUser(pub AuthUser);

impl std::ops::Deref for AdminUser {
    type Target = AuthUser;

    fn deref(&self) -> &Self::Target {
        &self.0
    }
}

pub enum AuthError {
    MissingToken,
    InvalidToken,
    Forbidden(String),
}

impl IntoResponse for AuthError {
    fn into_response(self) -> Response {
        let (status, message) = match self {
            AuthError::MissingToken => (
                StatusCode::UNAUTHORIZED,
                "Missing authorization token".to_string(),
            ),
            AuthError::InvalidToken => (
                StatusCode::UNAUTHORIZED,
                "Invalid or expired token".to_string(),
            ),
            AuthError::Forbidden(msg) => (StatusCode::FORBIDDEN, msg),
        };

        (status, Json(json!({ "error": message }))).into_response()
    }
}

pub fn extract_client_ip_with_proxies(
    parts: &Parts,
    trusted_proxies: &[ipnet::IpNet],
) -> Option<std::net::IpAddr> {
    let peer_ip = parts
        .extensions
        .get::<axum::extract::ConnectInfo<std::net::SocketAddr>>()
        .map(|ci| ci.ip().to_canonical());

    let is_trusted = match peer_ip {
        Some(ip) => trusted_proxies.iter().any(|net| net.contains(&ip)),
        None => false,
    };

    if is_trusted {
        if let Some(forwarded_for) = parts
            .headers
            .get("x-forwarded-for")
            .and_then(|h| h.to_str().ok())
        {
            if let Some(first_ip) = forwarded_for.split(',').next() {
                let trimmed = first_ip.trim();
                if let Ok(ip) = trimmed.parse::<std::net::IpAddr>() {
                    return Some(ip.to_canonical());
                }
            }
        }

        if let Some(real_ip) = parts.headers.get("x-real-ip").and_then(|h| h.to_str().ok()) {
            let trimmed = real_ip.trim();
            if let Ok(ip) = trimmed.parse::<std::net::IpAddr>() {
                return Some(ip.to_canonical());
            }
        }
    }

    peer_ip
}

pub fn extract_client_ip(parts: &Parts) -> Option<std::net::IpAddr> {
    extract_client_ip_with_proxies(parts, &CONFIG.trusted_proxies)
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ExtractedAuth {
    pub token: String,
    pub is_cookie: bool,
}

pub fn is_mutating_method(method: &axum::http::Method) -> bool {
    matches!(
        *method,
        axum::http::Method::POST
            | axum::http::Method::PUT
            | axum::http::Method::DELETE
            | axum::http::Method::PATCH
    )
}

pub fn has_anti_csrf_protection(parts: &Parts) -> bool {
    // 1. Common anti-CSRF custom headers
    const CSRF_HEADERS: &[&str] = &[
        "x-requested-with",
        "x-csrf-token",
        "x-xsrf-token",
        "x-csrftoken",
        "x-dynamicrouter-csrf",
    ];

    for &header_name in CSRF_HEADERS {
        if let Some(val) = parts.headers.get(header_name).and_then(|v| v.to_str().ok()) {
            if !val.trim().is_empty() {
                return true;
            }
        }
    }

    // 2. Check Sec-Fetch-Site header (same-origin or same-site)
    if let Some(val) = parts
        .headers
        .get("sec-fetch-site")
        .and_then(|v| v.to_str().ok())
    {
        let site = val.trim().to_ascii_lowercase();
        if site == "same-origin" || site == "same-site" {
            return true;
        }
    }

    false
}

pub fn extract_token_from_parts(parts: &Parts) -> Option<ExtractedAuth> {
    if let Some(auth_header) = parts
        .headers
        .get(header::AUTHORIZATION)
        .and_then(|h| h.to_str().ok())
    {
        let token = if let Some(token) = auth_header.strip_prefix("Bearer ") {
            token.trim().to_string()
        } else {
            auth_header.trim().to_string()
        };
        if !token.is_empty() {
            return Some(ExtractedAuth {
                token,
                is_cookie: false,
            });
        }
    }

    if let Some(cookie_header) = parts
        .headers
        .get(header::COOKIE)
        .and_then(|h| h.to_str().ok())
    {
        for cookie in cookie_header.split(';') {
            let cookie = cookie.trim();
            if let Some(val) = cookie.strip_prefix("session_token=") {
                let token = val.trim().to_string();
                if !token.is_empty() {
                    return Some(ExtractedAuth {
                        token,
                        is_cookie: true,
                    });
                }
            }
            if let Some(val) = cookie.strip_prefix("token=") {
                let token = val.trim().to_string();
                if !token.is_empty() {
                    return Some(ExtractedAuth {
                        token,
                        is_cookie: true,
                    });
                }
            }
        }
    }

    None
}

impl<S: Send + Sync> FromRequestParts<S> for AuthUser {
    type Rejection = AuthError;

    async fn from_request_parts(parts: &mut Parts, _state: &S) -> Result<Self, Self::Rejection> {
        let Some(extracted) = extract_token_from_parts(parts) else {
            return Err(AuthError::MissingToken);
        };

        if extracted.token.trim().is_empty() {
            return Err(AuthError::MissingToken);
        }

        if extracted.is_cookie && is_mutating_method(&parts.method) && !has_anti_csrf_protection(parts) {
            return Err(AuthError::Forbidden(
                "Missing anti-CSRF header for cookie-authenticated mutation".to_string(),
            ));
        }

        let raw_token = extracted.token;
        let is_cookie_auth = extracted.is_cookie;
        let client_ip = extract_client_ip(parts);

        // 1. Check in active session store (OIDC PKCE login session)
        if let Some(session) = SESSIONS.get_session(&raw_token).await {
            let mut db_user = get_user_by_username(&session.username).await.ok().flatten();

            if db_user.is_none() {
                if CONFIG.oidc_auto_register {
                    let is_admin = session.is_admin
                        || CONFIG.is_user_admin_by_config(&session.username)
                        || session
                            .email
                            .as_deref()
                            .is_some_and(|e| CONFIG.is_user_admin_by_config(e));
                    let _ = create_user(
                        &session.username,
                        None,
                        None,
                        is_admin,
                        None,
                    )
                    .await;
                    db_user = get_user_by_username(&session.username).await.ok().flatten();
                }

                if db_user.is_none() {
                    SESSIONS.remove_session(&raw_token).await;
                    return Err(AuthError::Forbidden(format!(
                        "User account '{}' does not exist or has been deleted",
                        session.username
                    )));
                }
            }

            if db_user.as_ref().is_some_and(User::is_expired) {
                return Err(AuthError::Forbidden(format!(
                    "User account '{}' has expired",
                    session.username
                )));
            }

            let is_admin = session.is_admin
                || db_user.as_ref().is_some_and(|u| u.is_admin)
                || CONFIG.is_user_admin_by_config(&session.username)
                || session
                    .email
                    .as_deref()
                    .is_some_and(|e| CONFIG.is_user_admin_by_config(e));

            let mut groups: Vec<String> = session.groups.into_iter().collect();
            if let Ok(user_groups) = crate::db::group::get_user_groups(&session.username).await {
                for ug in user_groups {
                    if !groups.contains(&ug) {
                        groups.push(ug);
                    }
                }
            }
            groups.sort();

            return Ok(AuthUser {
                username: session.username,
                email: session.email,
                is_admin,
                user: db_user,
                token: raw_token,
                auth_kind: AuthKind::Session,
                token_hash: None,
                groups,
                is_cookie_auth,
            });
        }

        // 2. Check in database user_tokens (hash of normalized bearer token)
        let token_hash = hash_token(&raw_token);
        if let Ok(Some((user, user_token))) = get_user_and_token_by_token_hash(&token_hash).await {
            if user.is_expired() {
                return Err(AuthError::Forbidden(format!(
                    "User account '{}' has expired",
                    user.username
                )));
            }
            if user_token.is_expired() {
                return Err(AuthError::Forbidden("Token has expired".to_string()));
            }
            if !user_token.is_ip_allowed(client_ip) {
                return Err(AuthError::Forbidden(format!(
                    "Client IP {:?} is not allowed for this token",
                    client_ip
                )));
            }
            let groups = crate::db::group::get_user_groups(&user.username)
                .await
                .unwrap_or_default();
            // Token authentication does not allow any admin actions
            return Ok(AuthUser {
                username: user.username.clone(),
                email: None,
                is_admin: false,
                user: Some(user),
                token: raw_token,
                auth_kind: AuthKind::Token,
                token_hash: Some(user_token.token_hash),
                groups,
                is_cookie_auth,
            });
        }

        Err(AuthError::InvalidToken)
    }
}

impl<S: Send + Sync> FromRequestParts<S> for AdminUser {
    type Rejection = AuthError;

    async fn from_request_parts(parts: &mut Parts, state: &S) -> Result<Self, Self::Rejection> {
        let auth_user = AuthUser::from_request_parts(parts, state).await?;
        if auth_user.is_token_login() {
            return Err(AuthError::Forbidden(
                "Admin actions cannot be performed using API token authentication. Please log in via SSO/session.".to_string(),
            ));
        }
        if auth_user.is_admin {
            Ok(AdminUser(auth_user))
        } else {
            Err(AuthError::Forbidden(
                "Administrator privileges required to access this resource".to_string(),
            ))
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use axum::http::Request;
    use std::net::{IpAddr, Ipv4Addr, SocketAddr};

    #[test]
    fn test_extract_client_ip_trusted_proxy() {
        let trusted = vec!["127.0.0.1/32".parse::<ipnet::IpNet>().unwrap()];

        // Trusted proxy forwarding X-Forwarded-For
        let req = Request::builder()
            .header("X-Forwarded-For", "203.0.113.195, 70.41.3.18")
            .extension(axum::extract::ConnectInfo(SocketAddr::from(([127, 0, 0, 1], 12345))))
            .body(())
            .unwrap();
        let (parts, _) = req.into_parts();
        assert_eq!(
            extract_client_ip_with_proxies(&parts, &trusted),
            Some(IpAddr::V4(Ipv4Addr::new(203, 0, 113, 195)))
        );

        // Trusted proxy forwarding X-Real-IP
        let req = Request::builder()
            .header("X-Real-IP", "198.51.100.1")
            .extension(axum::extract::ConnectInfo(SocketAddr::from(([127, 0, 0, 1], 12345))))
            .body(())
            .unwrap();
        let (parts, _) = req.into_parts();
        assert_eq!(
            extract_client_ip_with_proxies(&parts, &trusted),
            Some(IpAddr::V4(Ipv4Addr::new(198, 51, 100, 1)))
        );

        // Trusted proxy without headers -> returns proxy peer IP
        let req = Request::builder()
            .extension(axum::extract::ConnectInfo(SocketAddr::from(([127, 0, 0, 1], 12345))))
            .body(())
            .unwrap();
        let (parts, _) = req.into_parts();
        assert_eq!(
            extract_client_ip_with_proxies(&parts, &trusted),
            Some(IpAddr::V4(Ipv4Addr::new(127, 0, 0, 1)))
        );
    }

    #[test]
    fn test_extract_client_ip_untrusted_peer_ignores_spoofed_headers() {
        let trusted = vec!["127.0.0.1/32".parse::<ipnet::IpNet>().unwrap()];

        // Untrusted peer spoofing X-Forwarded-For -> ignored, peer IP returned
        let req = Request::builder()
            .header("X-Forwarded-For", "192.168.1.100")
            .header("X-Real-IP", "192.168.1.100")
            .extension(axum::extract::ConnectInfo(SocketAddr::from(([198, 51, 100, 5], 54321))))
            .body(())
            .unwrap();
        let (parts, _) = req.into_parts();
        assert_eq!(
            extract_client_ip_with_proxies(&parts, &trusted),
            Some(IpAddr::V4(Ipv4Addr::new(198, 51, 100, 5)))
        );
    }

    #[test]
    fn test_extract_client_ip_no_connect_info() {
        let trusted = vec!["127.0.0.1/32".parse::<ipnet::IpNet>().unwrap()];

        let req = Request::builder()
            .header("X-Forwarded-For", "192.168.1.100")
            .body(())
            .unwrap();
        let (parts, _) = req.into_parts();
        assert_eq!(extract_client_ip_with_proxies(&parts, &trusted), None);
    }

    #[test]
    fn test_extract_token_from_parts_bearer_vs_cookie() {
        // Bearer token only
        let req = Request::builder()
            .header(header::AUTHORIZATION, "Bearer my_secret_bearer")
            .body(())
            .unwrap();
        let (parts, _) = req.into_parts();
        let extracted = extract_token_from_parts(&parts).unwrap();
        assert_eq!(extracted.token, "my_secret_bearer");
        assert!(!extracted.is_cookie);

        // Raw token in Authorization header
        let req = Request::builder()
            .header(header::AUTHORIZATION, "raw_secret_token")
            .body(())
            .unwrap();
        let (parts, _) = req.into_parts();
        let extracted = extract_token_from_parts(&parts).unwrap();
        assert_eq!(extracted.token, "raw_secret_token");
        assert!(!extracted.is_cookie);

        // Cookie session_token
        let req = Request::builder()
            .header(header::COOKIE, "other=val; session_token=sess_token_123; foo=bar")
            .body(())
            .unwrap();
        let (parts, _) = req.into_parts();
        let extracted = extract_token_from_parts(&parts).unwrap();
        assert_eq!(extracted.token, "sess_token_123");
        assert!(extracted.is_cookie);

        // Cookie token
        let req = Request::builder()
            .header(header::COOKIE, "token=api_token_456")
            .body(())
            .unwrap();
        let (parts, _) = req.into_parts();
        let extracted = extract_token_from_parts(&parts).unwrap();
        assert_eq!(extracted.token, "api_token_456");
        assert!(extracted.is_cookie);

        // Authorization header takes precedence over cookie
        let req = Request::builder()
            .header(header::AUTHORIZATION, "Bearer bearer_wins")
            .header(header::COOKIE, "session_token=cookie_ignored")
            .body(())
            .unwrap();
        let (parts, _) = req.into_parts();
        let extracted = extract_token_from_parts(&parts).unwrap();
        assert_eq!(extracted.token, "bearer_wins");
        assert!(!extracted.is_cookie);
    }

    #[test]
    fn test_is_mutating_method() {
        use axum::http::Method;
        assert!(!is_mutating_method(&Method::GET));
        assert!(!is_mutating_method(&Method::HEAD));
        assert!(!is_mutating_method(&Method::OPTIONS));
        assert!(!is_mutating_method(&Method::TRACE));

        assert!(is_mutating_method(&Method::POST));
        assert!(is_mutating_method(&Method::PUT));
        assert!(is_mutating_method(&Method::DELETE));
        assert!(is_mutating_method(&Method::PATCH));
    }

    #[test]
    fn test_has_anti_csrf_protection() {
        // No headers -> false
        let req = Request::builder().body(()).unwrap();
        let (parts, _) = req.into_parts();
        assert!(!has_anti_csrf_protection(&parts));

        // X-Requested-With
        let req = Request::builder()
            .header("X-Requested-With", "XMLHttpRequest")
            .body(())
            .unwrap();
        let (parts, _) = req.into_parts();
        assert!(has_anti_csrf_protection(&parts));

        // X-CSRF-Token
        let req = Request::builder()
            .header("X-CSRF-Token", "csrf-token-abc")
            .body(())
            .unwrap();
        let (parts, _) = req.into_parts();
        assert!(has_anti_csrf_protection(&parts));

        // X-DynamicRouter-CSRF
        let req = Request::builder()
            .header("X-DynamicRouter-CSRF", "1")
            .body(())
            .unwrap();
        let (parts, _) = req.into_parts();
        assert!(has_anti_csrf_protection(&parts));

        // Sec-Fetch-Site: same-origin
        let req = Request::builder()
            .header("Sec-Fetch-Site", "same-origin")
            .body(())
            .unwrap();
        let (parts, _) = req.into_parts();
        assert!(has_anti_csrf_protection(&parts));

        // Sec-Fetch-Site: same-site
        let req = Request::builder()
            .header("Sec-Fetch-Site", "same-site")
            .body(())
            .unwrap();
        let (parts, _) = req.into_parts();
        assert!(has_anti_csrf_protection(&parts));

        // Sec-Fetch-Site: cross-site -> false
        let req = Request::builder()
            .header("Sec-Fetch-Site", "cross-site")
            .body(())
            .unwrap();
        let (parts, _) = req.into_parts();
        assert!(!has_anti_csrf_protection(&parts));

        // Empty header value -> false
        let req = Request::builder()
            .header("X-Requested-With", "   ")
            .body(())
            .unwrap();
        let (parts, _) = req.into_parts();
        assert!(!has_anti_csrf_protection(&parts));
    }
}
