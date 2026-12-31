use std::{collections::HashMap, net::IpAddr, sync::Arc};

use anyhow::{Result, ensure};
use axum::{
    extract::{Query, State},
    http::{HeaderMap, HeaderValue, Request, StatusCode, Uri, header},
    middleware::Next,
    response::{IntoResponse as _, Redirect, Response},
};
use sha2::{Digest as _, Sha256};

const SESSION_COOKIE: &str = "zed_web_session";
const SESSION_LIFETIME_SECONDS: u32 = 30 * 24 * 60 * 60;

/// Decides which requests may reach the workspace. Without a token, all of them may.
pub struct Authentication {
    credentials: Option<Credentials>,
}

struct Credentials {
    token: String,
    /// Derived from the token, so that sessions survive a restart but end when the token changes.
    session: String,
}

impl Authentication {
    pub fn new(token: Option<String>) -> Result<Self> {
        let credentials = token
            .map(|token| {
                ensure!(!token.trim().is_empty(), "the auth token must not be empty");
                let digest = Sha256::digest(format!("zed_web_server session\0{token}"));
                let session = digest.iter().map(|byte| format!("{byte:02x}")).collect();
                Ok(Credentials { token, session })
            })
            .transpose()?;
        Ok(Self { credentials })
    }

    pub fn is_required(&self) -> bool {
        self.credentials.is_some()
    }

    fn is_authorized(&self, headers: &HeaderMap) -> bool {
        let Some(credentials) = &self.credentials else {
            return true;
        };
        let bearer_token = headers
            .get(header::AUTHORIZATION)
            .and_then(|value| value.to_str().ok())
            .and_then(|value| value.split_once(' '))
            .filter(|(scheme, _)| scheme.eq_ignore_ascii_case("bearer"))
            .map(|(_, token)| token.trim());
        if bearer_token.is_some_and(|token| secrets_match(token, &credentials.token)) {
            return true;
        }
        headers
            .get_all(header::COOKIE)
            .iter()
            .filter_map(|value| value.to_str().ok())
            .flat_map(|cookies| cookies.split(';'))
            .filter_map(|cookie| cookie.trim().split_once('='))
            .any(|(name, value)| {
                name == SESSION_COOKIE && secrets_match(value, &credentials.session)
            })
    }

    fn session_cookie(&self, headers: &HeaderMap) -> Option<HeaderValue> {
        let session = &self.credentials.as_ref()?.session;
        let is_https = headers
            .get("x-forwarded-proto")
            .and_then(|value| value.to_str().ok())
            .and_then(|protocols| protocols.split(',').next())
            .is_some_and(|protocol| protocol.trim().eq_ignore_ascii_case("https"));
        let secure = if is_https { "; Secure" } else { "" };
        HeaderValue::from_str(&format!(
            "{SESSION_COOKIE}={session}; Path=/; Max-Age={SESSION_LIFETIME_SECONDS}; HttpOnly; \
             SameSite=Strict{secure}"
        ))
        .ok()
    }
}

/// Compares digests, so that the time taken reveals nothing about the expected secret.
fn secrets_match(actual: &str, expected: &str) -> bool {
    Sha256::digest(actual) == Sha256::digest(expected)
}

pub async fn require_authentication<B>(
    State(authentication): State<Arc<Authentication>>,
    request: Request<B>,
    next: Next<B>,
) -> Response {
    if authentication.is_authorized(request.headers()) {
        next.run(request).await
    } else {
        (
            StatusCode::UNAUTHORIZED,
            [(header::WWW_AUTHENTICATE, "Bearer")],
            "Open /?token=<TOKEN> to sign in",
        )
            .into_response()
    }
}

/// Rejects WebSocket connections from other sites, which browsers would otherwise allow.
pub async fn require_same_origin<B>(request: Request<B>, next: Next<B>) -> Response {
    if is_same_origin(request.headers()) {
        next.run(request).await
    } else {
        (StatusCode::FORBIDDEN, "The Origin does not match the Host").into_response()
    }
}

