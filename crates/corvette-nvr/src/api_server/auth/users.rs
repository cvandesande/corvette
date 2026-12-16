//! First-run setup and user management; every authorization here reads the stored role.

use std::borrow::Cow;

use serde_json::{Value, json};

use super::hash::{self, Verification};
use super::identity::{self, IdentityMode};
use super::rate_limit::{self, ClientKey};
use super::routes;
use super::session;
use super::store::{StoreError, User};
use crate::api_server::detection_config::MAX_BODY_BYTES;
use crate::api_server::{
    ConnectionContext, Request, Response, bad_request, error_response, not_found,
};

const RETRY_AFTER_SECONDS: &str = "60"; // the limiter's whole fixed window

// Usernames and role names: 1-30 ASCII characters, first alphanumeric, the rest
// alphanumeric or one of `. _ -`.
const NAME_MAX_LEN: usize = 30;

#[derive(Clone, Copy)]
enum Shape<'a> {
    Setup,
    UserList,
    UserName(&'a str),
    UserPassword(&'a str),
    UserSessions(&'a str),
    RoleName(&'a str),
}

fn classify(path: &str) -> Option<Shape<'_>> {
    let parts: Vec<&str> = path.split('/').collect();
    let rest = parts.strip_prefix(&["", "corvette", "api", "v1", "auth"])?;
    match rest {
        ["setup"] => Some(Shape::Setup),
        ["users"] => Some(Shape::UserList),
        ["users", name] if !name.is_empty() => Some(Shape::UserName(name)),
        ["users", name, "password"] if !name.is_empty() => Some(Shape::UserPassword(name)),
        ["users", name, "sessions"] if !name.is_empty() => Some(Shape::UserSessions(name)),
        ["roles", role] if !role.is_empty() => Some(Shape::RoleName(role)),
        _ => None,
    }
}

fn is_conservative_name(text: &str) -> bool {
    let Some((first, rest)) = text.as_bytes().split_first() else {
        return false;
    };
    text.len() <= NAME_MAX_LEN
        && first.is_ascii_alphanumeric()
        && rest
            .iter()
            .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'.' | b'_' | b'-'))
}

fn method_allowed(shape: &Shape<'_>, method: &str) -> bool {
    match shape {
        Shape::Setup | Shape::UserList => matches!(method, "GET" | "POST"),
        Shape::UserName(_) => matches!(method, "PUT" | "DELETE"),
        Shape::UserPassword(_) | Shape::RoleName(_) => method == "PUT",
        Shape::UserSessions(_) => method == "DELETE",
    }
}

// The parser consults this with the raw target, query included: a target carrying a query
// is not one of these write paths, so a non-GET there keeps the parser's rejection.
#[must_use]
pub(crate) fn serves(path: &str) -> bool {
    !path.contains('?') && classify(path).is_some()
}

/// Answers what comes before identity: headers-mode inertness, wrong methods, and
/// first-run setup, which is public while the store is empty.
pub(crate) async fn handle_open(
    request: &Request,
    context: &ConnectionContext,
) -> Option<Response> {
    let shape = classify(&request.path)?;
    if context.identity.mode() == IdentityMode::Headers {
        return (request.method != "GET")
            .then(|| bad_request(&format!("method {} is not GET", request.method)));
    }
    if !method_allowed(&shape, &request.method) {
        return Some(method_not_allowed());
    }
    match shape {
        Shape::Setup if request.method == "GET" => Some(setup_status(context)),
        Shape::Setup => Some(setup_create(request, context).await),
        Shape::UserList
        | Shape::UserName(_)
        | Shape::UserPassword(_)
        | Shape::UserSessions(_)
        | Shape::RoleName(_) => None,
    }
}

pub(crate) async fn handle(
    request: &Request,
    caller: &str,
    context: &ConnectionContext,
) -> Option<Response> {
    if context.identity.mode() == IdentityMode::Headers {
        return None;
    }
    let shape = classify(&request.path)?;
    let response = match shape {
        Shape::Setup => not_found(),
        Shape::UserList if request.method == "GET" => list_users(context, caller),
        Shape::UserList => create_user(request, context, caller).await,
        Shape::UserName(name) if request.method == "PUT" => {
            change_role(request, context, caller, name)
        }
        Shape::UserName(name) => remove_user(request, context, caller, name),
        Shape::UserPassword(name) => change_password(request, context, caller, name).await,
        Shape::UserSessions(name) => logout_everywhere(request, context, caller, name),
        Shape::RoleName(role) => set_role_cameras(request, context, caller, role),
    };
    Some(response)
}

fn setup_status(context: &ConnectionContext) -> Response {
    let Some(store) = context.identity.store() else {
        return internal_error();
    };
    let Ok(users) = store.users() else {
        return internal_error();
    };
    if users.is_empty() {
        return Response::json(
            "200 OK",
            json!({"first_run": true}).to_string().into_bytes(),
        );
    }
    gone()
}

