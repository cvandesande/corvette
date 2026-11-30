//! Sign-in, first-run, sign-out, and the gate every view renders behind.
//! The session is the server-set cookie alone: no token reaches JavaScript.

// Browser fetch futures live on the WASM thread and cannot implement `Send`.
#![allow(clippy::future_not_send)]

use gloo_net::http::{Request, Response};
use leptos::prelude::*;
use serde::{Deserialize, Serialize};

use crate::shell::{Status, StatusGlyph};

const SESSION_PATH: &str = "/corvette/api/v1/auth/session";
const LOGIN_PATH: &str = "/corvette/api/v1/auth/login";
const LOGOUT_PATH: &str = "/corvette/api/v1/auth/logout";
const SETUP_PATH: &str = "/corvette/api/v1/auth/setup";
const MINIMUM_PASSWORD_CHARS: usize = 12;

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct Identity {
    pub(crate) user: String,
    pub(crate) role: String,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum Gate {
    Checking,
    FrontSignedIn,
    SignedIn(Identity),
    SignedOut { first_run: bool },
    Unreachable(String),
}

#[derive(Deserialize)]
struct IdentityAnswer {
    user: String,
    role: String,
}

#[derive(Deserialize)]
struct SetupAnswer {
    first_run: bool,
}

#[derive(Serialize)]
struct Credentials {
    username: String,
    password: String,
}

thread_local! {
    static GATE: RwSignal<Gate> = RwSignal::new(Gate::Checking);
}

pub(crate) fn gate_signal() -> RwSignal<Gate> {
    GATE.with(|gate| *gate)
}

pub(crate) fn start() {
    leptos::task::spawn_local(async move {
        let opened = check_session().await;
        GATE.with(|gate| gate.set(opened));
    });
}

/// The first `401` of a signed-in view swaps the app to the login form.
pub(crate) fn note_unauthorized() {
    GATE.with(|gate| {
        if matches!(gate.get_untracked(), Gate::SignedIn(_)) {
            gate.set(Gate::SignedOut { first_run: false });
        }
    });
}

pub(crate) fn note_signed_out() {
    GATE.with(|gate| gate.set(Gate::SignedOut { first_run: false }));
}

fn note_signed_in(answer: IdentityAnswer) {
    GATE.with(|gate| {
        gate.set(Gate::SignedIn(Identity {
            user: answer.user,
            role: answer.role,
        }));
    });
}

async fn check_session() -> Gate {
    let response = match Request::get(SESSION_PATH).send().await {
        Ok(response) => response,
        Err(error) => {
            return Gate::Unreachable(format!("request {SESSION_PATH}: {error}"));
        }
    };
    match response.status() {
        200 => match response.json::<IdentityAnswer>().await {
            Ok(answer) => Gate::SignedIn(Identity {
                user: answer.user,
                role: answer.role,
            }),
            // A front answering the route with its own content authenticated the caller.
            Err(_) => Gate::FrontSignedIn,
        },
        // The inert answer of an identity-headers deployment: the front authenticated the caller.
        404 => Gate::FrontSignedIn,
        401 => first_run_gate().await,
        status => Gate::Unreachable(format!(
            "request {SESSION_PATH}: server returned HTTP {status}"
        )),
    }
}

async fn first_run_gate() -> Gate {
    let login = Gate::SignedOut { first_run: false };
    let Ok(response) = Request::get(SETUP_PATH).send().await else {
        return login;
    };
    if response.status() != 200 {
        return login;
    }
    let first_run = response
        .json::<SetupAnswer>()
        .await
        .is_ok_and(|answer| answer.first_run);
    Gate::SignedOut { first_run }
}

pub(crate) async fn post_json<T: Serialize>(path: &str, body: &T) -> Result<Response, String> {
    Request::post(path)
        .json(body)
        .map_err(|error| format!("request {path}: {error}"))?
        .send()
        .await
        .map_err(|error| format!("request {path}: {error}"))
}

pub(crate) async fn put_json<T: Serialize>(path: &str, body: &T) -> Result<Response, String> {
    Request::put(path)
        .json(body)
        .map_err(|error| format!("request {path}: {error}"))?
        .send()
        .await
        .map_err(|error| format!("request {path}: {error}"))
}

/// Sends a bodiless method that still demands the JSON content type.
pub(crate) async fn send_without_body(method: &str, path: &str) -> Result<Response, String> {
    let request = match method {
        "DELETE" => Request::delete(path),
        _ => Request::post(path),
    };
    request
        .header("Content-Type", "application/json")
        .send()
        .await
        .map_err(|error| format!("request {path}: {error}"))
}

fn field(value: RwSignal<String>) -> impl Fn(leptos::ev::Event) + Copy {
    move |event: leptos::ev::Event| value.set(event_target_value(&event))
}

#[component]
fn AuthFrame(children: Children) -> impl IntoView {
    view! {
        <header class="site-header">
            <a class="wordmark" href="/" aria-label="Corvette home">
                <span class="wordmark-mark" aria-hidden="true">"C"</span>
                <span>"Corvette"</span>
            </a>
        </header>
        <main class="auth-main">
            <section class="auth-card">{children()}</section>
        </main>
    }
}

#[component]
pub(crate) fn LoginForm() -> impl IntoView {
    let username = RwSignal::new(String::new());
    let password = RwSignal::new(String::new());
    let busy = RwSignal::new(false);
    let error = RwSignal::new(None::<String>);
    let failure = RwSignal::new(None::<String>);

    let submit = move |event: leptos::ev::SubmitEvent| {
        event.prevent_default();
        if busy.get_untracked() {
            return;
        }
        busy.set(true);
        error.set(None);
        let body = Credentials {
            username: username.get_untracked(),
            password: password.get_untracked(),
        };
        leptos::task::spawn_local(async move {
            match post_json(LOGIN_PATH, &body).await {
                Ok(response) => match response.status() {
                    200 => match response.json::<IdentityAnswer>().await {
                        Ok(answer) => note_signed_in(answer),
                        Err(error) => {
                            failure.set(Some(format!("decode {LOGIN_PATH} response: {error}")));
                        }
                    },
                    401 => {
                        error.set(Some("Wrong username or password".to_owned()));
                        password.set(String::new());
                    }
                    429 => {
                        error.set(Some("Too many attempts, wait a minute".to_owned()));
                        password.set(String::new());
                    }
                    status => {
                        failure.set(Some(format!(
                            "request {LOGIN_PATH}: server returned HTTP {status}"
                        )));
                    }
                },
                Err(message) => failure.set(Some(message)),
            }
            busy.set(false);
        });
    };

    view! {
        <AuthFrame>
            {move || failure.get().map(|detail| {
                view! { <Status heading="Sign-in failed" detail=detail glyph=StatusGlyph::Camera/> }
            })}
            {move || failure.get().is_none().then(|| view! {
                <form class="auth-form" on:submit=submit>
                    <h1>"Sign in"</h1>
                    <label>
                        <span>"Username"</span>
                        <input type="text" name="username" autocomplete="username"
                            prop:value=username disabled=move || busy.get()
                            on:input=field(username)
                        />
                    </label>
                    <label>
                        <span>"Password"</span>
                        <input type="password" name="password" autocomplete="current-password"
                            prop:value=password disabled=move || busy.get()
                            on:input=field(password)
                        />
                    </label>
                    {move || error.get().map(|text| view! { <p class="auth-error" role="alert">{text}</p> })}
                    <button type="submit" disabled=move || busy.get()>"Sign in"</button>
                </form>
            })}
        </AuthFrame>
    }
}

#[component]
pub(crate) fn FirstRunForm() -> impl IntoView {
    let username = RwSignal::new(String::new());
    let password = RwSignal::new(String::new());
    let busy = RwSignal::new(false);
    let password_len = Signal::derive(move || password.get().chars().count());

    let submit = move |event: leptos::ev::SubmitEvent| {
        event.prevent_default();
        if busy.get_untracked() {
            return;
        }
        busy.set(true);
        let body = Credentials {
            username: username.get_untracked(),
            password: password.get_untracked(),
        };
        leptos::task::spawn_local(async move {
            let created = match post_json(SETUP_PATH, &body).await {
                Ok(response) if response.status() == 201 => {
                    response.json::<IdentityAnswer>().await.ok()
                }
                _ => None,
            };
            match created {
                Some(answer) => note_signed_in(answer),
                // Any other answer, `410` included, falls back to the sign-in form.
                None => note_signed_out(),
            }
        });
    };

    view! {
        <AuthFrame>
            <form class="auth-form" on:submit=submit>
                <h1>"Create the first account"</h1>
                <label>
                    <span>"Username"</span>
                    <input type="text" name="username" autocomplete="username"
                        prop:value=username disabled=move || busy.get()
                        on:input=field(username)
                    />
                </label>
                <label>
                    <span>"Password"</span>
                    <input type="password" name="password" autocomplete="new-password"
                        prop:value=password disabled=move || busy.get()
                        on:input=field(password)
                    />
                </label>
                <p class="auth-rule">
                    {format!("Use at least {MINIMUM_PASSWORD_CHARS} characters.")}
                </p>
                <button type="submit"
                    disabled=move || busy.get() || password_len.get() < MINIMUM_PASSWORD_CHARS
                >
                    "Create account"
                </button>
            </form>
        </AuthFrame>
    }
}

#[component]
fn LogoutButton() -> impl IntoView {
    let busy = RwSignal::new(false);
    view! {
        <button type="button" class="chrome-logout" disabled=move || busy.get()
            on:click=move |_| {
                if busy.get_untracked() {
                    return;
                }
                busy.set(true);
                leptos::task::spawn_local(async move {
                    // The login form follows the attempt either way.
                    let logout = send_without_body("POST", LOGOUT_PATH).await;
                    drop(logout);
                    note_signed_out();
                });
            }
        >
            "Log out"
        </button>
    }
}

#[component]
pub(crate) fn ChromeControls() -> impl IntoView {
    let gate = gate_signal();
    view! {
        {move || match gate.get() {
            Gate::SignedIn(Identity { role, .. }) if role == "admin" => view! {
                <>
                    <a class="chrome-link" href="/users">"Users"</a>
                    <LogoutButton/>
                </>
            }
            .into_any(),
            Gate::SignedIn(_) => view! { <LogoutButton/> }.into_any(),
            Gate::Checking
            | Gate::FrontSignedIn
            | Gate::SignedOut { .. }
            | Gate::Unreachable(_) => ().into_any(),
        }}
    }
}