/// Without authentication, a site could point its own host name at this server to pass the origin
/// check. Only hosts that such a site cannot control are accepted.
pub async fn require_trusted_host<B>(
    State(authentication): State<Arc<Authentication>>,
    request: Request<B>,
    next: Next<B>,
) -> Response {
    if authentication.is_required() || host(request.headers()).is_some_and(is_trusted_host) {
        next.run(request).await
    } else {
        (
            StatusCode::FORBIDDEN,
            "Start zed_web_server with --auth-token to use this host name",
        )
            .into_response()
    }
}

/// Exchanges `/?token=<TOKEN>` for a session cookie, and removes the token from the address bar.
/// The rest of the query, such as `folder`, stays.
pub async fn sign_in_from_root<B>(
    State(authentication): State<Arc<Authentication>>,
    request: Request<B>,
    next: Next<B>,
) -> Response {
    if authentication.is_required()
        && request.uri().path() == "/"
        && let Some(token) = token_from_query(request.uri())
    {
        let query = query_without_token(request.uri());
        let location = if query.is_empty() {
            "/".to_string()
        } else {
            format!("/?{query}")
        };
        sign_in(
            &authentication,
            request.headers(),
            &token,
            Redirect::to(&location).into_response(),
        )
    } else {
        next.run(request).await
    }
}

/// Exchanges `/api/auth?token=<TOKEN>` or a bearer token for a session cookie.
pub async fn sign_in_from_api(
    State(authentication): State<Arc<Authentication>>,
    uri: Uri,
    headers: HeaderMap,
) -> Response {
    let success = StatusCode::NO_CONTENT.into_response();
    match token_from_query(&uri) {
        Some(token) => sign_in(&authentication, &headers, &token, success),
        None if authentication.is_authorized(&headers) => {
            with_session_cookie(&authentication, &headers, success)
        }
        None => (StatusCode::UNAUTHORIZED, "Missing token").into_response(),
    }
}

fn sign_in(
    authentication: &Authentication,
    headers: &HeaderMap,
    token: &str,
    success: Response,
) -> Response {
    let is_valid = authentication
        .credentials
        .as_ref()
        .is_none_or(|credentials| secrets_match(token, &credentials.token));
    if is_valid {
        with_session_cookie(authentication, headers, success)
    } else {
        (StatusCode::UNAUTHORIZED, "Invalid token").into_response()
    }
}

fn with_session_cookie(
    authentication: &Authentication,
    headers: &HeaderMap,
    mut response: Response,
) -> Response {
    if let Some(cookie) = authentication.session_cookie(headers) {
        response.headers_mut().insert(header::SET_COOKIE, cookie);
    }
    response
        .headers_mut()
        .insert(header::CACHE_CONTROL, HeaderValue::from_static("no-store"));
    response
}

fn token_from_query(uri: &Uri) -> Option<String> {
    let Query(mut parameters) = Query::<HashMap<String, String>>::try_from_uri(uri).ok()?;
    parameters.remove("token")
}

fn query_without_token(uri: &Uri) -> String {
    uri.query()
        .unwrap_or_default()
        .split('&')
        .filter(|parameter| !parameter.is_empty() && !parameter.starts_with("token="))
        .collect::<Vec<_>>()
        .join("&")
}

fn host(headers: &HeaderMap) -> Option<&str> {
    headers.get(header::HOST)?.to_str().ok()
}

fn is_same_origin(headers: &HeaderMap) -> bool {
    // Browsers always send an origin when opening a WebSocket. Other clients aren't exposed to
    // cross-site requests.
    let Some(origin) = headers.get(header::ORIGIN) else {
        return true;
    };
    let (Ok(origin), Some(host)) = (origin.to_str(), host(headers)) else {
        return false;
    };
    let (origin_host, default_port) = if let Some(origin_host) = origin.strip_prefix("https://") {
        (origin_host, ":443")
    } else if let Some(origin_host) = origin.strip_prefix("http://") {
        (origin_host, ":80")
    } else {
        return false;
    };
    // Browsers leave out the default port, while proxies may add it to the host.
    origin_host.eq_ignore_ascii_case(host.strip_suffix(default_port).unwrap_or(host))
}