async fn setup_create(request: &Request, context: &ConnectionContext) -> Response {
    let Some(store) = context.identity.store() else {
        return internal_error();
    };
    let body = match json_body(request) {
        Ok(body) => body,
        Err(denial) => return *denial,
    };
    let client = client_of(request, context.proxy_depth);
    let now = routes::clock_secs(context);
    let (Some(username), Some(password)) = (
        body.get("username").and_then(Value::as_str),
        body.get("password").and_then(Value::as_str),
    ) else {
        context.login_limiter.record_failure(&client, now);
        return bad_request("setup needs username and password strings");
    };
    if !is_conservative_name(username) || password.chars().count() < hash::MIN_PASSWORD_LEN {
        context.login_limiter.record_failure(&client, now);
        return bad_request("setup needs a conservative username and a long enough password");
    }
    let Some(reservation) = context.login_limiter.reserve(&client, now) else {
        return too_many_requests();
    };
    let Ok(users) = store.users() else {
        return internal_error();
    };
    if !users.is_empty() {
        return gone();
    }
    let Ok(password_hash) = hash::mint(password).await else {
        return internal_error();
    };
    let user = User {
        name: username.to_owned(),
        password: password_hash,
        role: "admin".to_owned(),
        session_generation: 0,
    };
    match store.create_first(&user) {
        Ok(()) => {
            context.login_limiter.refund(&client, reservation);
            signed_in(request, context, &user, "201 Created")
        }
        Err(StoreError::UserExists(_)) => gone(),
        Err(_rejected) => internal_error(),
    }
}

fn list_users(context: &ConnectionContext, caller: &str) -> Response {
    if let Err(denial) = require_admin(context, caller) {
        return *denial;
    }
    let Some(store) = context.identity.store() else {
        return internal_error();
    };
    let Ok(users) = store.users() else {
        return internal_error();
    };
    let listed: Vec<Value> = users
        .iter()
        .map(|user| json!({"user": user.name, "role": user.role}))
        .collect();
    Response::json("200 OK", Value::Array(listed).to_string().into_bytes())
}

async fn create_user(request: &Request, context: &ConnectionContext, caller: &str) -> Response {
    let body = match json_body(request) {
        Ok(body) => body,
        Err(denial) => return *denial,
    };
    if let Err(denial) = require_admin(context, caller) {
        return *denial;
    }
    let Some(store) = context.identity.store() else {
        return internal_error();
    };
    let (Some(username), Some(password), Some(role)) = (
        body.get("username").and_then(Value::as_str),
        body.get("password").and_then(Value::as_str),
        body.get("role").and_then(Value::as_str),
    ) else {
        return bad_request("creating a user needs username, password and role strings");
    };
    if !is_conservative_name(username) {
        return bad_request("the username must stay within the conservative character set");
    }
    if !role_is_known(context, role) {
        return bad_request("the role is neither a fixed role nor a configured role");
    }
    if password.chars().count() < hash::MIN_PASSWORD_LEN {
        return bad_request("the password is shorter than the minimum");
    }
    let Ok(password_hash) = hash::mint(password).await else {
        return internal_error();
    };
    let user = User {
        name: username.to_owned(),
        password: password_hash,
        role: role.to_owned(),
        session_generation: 0,
    };
    match store.create(&user) {
        Ok(()) => Response::json(
            "201 Created",
            json!({"user": user.name, "role": user.role})
                .to_string()
                .into_bytes(),
        ),
        Err(StoreError::UserExists(_)) => error_response(
            "409 Conflict",
            "conflict",
            "a user with that name already exists",
        ),
        Err(_rejected) => internal_error(),
    }
}

fn change_role(
    request: &Request,
    context: &ConnectionContext,
    caller: &str,
    name: &str,
) -> Response {
    let body = match json_body(request) {
        Ok(body) => body,
        Err(denial) => return *denial,
    };
    if let Err(denial) = require_admin(context, caller) {
        return *denial;
    }
    if name == caller {
        return forbidden("a user cannot change their own role");
    }
    if !is_conservative_name(name) {
        return no_such_user();
    }
    let Some(store) = context.identity.store() else {
        return internal_error();
    };
    let Some(role) = body.get("role").and_then(Value::as_str) else {
        return bad_request("the body needs a role string");
    };
    if !role_is_known(context, role) {
        return bad_request("the role is neither a fixed role nor a configured role");
    }
    match store.set_user_role(name, role) {
        Ok(user) => user_and_role(&user.name, &user.role),
        Err(StoreError::NoSuchUser(_)) => no_such_user(),
        Err(StoreError::LastAdmin) => forbidden("the last admin cannot be demoted"),
        Err(_rejected) => internal_error(),
    }
}

