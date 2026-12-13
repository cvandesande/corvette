//! The `/recordings` page: the saved videos, held until an admin deletes one.

use leptos::prelude::*;
use serde::Serialize;

use corvette_api::{SavedUsage, SavedVideo};

use crate::api::SAVED_PATH;
use crate::auth::{Gate, Identity, put_json, send_without_body};
use crate::download_offer::{DownloadOffers, DownloadSelection};
use crate::local_time::format_event_time;
use crate::shell::{PageShell, Status, StatusGlyph};

const EMPTY_STATE: &str = "Nothing saved yet. Open a video and choose Save.";
const WARNING_LINE: &str =
    "The saved share of the recording disk is filling; an admin needs to delete some.";
const BYTES_PER_GB: u64 = 1_000_000_000;
const BYTES_PER_MB: u64 = 1_000_000;
const BYTES_PER_KB: u64 = 1_000;

#[derive(Serialize)]
struct SavedEdit {
    title: String,
    note: String,
}

fn entry_url(id: i64) -> String {
    format!("{SAVED_PATH}/{id}")
}

fn player_url(id: i64) -> String {
    format!("{SAVED_PATH}/{id}/video.mp4")
}

fn part_download_urls(id: i64, parts: u64) -> Vec<String> {
    (1..=parts)
        .map(|part| match part {
            1 => format!("{SAVED_PATH}/{id}/download.mp4"),
            _ => format!("{SAVED_PATH}/{id}/part-{part}.download.mp4"),
        })
        .collect()
}

const fn share_percent(saved_bytes: u64, volume_bytes: u64) -> u64 {
    if volume_bytes == 0 {
        return 0;
    }
    saved_bytes
        .saturating_mul(100)
        .saturating_add(volume_bytes / 2)
        / volume_bytes
}

fn cost_line(usage: &SavedUsage) -> String {
    let tenths = usage
        .saved_bytes
        .saturating_mul(10)
        .saturating_add(BYTES_PER_GB / 2)
        / BYTES_PER_GB;
    format!(
        "Saved videos use {}.{} GB, {} % of the recording disk.",
        tenths / 10,
        tenths % 10,
        share_percent(usage.saved_bytes, usage.volume_bytes),
    )
}

fn warning_line(usage: &SavedUsage) -> Option<&'static str> {
    crate::api::warning_fill_percent(usage)
        .is_some()
        .then_some(WARNING_LINE)
}

fn empty_state_line(videos: &[SavedVideo]) -> Option<&'static str> {
    videos.is_empty().then_some(EMPTY_STATE)
}

fn duration_label(seconds: f64) -> String {
    let total = seconds.max(0.0).floor();
    if total < 60.0 {
        format!("{total:.0} s")
    } else if total < 3_600.0 {
        format!("{:.0} min {:02.0} s", (total / 60.0).floor(), total % 60.0)
    } else {
        format!(
            "{:.0} h {:02.0} min",
            (total / 3_600.0).floor(),
            (total % 3_600.0 / 60.0).floor()
        )
    }
}

fn size_label(bytes: u64) -> String {
    if bytes >= BYTES_PER_GB {
        let tenths = bytes.saturating_mul(10).saturating_add(BYTES_PER_GB / 2) / BYTES_PER_GB;
        format!("{}.{} GB", tenths / 10, tenths % 10)
    } else if bytes >= BYTES_PER_MB {
        format!("{} MB", rounded_bytes(bytes, BYTES_PER_MB))
    } else if bytes >= BYTES_PER_KB {
        format!("{} KB", rounded_bytes(bytes, BYTES_PER_KB))
    } else {
        format!("{bytes} B")
    }
}

const fn rounded_bytes(bytes: u64, unit: u64) -> u64 {
    bytes.saturating_mul(2).saturating_add(unit) / (unit * 2)
}

fn row_heading(video: &SavedVideo) -> String {
    video
        .title
        .clone()
        .filter(|title| !title.is_empty())
        .unwrap_or_else(|| format!("{} — {}", video.camera, format_event_time(video.start)))
}

