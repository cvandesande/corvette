//! `GET /corvette/api/v1/pictures/<camera>/<epoch-ms>`: the nearest stored picture,
//! read from the strip minute files under the chunk route's identity and error-code rules.

use crate::api_server::activity::percent_decode;
use crate::api_server::camera_enabled;
use crate::api_server::config::ConfigSource;
use crate::api_server::detection::Relay;
use crate::api_server::download::camera_name_is_plain;
use crate::api_server::{
    API_PREFIX, Request, Response, bad_request, camera_not_found, config_unavailable,
    error_response, log_event, no_picture,
};
use crate::strip_store;
use std::borrow::Cow;
use std::path::Path;

/// Half-width of the window the route searches on each side of the asked instant.
const NEAREST_WITHIN_MS: u64 = 2_000;

pub(crate) struct PictureAddress<'a> {
    camera: &'a str,
    epoch_ms: &'a str,
}

pub(crate) fn picture_parts(path: &str) -> Option<PictureAddress<'_>> {
    let rest = path.strip_prefix(&format!("{API_PREFIX}pictures/"))?;
    let (camera, epoch_ms) = rest.split_once('/')?;
    let plain = |segment: &str| !segment.is_empty() && !segment.contains('/');
    (plain(camera) && plain(epoch_ms)).then_some(PictureAddress { camera, epoch_ms })
}

fn whole_digits(text: &str) -> Option<i64> {
    (!text.is_empty() && text.bytes().all(|byte| byte.is_ascii_digit()))
        .then(|| text.parse::<i64>().ok())
        .flatten()
}

pub(crate) async fn handle(
    request: &Request,
    config: &ConfigSource,
    detection: &Relay,
    media_root: &Path,
    address: PictureAddress<'_>,
) -> Response {
    let camera = match percent_decode(address.camera) {
        Ok(camera) => camera,
        Err(reason) => return bad_request(&reason),
    };
    let Some(epoch_ms) = whole_digits(address.epoch_ms) else {
        return bad_request("`epoch-ms` must be a whole number of milliseconds");
    };
    if !camera_name_is_plain(&camera) {
        return camera_not_found();
    }
    let granted = match config
        .camera_for_role(request.camera_access(), &camera)
        .await
    {
        Ok(found) => found,
        Err(err) => return config_unavailable(&err),
    };
    let Some(mut entry) = granted else {
        return camera_not_found();
    };
    let flags = camera_enabled::cached_flags(detection).await;
    camera_enabled::apply_flags(std::slice::from_mut(&mut entry), &flags);
    if !entry.enabled {
        return no_picture();
    }
    let root = media_root.to_path_buf();
    let reader_camera = camera.clone();
    let found = tokio::task::spawn_blocking(move || {
        strip_store::read_nearest(&root, &reader_camera, epoch_ms, NEAREST_WITHIN_MS)
    })
    .await;
    match found {
        Ok(Ok(Some(record))) => Response {
            status: Cow::Borrowed("200 OK"),
            body: record.jpeg,
            content_type: Cow::Borrowed("image/jpeg"),
            cache_control: Cow::Borrowed("no-store"),
            extra: Vec::new(),
            stream: None,
        },
        Ok(Ok(None)) => error_response(
            "404 Not Found",
            "no_preview",
            "No picture is stored within two seconds of the asked time.",
        ),
        Ok(Err(_)) | Err(_) => {
            log_event("scrub", "picture-unreadable", format!("camera={camera}"));
            error_response(
                "503 Service Unavailable",
                "recording_unavailable",
                "The stored pictures could not be read.",
            )
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn picture_parts_accepts_only_two_plain_segments() {
        assert!(picture_parts("/corvette/api/v1/pictures/front/1000").is_some());
        for path in [
            "/corvette/api/v1/pictures/front",
            "/corvette/api/v1/pictures/front/1000/1",
            "/corvette/api/v1/pictures//1000",
            "/corvette/api/v1/pictures/front/",
            "/corvette/api/v1/picturesx/front/1000",
        ] {
            assert!(picture_parts(path).is_none(), "path {path:?}");
        }
    }

    #[test]
    fn whole_digits_accepts_digit_runs_only_inside_the_i64_range() {
        assert_eq!(whole_digits("0"), Some(0));
        assert_eq!(whole_digits("1700000000000"), Some(1_700_000_000_000));
        assert_eq!(whole_digits("007"), Some(7));
        for text in ["", "a", "-1", "+1", "1.5", " 1", "1".repeat(30).as_str()] {
            assert!(whole_digits(text).is_none(), "text {text:?}");
        }
    }
}