fn remove_user(
    request: &Request,
    context: &ConnectionContext,
    caller: &str,
    name: &str,
) -> Response {
    if let Err(denial) = require_json_content(request) {
        return *denial;
    }
    if let Err(denial) = require_admin(context, caller) {
        return *denial;
    }
    let Some(store) = context.identity.store() else {
        return internal_error();
    };
    if !is_conservative_name(name) {
        return no_such_user();
    }
    match store.delete_user(name) {
        Ok(()) => Response::json("204 No Content", Vec::new()),
        Err(StoreError::NoSuchUser(_)) => no_such_user(),
        Err(StoreError::LastAdmin) => forbidden("the last admin cannot be deleted"),
        Err(_rejected) => internal_error(),
    }
}

async fn change_password(
    request: &Request,
    context: &ConnectionContext,
    caller: &str,
    name: &str,
) -> Response {
    let body = match json_body(request) {
        Ok(body) => body,
        Err(denial) => return *denial,
    };
    if name == caller {
        return own_password_change(request, context, caller, &body).await;
    }
    if let Err(denial) = require_admin(context, caller) {
        return *denial;
    }
    let Some(store) = context.identity.store() else {
        return internal_error();
    };
    if !is_conservative_name(name) {
        return no_such_user();
    }
    let Some(password) = body.get("password").and_then(Value::as_str) else {
        return bad_request("the body needs a password string");
    };
    if password.chars().count() < hash::MIN_PASSWORD_LEN {
        return bad_request("the password is shorter than the minimum");
    }
    let Ok(password_hash) = hash::mint(password).await else {
        return internal_error();
    };
    match store.set_user_password(name, &password_hash) {
        Ok(user) => user_and_role(&user.name, &user.role),
        Err(StoreError::NoSuchUser(_)) => no_such_user(),
        Err(_rejected) => internal_error(),
    }
}

async fn own_password_change(
    request: &Request,
    context: &ConnectionContext,
    caller: &str,
    body: &Value,
) -> Response {
    let (Some(current), Some(password)) = (
        body.get("current_password").and_then(Value::as_str),
        body.get("password").and_then(Value::as_str),
    ) else {
        return bad_request("changing your own password needs current_password and password");
    };
    let Ok(caller_user) = caller_record(context, caller) else {
        return forbidden("the identity is not a stored user");
    };
    let client = client_of(request, context.proxy_depth);
    let now = routes::clock_secs(context);
    let Some(reservation) = context.login_limiter.reserve(&client, now) else {
        return too_many_requests();
    };
    if password.chars().count() < hash::MIN_PASSWORD_LEN {
        return bad_request("the password is shorter than the minimum");
    }
    if !matches!(
        hash::verify(&caller_user.password, current).await,
        Verification::Matched(_)
    ) {
        return forbidden("the current password is not correct");
    }
    let Some(store) = context.identity.store() else {
        return internal_error();
    };
    let Ok(password_hash) = hash::mint(password).await else {
        return internal_error();
    };
    match store.set_user_password(caller, &password_hash) {
        // Re-issue for the acting device: its generation just moved.
        Ok(user) => {
            context.login_limiter.refund(&client, reservation);
            signed_in(request, context, &user, "200 OK")
        }
        Err(_rejected) => internal_error(),
    }
}

fn logout_everywhere(
    request: &Request,
    context: &ConnectionContext,
    caller: &str,
    name: &str,
) -> Response {
    if let Err(denial) = require_json_content(request) {
        return *denial;
    }
    let own = name == caller;
    if !own && let Err(denial) = require_admin(context, caller) {
        return *denial;
    }
    let Some(store) = context.identity.store() else {
        return internal_error();
    };
    if !is_conservative_name(name) {
        return no_such_user();
    }
    match store.bump_generation(name) {
        Ok(user) => {
            let mut response = Response::json("204 No Content", Vec::new());
            if own {
                let Some(token) = signed_token(context, &user) else {
                    return internal_error();
                };
                response.extra.push((
                    Cow::Borrowed("Set-Cookie"),
                    identity::session_cookie_text(&token, routes::forwarded_https(request)),
                ));
            }
            response
        }
        Err(StoreError::NoSuchUser(_)) => no_such_user(),
        Err(_rejected) => internal_error(),
    }
}