fn delete_question(heading: &str) -> String {
    format!("Delete {heading}? It is gone for good.")
}

#[component]
pub(crate) fn SavedVideos() -> impl IntoView {
    let list = LocalResource::new(crate::api::fetch_saved_list);
    let gate = crate::auth::gate_signal();
    let is_admin = Signal::derive(
        move || matches!(gate.get(), Gate::SignedIn(Identity { role, .. }) if role == "admin"),
    );
    view! {
        <PageShell active_path="/recordings">
            <section class="page-section" aria-labelledby="saved-heading">
                <p class="eyebrow">"Kept copies"</p>
                <h1 id="saved-heading">"Saved videos"</h1>
                {move || match list.get() {
                    None => view! { <Status
                        heading="Loading saved videos"
                        detail="Reading the saved list."
                        glyph=StatusGlyph::Recording
                    /> }.into_any(),
                    Some(Err(error)) => view! { <>
                        <p class="recording-error" role="alert">{format!("Saved videos are unavailable: {error}")}</p>
                        <button type="button" on:click=move |_| list.refetch()>"Retry"</button>
                    </> }.into_any(),
                    Some(Ok(answer)) => {
                        let usage = answer.usage;
                        let changed = Callback::new(move |()| list.refetch());
                        view! { <>
                            <p class="saved-cost">{cost_line(&usage)}</p>
                            {warning_line(&usage).map(|line| view! { <p class="saved-warning" role="status">{line}</p> })}
                            {empty_state_line(&answer.videos).map(|line| view! { <p class="saved-empty" role="status">{line}</p> })}
                            <ul class="saved-list">
                                {answer.videos.into_iter().map(|video| view! {
                                    <SavedRow video admin=is_admin changed/>
                                }).collect_view()}
                            </ul>
                        </> }.into_any()
                    }
                }}
            </section>
        </PageShell>
    }
}