fn is_trusted_host(host: &str) -> bool {
    let name = match host.rsplit_once(':') {
        Some((name, port)) if port.bytes().all(|byte| byte.is_ascii_digit()) => name,
        _ => host,
    };
    let name = name.to_ascii_lowercase();
    let address = name.trim_start_matches('[').trim_end_matches(']');
    address.parse::<IpAddr>().is_ok()
        || name == "localhost"
        || name.ends_with(".localhost")
        // Tailscale only resolves these names to devices of the user's own tailnet.
        || name.ends_with(".ts.net")
}

#[cfg(test)]
mod tests {
    use super::*;

    fn headers(entries: &[(&'static str, &str)]) -> HeaderMap {
        entries
            .iter()
            .map(|(name, value)| {
                (
                    header::HeaderName::from_static(name),
                    HeaderValue::from_str(value).expect("header value"),
                )
            })
            .collect()
    }

    #[test]
    fn test_authorization() {
        let open = Authentication::new(None).expect("authentication");
        assert!(open.is_authorized(&HeaderMap::new()));
        assert!(Authentication::new(Some(" ".into())).is_err());

        let authentication = Authentication::new(Some("s3cret".into())).expect("authentication");
        let is_authorized =
            |name, value: &str| authentication.is_authorized(&headers(&[(name, value)]));
        assert!(!authentication.is_authorized(&HeaderMap::new()));
        assert!(is_authorized("authorization", "Bearer s3cret"));
        assert!(!is_authorized("authorization", "Bearer s3cre"));
        assert!(!is_authorized("authorization", "Basic s3cret"));
        assert!(!is_authorized("cookie", "zed_web_session=s3cret"));

        let cookie = authentication
            .session_cookie(&HeaderMap::new())
            .expect("cookie");
        let cookie = cookie.to_str().expect("cookie text");
        assert!(cookie.contains("; HttpOnly; SameSite=Strict"), "{cookie}");
        assert!(!cookie.contains("Secure"), "{cookie}");
        let (pair, _) = cookie.split_once(';').expect("cookie attributes");
        assert!(is_authorized("cookie", &format!("theme=dark; {pair}")));

        let cookie = authentication
            .session_cookie(&headers(&[("x-forwarded-proto", "https")]))
            .expect("cookie");
        assert!(cookie.to_str().expect("cookie text").ends_with("; Secure"));
    }

    #[test]
    fn test_same_origin() {
        let is_same_origin =
            |origin, host| is_same_origin(&headers(&[("origin", origin), ("host", host)]));
        assert!(is_same_origin("http://127.0.0.1:7788", "127.0.0.1:7788"));
        assert!(is_same_origin(
            "https://mac.example.ts.net",
            "mac.example.ts.net:443"
        ));
        assert!(!is_same_origin("http://127.0.0.1:9999", "127.0.0.1:7788"));
        assert!(!is_same_origin("https://evil.example", "127.0.0.1:7788"));
        assert!(!is_same_origin("null", "127.0.0.1:7788"));
        assert!(super::is_same_origin(&headers(&[("host", "a")])));
        assert!(!super::is_same_origin(&headers(&[("origin", "http://a")])));
    }

    #[test]
    fn test_trusted_hosts() {
        for host in [
            "localhost:7788",
            "127.0.0.1",
            "[::1]:7788",
            "192.168.0.2:80",
            "Mac.example.ts.net",
        ] {
            assert!(is_trusted_host(host), "{host}");
        }
        for host in [
            "evil.example:7788",
            "localhost.evil.example",
            "ts.net.evil",
            "",
        ] {
            assert!(!is_trusted_host(host), "{host}");
        }
    }
}
