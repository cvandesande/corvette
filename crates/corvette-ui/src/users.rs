//! The admin user screens: the list, adding a user, deleting with a
//! confirmation step, changing one's own password, and logging out
//! everywhere. The chrome only offers this page to a store-backed admin.

// Browser fetch futures live on the WASM thread and cannot implement `Send`.
#![allow(clippy::future_not_send)]

use gloo_net::http::Request;
use leptos::prelude::*;
use serde::{Deserialize, Serialize};

use crate::auth::{Gate, Identity, post_json, put_json, send_without_body};
use crate::shell::{PageShell, Status, StatusGlyph};

const USERS_PATH: &str = "/corvette/api/v1/auth/users";
const MINIMUM_PASSWORD_CHARS: usize = 12;

/// One row of `GET /corvette/api/v1/auth/users`.
#[derive(Clone, Debug, PartialEq, Eq, Deserialize)]
pub(crate) struct UserEntry {
    pub(crate) user: String,
    pub(crate) role: String,
}

#[derive(Serialize)]
struct NewUser {
    username: String,
    password: String,
    role: String,
}

#[derive(Serialize)]
struct PasswordChange {
    current_password: String,
    password: String,
}

async fn fetch_users() -> Result<Vec<UserEntry>, String> {
    let response = Request::get(USERS_PATH)
        .send()
        .await
        .map_err(|error| format!("request {USERS_PATH}: {error}"))?;
    if response.status() == 401 {
        crate::auth::note_unauthorized();
    }
    if !response.ok() {
        return Err(format!(
            "request {USERS_PATH}: server returned HTTP {}",
            response.status()
        ));
    }
    response
        .json()
        .await
        .map_err(|error| format!("decode {USERS_PATH} response: {error}"))
}

fn encode_name(name: &str) -> String {
    js_sys::encode_uri_component(name)
        .as_string()
        .unwrap_or_else(|| name.to_owned())
}

fn own_identity() -> Option<Identity> {
    match crate::auth::gate_signal().get_untracked() {
        Gate::SignedIn(identity) => Some(identity),
        _ => None,
    }
}

#[component]
pub(crate) fn Users() -> impl IntoView {
    let users = LocalResource::new(fetch_users);
    let own = own_identity();
    // The forms stay mounted across a refetch: recreation would discard typed
    // values and the result line, so the flag latches on the first read.
    let list_read = RwSignal::new(false);
    Effect::new(move |_| {
        // A plain `set(true)` re-notifies and recreates the forms; write once.
        if !list_read.get_untracked() && users.get().is_some_and(|answer| answer.is_ok()) {
            list_read.set(true);
        }
    });
    view! {
        <PageShell active_path="/users">
            <h1>"Users"</h1>
            {move || match users.get() {
                None => view! { <Status heading="Loading users" detail="Reading the user list." glyph=StatusGlyph::Event/> }.into_any(),
                Some(Err(error)) => view! { <Status heading="Users unavailable" detail=error glyph=StatusGlyph::Event/> }.into_any(),
                Some(Ok(rows)) => view! {
                    <ul class="user-list">
                        {rows.into_iter().map(|row| view! {
                            <UserRow user=row changed=Callback::new(move |()| users.refetch())/>
                        }).collect_view()}
                    </ul>
                }
                .into_any(),
            }}
            {move || list_read.get().then(|| view! { <>
                <AddUserForm added=Callback::new(move |()| users.refetch())/>
                {own.clone().map(|identity| {
                    let user = identity.user;
                    view! { <>
                        <OwnPasswordForm own=user.clone()/>
                        <SignOutEverywhere own=user/>
                    </> }.into_any()
                })}
            </> })}
        </PageShell>
    }
}