#[component]
fn SavedRow(video: SavedVideo, admin: Signal<bool>, changed: Callback<()>) -> impl IntoView {
    let id = video.id;
    let heading = row_heading(&video);
    let camera = video.camera.clone();
    let start_text = format_event_time(video.start);
    let end_text = format_event_time(video.end);
    let duration = duration_label(video.duration);
    let size = size_label(video.bytes);
    let saver = video.saved_by.clone();
    let saved_time = format_event_time(video.saved_at);
    let event_chip = video.event.map(|event| format!("from event {event}"));
    let note = video.note.unwrap_or_default();
    let note_text = (!note.is_empty()).then(|| note.clone());
    let offers = StoredValue::new_local(DownloadSelection::offered_parts(part_download_urls(
        id,
        video.parts,
    )));
    let playing = RwSignal::new(false);
    let editing = RwSignal::new(false);
    let confirming = RwSignal::new(false);
    let busy = RwSignal::new(false);
    let error = RwSignal::new(None::<String>);
    let title_draft = RwSignal::new(video.title.unwrap_or_default());
    let note_draft = RwSignal::new(note);
    let ask_delete = StoredValue::new_local(format!("Delete {heading}"));
    let confirm_label = StoredValue::new_local(format!("Confirm delete {heading}"));
    let question = StoredValue::new_local(delete_question(&heading));

    view! {
            <li class="saved-row">
                <div class="saved-row-head">
                    <h2>{heading.clone()}</h2>
                    {event_chip.map(|chip| view! { <span class="saved-event-chip">{chip}</span> })}
                </div>
                <dl class="saved-facts">
                    <div><dt>"Camera"</dt><dd>{camera}</dd></div>
                    <div><dt>"Start"</dt><dd>{start_text}</dd></div>
                    <div><dt>"End"</dt><dd>{end_text}</dd></div>
                    <div><dt>"Length"</dt><dd>{duration}</dd></div>
                    <div><dt>"Size"</dt><dd>{size}</dd></div>
                    <div><dt>"Saved by"</dt><dd>{saver}</dd></div>
                    <div><dt>"Saved at"</dt><dd>{saved_time}</dd></div>
                </dl>
                {note_text.map(|note| view! { <p class="saved-note">{note}</p> })}
                <div class="saved-actions" role="group" aria-label=format!("Actions for {heading}")>
                    <button
                        type="button"
                        on:click=move |_| playing.update(|playing| *playing = !*playing)
                    >"Play"</button>
                    <DownloadOffers selection=offers/>
                    <button
                        type="button"
                        on:click=move |_| editing.update(|editing| *editing = !*editing)
                    >"Edit"</button>
                    {move || admin.get().then(|| view! { <>
                        <button type="button" class="saved-delete" disabled=move || busy.get()
                            on:click=move |_| confirming.set(true)
                        >{ask_delete.get_value()}</button>
                        {move || confirming.get().then(|| view! {
                            <div class="saved-delete-dialog" role="dialog" aria-modal="true"
                                aria-label="Delete saved video"
                            >
                                <p>{question.get_value()}</p>
                                <button type="button" on:click=move |_| {

    if busy.get_untracked() {
                                        return;
                                    }
                                    busy.set(true);
                                    confirming.set(false);
                                    error.set(None);
                                    let path = entry_url(id);
                                    leptos::task::spawn_local(async move {
                                        let answer = match send_without_body("DELETE", &path).await {
                                            Ok(response) if response.status() == 204 => Ok(()),
                                            Ok(response) => Err(format!(
                                                "request {path}: server returned HTTP {}",
                                                response.status()
                                            )),
                                            Err(message) => Err(message),
                                        };
                                        busy.set(false);
                                        match answer {
                                            Ok(()) => changed.run(()),
                                            Err(line) => error.set(Some(line)),
                                        }
                                    });
                                }>{confirm_label.get_value()}</button>
                                <button type="button" on:click=move |_| confirming.set(false)>"Cancel"</button>
                            </div>
                        })}
                    </> })}
                </div>
                {move || playing.get().then(|| view! {
                    <video class="saved-player" controls src=player_url(id) preload="metadata"></video>
                })}
                {move || editing.get().then(|| view! {
                    <div class="saved-edit">
                        <label>
                            <span>"Title"</span>
                            <input type="text" name="title" prop:value=title_draft
                                on:input=move |event| title_draft.set(event_target_value(&event))
                            />
                        </label>
                        <label>
                            <span>"Note"</span>
                            <textarea name="note" prop:value=note_draft
                                on:input=move |event| note_draft.set(event_target_value(&event))
                            ></textarea>
                        </label>
                        <button type="button" disabled=move || busy.get()
                            on:click=move |_| {

    if busy.get_untracked() {
                                    return;
                                }
                                busy.set(true);
                                error.set(None);
                                let body = SavedEdit {
                                    title: title_draft.get_untracked(),
                                    note: note_draft.get_untracked(),
                                };
                                let path = entry_url(id);
                                leptos::task::spawn_local(async move {
                                    let answer = match put_json(&path, &body).await {
                                        Ok(response) if response.status() == 200 => Ok(()),
                                        Ok(response) => Err(format!(
                                            "request {path}: server returned HTTP {}",
                                            response.status()
                                        )),
                                        Err(message) => Err(message),
                                    };
                                    busy.set(false);
                                    editing.set(false);
                                    match answer {
                                        Ok(()) => changed.run(()),
                                        Err(line) => error.set(Some(line)),
                                    }
                                });
                            }
                        >"Save changes"</button>
                    </div>
                })}
                {move || error.get().map(|text| view! { <p class="recording-error" role="alert">{text}</p> })}
            </li>
        }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn usage(saved_bytes: u64, volume_bytes: u64, warn_percent: u64) -> SavedUsage {
        SavedUsage {
            saved_bytes,
            volume_bytes,
            max_percent: 30,
            warn_percent,
        }
    }

    #[test]
    fn the_cost_line_states_gigabytes_to_one_decimal_and_a_whole_percent() {
        assert_eq!(
            cost_line(&usage(1_500_000_000, 10_000_000_000, 20)),
            "Saved videos use 1.5 GB, 15 % of the recording disk."
        );
    }

    #[test]
    fn gigabytes_round_to_one_decimal_even_below_a_gigabyte() {
        assert_eq!(
            cost_line(&usage(999_999_999, 10_000_000_000, 20)),
            "Saved videos use 1.0 GB, 10 % of the recording disk."
        );
        assert_eq!(
            cost_line(&usage(0, 10_000_000_000, 20)),
            "Saved videos use 0.0 GB, 0 % of the recording disk."
        );
    }

    #[test]
    fn the_share_percent_rounds_to_the_whole_percent() {
        assert_eq!(share_percent(1, 3), 33);
        assert_eq!(share_percent(2, 3), 67);
        assert_eq!(share_percent(1, 200), 1);
        assert_eq!(share_percent(0, 0), 0);
    }

    #[test]
    fn the_warning_line_shows_at_the_warn_level_and_not_below_it() {
        assert!(warning_line(&usage(20_000_000_000, 100_000_000_000, 20)).is_some());
        assert!(warning_line(&usage(50_000_000_000, 100_000_000_000, 20)).is_some());
        assert_eq!(
            warning_line(&usage(19_000_000_000, 100_000_000_000, 20)),
            None
        );
        assert_eq!(warning_line(&usage(0, 0, 20)), None);
    }

    #[test]
    fn the_empty_line_shows_only_for_an_empty_list() {
        assert_eq!(empty_state_line(&[]), Some(EMPTY_STATE));
        let video = SavedVideo {
            id: 1,
            camera: "front".to_owned(),
            start: 0.0,
            end: 1.0,
            duration: 1.0,
            bytes: 1,
            parts: 1,
            event: None,
            title: None,
            note: None,
            saved_by: "cvan".to_owned(),
            saved_at: 0.0,
        };
        assert_eq!(empty_state_line(&[video]), None);
    }

    #[test]
    fn a_titled_row_keeps_its_title() {
        let video = SavedVideo {
            title: Some("Garage door".to_owned()),
            ..SavedVideo {
                id: 1,
                camera: "front".to_owned(),
                start: 0.0,
                end: 1.0,
                duration: 1.0,
                bytes: 1,
                parts: 1,
                event: None,
                title: None,
                note: None,
                saved_by: "cvan".to_owned(),
                saved_at: 0.0,
            }
        };
        assert_eq!(row_heading(&video), "Garage door");
    }

    #[test]
    fn duration_labels_switch_unit_with_length() {
        assert_eq!(duration_label(-3.0), "0 s");
        assert_eq!(duration_label(59.9), "59 s");
        assert_eq!(duration_label(90.0), "1 min 30 s");
        assert_eq!(duration_label(3_600.0), "1 h 00 min");
        assert_eq!(duration_label(3_661.0), "1 h 01 min");
    }

    #[test]
    fn size_labels_switch_unit_with_size() {
        assert_eq!(size_label(0), "0 B");
        assert_eq!(size_label(999), "999 B");
        assert_eq!(size_label(1_500), "2 KB");
        assert_eq!(size_label(2_500_000), "3 MB");
        assert_eq!(size_label(2_400_000), "2 MB");
        assert_eq!(size_label(2_500_000_000), "2.5 GB");
    }

    #[test]
    fn the_player_points_at_the_stitched_video_route() {
        assert_eq!(player_url(7), "/corvette/api/v1/saved/7/video.mp4");
    }

    #[test]
    fn later_parts_are_offered_on_their_own_download_routes() {
        assert_eq!(
            part_download_urls(7, 1),
            vec!["/corvette/api/v1/saved/7/download.mp4".to_owned()]
        );
        assert_eq!(
            part_download_urls(7, 3),
            vec![
                "/corvette/api/v1/saved/7/download.mp4".to_owned(),
                "/corvette/api/v1/saved/7/part-2.download.mp4".to_owned(),
                "/corvette/api/v1/saved/7/part-3.download.mp4".to_owned(),
            ]
        );
    }

    #[test]
    fn the_delete_question_names_the_video_and_says_it_is_final() {
        assert_eq!(
            delete_question("Garage door"),
            "Delete Garage door? It is gone for good."
        );
    }
}
