//! Login, session and logout: the cookie arrives here, inert in headers mode.

use std::borrow::Cow;

use crate::auth::{hash, identity, rate_limit, session};
use crate::detection_config::MAX_BODY_BYTES;
use crate::{ConnectionContext, Request, Response, bad_request, error_response, unauthorized};

const LOGIN_PATH: &str = "/corvette/api/v1/auth/login";
const SESSION_PATH: &str = "/corvette/api/v1/auth/session";
const LOGOUT_PATH: &str = "/corvette/api/v1/auth/logout";

const RETRY_AFTER_SECONDS: &str = "60"; // the limiter's whole fixed window

// Shape-valid Argon2id at mint cost: a login for an unknown name still burns one hash.
const UNKNOWN_USER_PHC: &str = "$argon2id$v=19$m=19456,t=2,p=1$AAAAAAAAAAAAAAAAAAAAAA==$AAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAA=";

#[must_use]
pub(crate) fn serves(path: &str) -> bool {
    matches!(path, LOGIN_PATH | SESSION_PATH | LOGOUT_PATH)
}

#[must_use]
pub(crate) fn forwarded_https(request: &Request) -> bool {
    request
        .x_forwarded_proto
        .as_deref()
        .is_some_and(|value| value.trim().eq_ignore_ascii_case("https"))
}

pub(crate) async fn handle_open(
    request: &Request,
    context: &ConnectionContext,
) -> Option<Response> {
    if !serves(&request.path) {
        return None;
    }
    // Headers mode answers exactly what the GET-only parser answered here before.
    if context.identity.mode() == identity::IdentityMode::Headers {
        return (request.method != "GET")
            .then(|| bad_request(&format!("method {} is not GET", request.method)));
    }
    match (request.method.as_str(), request.path.as_str()) {
        ("POST", LOGIN_PATH) => Some(login(request, context).await),
        ("POST", LOGOUT_PATH) => Some(logout(request)),
        ("GET", SESSION_PATH) => None,
        _ => Some(error_response(
            "405 Method Not Allowed",
            "method_not_allowed",
            "this auth route is GET-only or POST-only",
        )),
    }
}

#[must_use]
pub(crate) fn session_response(
    request: &Request,
    user: &str,
    context: &ConnectionContext,
) -> Option<Response> {
    let is_whoami = context.identity.mode() != identity::IdentityMode::Headers
        && request.method == "GET"
        && request.path == SESSION_PATH;
    is_whoami.then(|| user_and_role(user, &request.remote_role))
}

async fn login(request: &Request, context: &ConnectionContext) -> Response {
    if !content_is_json(request) {
        return error_response(
            "415 Unsupported Media Type",
            "unsupported_media_type",
            "log in with a JSON body: Content-Type must be application/json",
        );
    }
    if request
        .body_len
        .is_some_and(|length| length > MAX_BODY_BYTES)
    {
        return error_response(
            "413 Payload Too Large",
            "payload_too_large",
            "the login body is over the request-body limit",
        );
    }
    let Ok(body) = serde_json::from_slice::<serde_json::Value>(&request.body) else {
        return bad_request("the login body is not valid JSON");
    };
    let (Some(username), Some(password)) = (
        body.get("username").and_then(serde_json::Value::as_str),
        body.get("password").and_then(serde_json::Value::as_str),
    ) else {
        return bad_request("the login body needs username and password strings");
    };
    let now = clock_secs(context);
    let forwarded: Vec<&str> = request.x_forwarded_for.iter().map(String::as_str).collect();
    let client = rate_limit::client_key(&forwarded, rate_limit::DEFAULT_PROXY_DEPTH);
    if context.login_limiter.check(&client, now) {
        let mut response = error_response(
            "429 Too Many Requests",
            "too_many_requests",
            "too many failed logins from this address; try again later",
        );
        response
            .extra
            .push((Cow::Borrowed("Retry-After"), RETRY_AFTER_SECONDS.to_owned()));
        return response;
    }
    let Some(store) = context.identity.store() else {
        return internal_error();
    };
    let Ok(users) = store.users() else {
        return internal_error();
    };
    let Some(user) = users.into_iter().find(|user| user.name == username) else {
        hash::verify(UNKNOWN_USER_PHC, password).await;
        context.login_limiter.record_failure(&client, now);
        return unauthorized();
    };
    let Ok(outcome) = store.verify_and_upgrade(&user.name, password).await else {
        return internal_error();
    };
    if !matches!(outcome, hash::Verification::Matched(_)) {
        context.login_limiter.record_failure(&client, now);
        return unauthorized();
    }
    // Re-read: verification may have rewritten the stored hash; the cookie binds the survivor.
    let issuer = if matches!(
        outcome,
        hash::Verification::Matched(hash::Scheme::FrigatePbkdf2)
    ) {
        store
            .users()
            .ok()
            .and_then(|fresh| {
                fresh
                    .into_iter()
                    .find(|candidate| candidate.name == user.name)
            })
            .unwrap_or_else(|| user.clone())
    } else {
        user.clone()
    };
    let Some(key) = context.identity.keys().first() else {
        return internal_error();
    };
    let token = session::issue(&issuer, key, now);
    let mut response = user_and_role(&user.name, &user.role);
    response.extra.push((
        Cow::Borrowed("Set-Cookie"),
        identity::session_cookie_text(&token, forwarded_https(request)),
    ));
    response
}

fn logout(request: &Request) -> Response {
    if !content_is_json(request) {
        return error_response(
            "415 Unsupported Media Type",
            "unsupported_media_type",
            "log out with a JSON body: Content-Type must be application/json",
        );
    }
    let mut response = Response::json("204 No Content", Vec::new());
    let mut cookie = format!(
        "{}=; Path=/; Max-Age=0; HttpOnly; SameSite=Lax",
        identity::COOKIE_NAME
    );
    if forwarded_https(request) {
        cookie.push_str("; Secure");
    }
    response.extra.push((Cow::Borrowed("Set-Cookie"), cookie));
    response
}

fn user_and_role(user: &str, role: &str) -> Response {
    Response::json(
        "200 OK",
        serde_json::json!({"user": user, "role": role})
            .to_string()
            .into_bytes(),
    )
}

// An HTML form cannot send this type, so no cross-site form reaches the password check.
pub(crate) fn content_is_json(request: &Request) -> bool {
    request.content_type.as_deref().is_some_and(|value| {
        value
            .split(';')
            .next()
            .unwrap_or_default()
            .trim()
            .eq_ignore_ascii_case("application/json")
    })
}

fn internal_error() -> Response {
    error_response(
        "500 Internal Server Error",
        "internal_error",
        "the login service is unavailable",
    )
}

pub(crate) fn clock_secs(context: &ConnectionContext) -> u64 {
    std::time::Duration::from_secs_f64((context.clock)().max(0.0)).as_secs()
}