#[component]
fn UserRow(user: UserEntry, #[prop(into)] changed: Callback<()>) -> impl IntoView {
    let name = user.user;
    let role = user.role;
    let confirming = RwSignal::new(false);
    let deleting = RwSignal::new(false);
    let error = RwSignal::new(None::<String>);

    let confirm_name = name.clone();
    let confirm = Callback::new(move |()| {
        if deleting.get_untracked() {
            return;
        }
        deleting.set(true);
        let path = format!("{USERS_PATH}/{}", encode_name(&confirm_name));
        let changed = changed;
        leptos::task::spawn_local(async move {
            match send_without_body("DELETE", &path).await {
                Ok(response) if response.status() == 204 => {
                    confirming.set(false);
                    changed.run(());
                }
                Ok(response) => {
                    error.set(Some(format!("request {path}: HTTP {}", response.status())));
                }
                Err(message) => error.set(Some(message)),
            }
            deleting.set(false);
        });
    });
    let confirm_label = format!("Confirm delete {name}");
    let delete_label = format!("Delete {name}");

    view! {
        <li class="user-row">
            <span class="user-name">{name}</span>
            <span class="user-role">{role}</span>
            {move || confirming.get().then(|| view! { <>
                <button type="button" class="user-confirm" on:click=move |_| confirm.run(())>{confirm_label.clone()}</button>
                <button type="button" on:click=move |_| confirming.set(false)>"Cancel"</button>
            </> })}
            {move || (!confirming.get()).then(|| view! {
                <button type="button" on:click=move |_| confirming.set(true)>{delete_label.clone()}</button>
            })}
            {move || error.get().map(|text| view! { <p class="auth-error" role="alert">{text}</p> })}
        </li>
    }
}

#[component]
fn AddUserForm(#[prop(into)] added: Callback<()>) -> impl IntoView {
    let username = RwSignal::new(String::new());
    let password = RwSignal::new(String::new());
    let role = RwSignal::new("viewer".to_owned());
    let busy = RwSignal::new(false);
    let error = RwSignal::new(None::<String>);
    let note = RwSignal::new(None::<String>);
    let can_submit = Signal::derive(move || {
        !username.get().is_empty() && password.get().chars().count() >= MINIMUM_PASSWORD_CHARS
    });

    let submit = move |event: leptos::ev::SubmitEvent| {
        event.prevent_default();
        if busy.get_untracked() {
            return;
        }
        busy.set(true);
        error.set(None);
        note.set(None);
        let body = NewUser {
            username: username.get_untracked(),
            password: password.get_untracked(),
            role: role.get_untracked(),
        };
        let added = added;
        let created = body.username.clone();
        leptos::task::spawn_local(async move {
            match post_json(USERS_PATH, &body).await {
                Ok(response) if response.status() == 201 => {
                    note.set(Some(format!("Added {created}.")));
                    username.set(String::new());
                    password.set(String::new());
                    added.run(());
                }
                Ok(response) => match response.status() {
                    400 => error.set(Some("Name or password did not meet the rules.".to_owned())),
                    403 => error.set(Some("Only admins manage users.".to_owned())),
                    409 => error.set(Some("That user name is taken.".to_owned())),
                    status => {
                        error.set(Some(format!(
                            "request {USERS_PATH}: server returned HTTP {status}"
                        )));
                    }
                },
                Err(message) => error.set(Some(message)),
            }
            busy.set(false);
        });
    };

    view! {
        <form class="auth-form user-add" on:submit=submit>
            <h2>"Add a user"</h2>
            <label>
                <span>"New user name"</span>
                <input type="text" name="new-username" autocomplete="off"
                    prop:value=username disabled=move || busy.get()
                    on:input=move |event| username.set(event_target_value(&event))
                />
            </label>
            <label>
                <span>"Password"</span>
                <input type="password" name="new-password" autocomplete="new-password"
                    prop:value=password disabled=move || busy.get()
                    on:input=move |event| password.set(event_target_value(&event))
                />
            </label>
            <label>
                <span>"Role"</span>
                <select prop:value=role on:change=move |event| role.set(event_target_value(&event))>
                    <option value="admin">"admin"</option>
                    <option value="viewer">"viewer"</option>
                </select>
            </label>
            <p class="auth-rule">
                {format!("Passwords need at least {MINIMUM_PASSWORD_CHARS} characters.")}
            </p>
            {move || error.get().map(|text| view! { <p class="auth-error" role="alert">{text}</p> })}
            {move || note.get().map(|text| view! { <p class="auth-note" role="status">{text}</p> })}
            <button type="submit" disabled=move || busy.get() || !can_submit.get()>"Add user"</button>
        </form>
    }
}

