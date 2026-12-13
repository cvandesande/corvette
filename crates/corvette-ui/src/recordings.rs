//! The `/recordings` page: choosing continuous footage and playing it back.

use leptos::prelude::*;

use crate::browser::{EventOpening, RecordingControls, RecordingPlayback, provide_browser};
use crate::shell::{PageShell, StatusGlyph};

/// Renders the recording browser behind the route-level lazy boundary.
#[component]
pub(crate) fn RecordingBrowser() -> impl IntoView {
    provide_browser(EventOpening::Inline, StatusGlyph::Recording);

    view! {
        <PageShell active_path="/recordings">
            <section id="recordings" class="page-section" aria-label="Recording playback">
                <p class="eyebrow">"Playback"</p>
                <h1>"Recordings"</h1>
                <RecordingControls/>
                <RecordingPlayback/>
            </section>
        </PageShell>
    }
}
