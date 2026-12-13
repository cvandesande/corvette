//! Lazy route boundary for the saved videos page.

use leptos::prelude::*;
use leptos_router::{LazyRoute, lazy_route};

#[lazy_route]
impl LazyRoute for crate::RecordingsRoute {
    fn data() -> Self {
        Self
    }

    fn view(this: Self) -> AnyView {
        let _ = this;
        view! { <crate::SavedVideos/> }.into_any()
    }
}