#[component]
fn OwnPasswordForm(own: String) -> impl IntoView {
    let current = RwSignal::new(String::new());
    let fresh = RwSignal::new(String::new());
    let busy = RwSignal::new(false);
    let error = RwSignal::new(None::<String>);
    let note = RwSignal::new(None::<String>);
    let can_submit = Signal::derive(move || {
        !current.get().is_empty() && fresh.get().chars().count() >= MINIMUM_PASSWORD_CHARS
    });
    let heading = format!("Change {own}'s password");
    let path = format!("{USERS_PATH}/{}/password", encode_name(&own));

    let submit = move |event: leptos::ev::SubmitEvent| {
        event.prevent_default();
        if busy.get_untracked() {
            return;
        }
        busy.set(true);
        error.set(None);
        note.set(None);
        let body = PasswordChange {
            current_password: current.get_untracked(),
            password: fresh.get_untracked(),
        };
        let path = path.clone();
        leptos::task::spawn_local(async move {
            match put_json(&path, &body).await {
                Ok(response) if response.status() == 200 => {
                    // The response re-issues this device's own cookie.
                    note.set(Some(
                        "Password changed; this device stays signed in.".to_owned(),
                    ));
                    current.set(String::new());
                    fresh.set(String::new());
                }
                Ok(response) => match response.status() {
                    400 => error.set(Some("New password is too short.".to_owned())),
                    403 => error.set(Some("Current password is wrong.".to_owned())),
                    status => {
                        error.set(Some(format!(
                            "request {path}: server returned HTTP {status}"
                        )));
                    }
                },
                Err(message) => error.set(Some(message)),
            }
            busy.set(false);
        });
    };

    view! {
        <form class="auth-form" on:submit=submit>
            <h2>{heading}</h2>
            <label>
                <span>"Current password"</span>
                <input type="password" name="current-password" autocomplete="current-password"
                    prop:value=current disabled=move || busy.get()
                    on:input=move |event| current.set(event_target_value(&event))
                />
            </label>
            <label>
                <span>"New password"</span>
                <input type="password" name="new-password" autocomplete="new-password"
                    prop:value=fresh disabled=move || busy.get()
                    on:input=move |event| fresh.set(event_target_value(&event))
                />
            </label>
            <p class="auth-rule">
                {format!("Use at least {MINIMUM_PASSWORD_CHARS} characters.")}
            </p>
            {move || error.get().map(|text| view! { <p class="auth-error" role="alert">{text}</p> })}
            {move || note.get().map(|text| view! { <p class="auth-note" role="status">{text}</p> })}
            <button type="submit" disabled=move || busy.get() || !can_submit.get()>"Change password"</button>
        </form>
    }
}

#[component]
fn SignOutEverywhere(own: String) -> impl IntoView {
    let busy = RwSignal::new(false);
    let note = RwSignal::new(None::<String>);
    let error = RwSignal::new(None::<String>);
    let path = format!("{USERS_PATH}/{}/sessions", encode_name(&own));
    view! {
        <section class="auth-form">
            <h2>"This account's sessions"</h2>
            <p class="auth-note">
                "A lost phone stays signed in until \"Log out everywhere\" is used or the password is changed."
            </p>
            {move || error.get().map(|text| view! { <p class="auth-error" role="alert">{text}</p> })}
            {move || note.get().map(|text| view! { <p class="auth-note" role="status">{text}</p> })}
            <button type="button" disabled=move || busy.get()
                on:click=move |_| {
                    if busy.get_untracked() {
                        return;
                    }
                    busy.set(true);
                    note.set(None);
                    error.set(None);
                    let path = path.clone();
                    leptos::task::spawn_local(async move {
                        match send_without_body("DELETE", &path).await {
                            Ok(response) if response.status() == 204 => {
                                // The response re-issues this device's own cookie.
                                note.set(Some("Other devices are signed out.".to_owned()));
                            }
                            Ok(response) => {
                                error.set(Some(format!("request {path}: HTTP {}", response.status())));
                            }
                            Err(message) => error.set(Some(message)),
                        }
                        busy.set(false);
                    });
                }
            >
                "Log out everywhere"
            </button>
        </section>
    }
}