fn set_role_cameras(
    request: &Request,
    context: &ConnectionContext,
    caller: &str,
    role: &str,
) -> Response {
    let body = match json_body(request) {
        Ok(body) => body,
        Err(denial) => return *denial,
    };
    if let Err(denial) = require_admin(context, caller) {
        return *denial;
    }
    let Some(store) = context.identity.store() else {
        return internal_error();
    };
    if matches!(role, "admin" | "viewer") {
        return forbidden("the admin and viewer roles are fixed");
    }
    if !is_conservative_name(role) {
        return no_such_role();
    }
    let Some(Value::Array(items)) = body.get("cameras") else {
        return bad_request("the body needs cameras as a list of camera names");
    };
    let Some(names) = items
        .iter()
        .map(Value::as_str)
        .collect::<Option<Vec<&str>>>()
    else {
        return bad_request("every camera entry must be a string");
    };
    let owned: Vec<String> = names.into_iter().map(str::to_owned).collect();
    match store.set_role(role, &owned) {
        Ok(()) => Response::json(
            "200 OK",
            json!({"role": role, "cameras": owned})
                .to_string()
                .into_bytes(),
        ),
        Err(_rejected) => internal_error(),
    }
}

fn caller_record(context: &ConnectionContext, caller: &str) -> Result<User, Box<Response>> {
    let Some(store) = context.identity.store() else {
        return Err(Box::new(internal_error()));
    };
    store
        .users()
        .map_err(|_| Box::new(internal_error()))?
        .into_iter()
        .find(|user| user.name == caller)
        .ok_or_else(|| Box::new(forbidden("the identity is not a stored user")))
}

fn require_admin(context: &ConnectionContext, caller: &str) -> Result<(), Box<Response>> {
    let user = caller_record(context, caller)?;
    if user.role == "admin" {
        Ok(())
    } else {
        Err(Box::new(forbidden(
            "only admins may manage users and roles",
        )))
    }
}

fn role_is_known(context: &ConnectionContext, role: &str) -> bool {
    context.identity.store().is_some_and(|store| {
        matches!(role, "admin" | "viewer")
            || store.roles().is_ok_and(|roles| roles.contains_key(role))
    })
}

// A cookie-carrying write must carry a type no cross-site form can set; a bodyless
// DELETE holds to the same rule as logout.
fn require_json_content(request: &Request) -> Result<(), Box<Response>> {
    if routes::content_is_json(request) {
        Ok(())
    } else {
        Err(Box::new(error_response(
            "415 Unsupported Media Type",
            "unsupported_media_type",
            "user writes need Content-Type: application/json",
        )))
    }
}

fn json_body(request: &Request) -> Result<Value, Box<Response>> {
    require_json_content(request)?;
    if request.body_len.is_some_and(|len| len > MAX_BODY_BYTES) {
        return Err(Box::new(error_response(
            "413 Payload Too Large",
            "payload_too_large",
            "the request body is over the limit",
        )));
    }
    serde_json::from_slice(&request.body)
        .map_err(|_| Box::new(bad_request("the body is not valid JSON")))
}

fn client_of(request: &Request, proxy_depth: usize) -> ClientKey {
    let forwarded: Vec<&str> = request.x_forwarded_for.iter().map(String::as_str).collect();
    rate_limit::client_key(&forwarded, proxy_depth)
}

fn signed_token(context: &ConnectionContext, user: &User) -> Option<String> {
    context
        .identity
        .keys()
        .first()
        .map(|key| session::issue(user, key, routes::clock_secs(context)))
}

fn signed_in(
    request: &Request,
    context: &ConnectionContext,
    user: &User,
    status: &'static str,
) -> Response {
    let Some(token) = signed_token(context, user) else {
        return internal_error();
    };
    let mut response = Response::json(
        status,
        json!({"user": user.name, "role": user.role})
            .to_string()
            .into_bytes(),
    );
    response.extra.push((
        Cow::Borrowed("Set-Cookie"),
        identity::session_cookie_text(&token, routes::forwarded_https(request)),
    ));
    response
}

fn user_and_role(name: &str, role: &str) -> Response {
    Response::json(
        "200 OK",
        json!({"user": name, "role": role}).to_string().into_bytes(),
    )
}

fn method_not_allowed() -> Response {
    error_response(
        "405 Method Not Allowed",
        "method_not_allowed",
        "this auth route does not accept that method",
    )
}

fn gone() -> Response {
    error_response(
        "410 Gone",
        "gone",
        "an account already exists; first-run setup is closed",
    )
}

fn forbidden(reason: &str) -> Response {
    error_response("403 Forbidden", "forbidden", reason)
}

fn no_such_user() -> Response {
    error_response("404 Not Found", "not_found", "no such user")
}

fn no_such_role() -> Response {
    error_response("404 Not Found", "not_found", "no such role")
}

fn too_many_requests() -> Response {
    let mut response = error_response(
        "429 Too Many Requests",
        "too_many_requests",
        "too many failed attempts from this address; try again later",
    );
    response
        .extra
        .push((Cow::Borrowed("Retry-After"), RETRY_AFTER_SECONDS.to_owned()));
    response
}

fn internal_error() -> Response {
    error_response(
        "500 Internal Server Error",
        "internal_error",
        "the user service is unavailable",
    )
}
