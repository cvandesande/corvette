//! The API's camera facts, built in-process from the loaded camera file.

use std::collections::BTreeMap;

use crate::detect::{AccessConfig, CameraConfig, Config};
use corvette_api::{CameraEntry, FrigateConfig};

/// File cameras become list entries with their label, order, detection
/// size and boot value, and `[access] roles` becomes the role map.
///
/// Absent `[access]` maps to the same fail-closed empty role map an absent
/// backing `auth` produces.
#[must_use]
pub fn from_camera_file(file: &Config) -> FrigateConfig {
    FrigateConfig::from_camera_entries(
        file.cameras.iter().map(camera_entry),
        role_map(file.access.as_ref()),
    )
}

fn camera_entry(camera: &CameraConfig) -> CameraEntry {
    CameraEntry {
        name: camera.name.clone(),
        display_name: camera.display.clone(),
        order: entry_order(camera.order),
        detect_width: camera.width,
        detect_height: camera.height,
        enabled: camera.enabled,
    }
}

fn entry_order(order: i64) -> i32 {
    i32::try_from(order).unwrap_or(if order > 0 { i32::MAX } else { i32::MIN })
}

fn role_map(access: Option<&AccessConfig>) -> BTreeMap<String, Vec<String>> {
    let Some(roles) = access.and_then(|access| access.roles.as_object()) else {
        return BTreeMap::new();
    };
    roles
        .iter()
        .filter_map(|(role, cameras)| {
            Some((
                role.clone(),
                // A non-string name drops the whole role: an empty list would grant everything.
                cameras
                    .as_array()?
                    .iter()
                    .map(|n| n.as_str().map(str::to_owned))
                    .collect::<Option<Vec<_>>>()?,
            ))
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::detect::{DEFAULT_RENDER_NODE, Decode};
    use std::path::PathBuf;
    use std::time::Duration;

    fn camera(name: &str, display: &str, order: i64, enabled: bool) -> CameraConfig {
        CameraConfig {
            track: vec!["person".to_owned()],
            alert_labels: vec!["person".to_owned(), "car".to_owned()],
            name: name.to_owned(),
            display: display.to_owned(),
            order,
            width: 640,
            height: 480,
            fps: 5,
            decode: Decode::Cpu,
            render_node: DEFAULT_RENDER_NODE.to_owned(),
            enabled,
            confirm_threshold: 0.7,
            area: None,
            source: None,
        }
    }

    fn file(roles: Option<serde_json::Value>, cameras: Vec<CameraConfig>) -> Config {
        Config {
            worker_socket: PathBuf::from("/unused/worker.sock"),
            labels: PathBuf::from("/unused/labels.txt"),
            deadline: Duration::from_secs(1),
            access: roles.map(|roles| AccessConfig { roles }),
            media: None,
            cameras,
            mqtt: None,
            web: None,
            log: crate::detect::LogConfig::default(),
        }
    }

    fn names_for(config: &Config, role: &str) -> Vec<String> {
        from_camera_file(config)
            .camera_entries_for_role(role)
            .into_iter()
            .map(|entry| entry.name)
            .collect()
    }

    #[test]
    fn file_camera_maps_label_order_sizes_and_enabled_to_the_entry() {
        let file = file(
            Some(serde_json::json!({ "admin": [] })),
            vec![camera("front", "Front door", 3, true)],
        );
        assert_eq!(
            from_camera_file(&file).camera_entries_for_role("admin"),
            vec![CameraEntry {
                name: "front".to_owned(),
                display_name: "Front door".to_owned(),
                order: 3,
                detect_width: 640,
                detect_height: 480,
                enabled: true,
            }]
        );
    }

    #[test]
    fn display_from_the_file_reaches_the_entry_verbatim() {
        let file = file(
            Some(serde_json::json!({ "admin": [] })),
            vec![camera("back", "back", 0, true)],
        );
        let entry = &from_camera_file(&file).camera_entries_for_role("admin")[..];
        assert_eq!(entry[0].display_name, "back");
    }

    #[test]
    fn order_decides_first_and_name_breaks_a_tie() {
        let file = file(
            Some(serde_json::json!({ "admin": [] })),
            vec![
                camera("west", "west", 0, true),
                camera("east", "east", 1, true),
                camera("attic", "attic", 1, true),
            ],
        );
        assert_eq!(names_for(&file, "admin"), ["west", "attic", "east"]);
    }

    #[test]
    fn a_disabled_camera_is_the_boot_off_value_and_is_not_listed() {
        let file = file(
            Some(serde_json::json!({ "admin": [] })),
            vec![camera("living", "Living room", 0, false)],
        );
        assert!(names_for(&file, "admin").is_empty());
        assert_eq!(
            from_camera_file(&file)
                .camera_entries_for_role_including_off("admin")
                .iter()
                .map(|entry| (entry.name.as_str(), entry.enabled))
                .collect::<Vec<_>>(),
            [("living", false)]
        );
    }

    #[test]
    fn listed_role_sees_listed_names_and_an_absent_role_sees_nothing() {
        let file = file(
            Some(serde_json::json!({ "viewer": ["front"], "admin": [] })),
            vec![
                camera("front", "front", 0, true),
                camera("back", "back", 1, true),
            ],
        );
        assert_eq!(names_for(&file, "viewer"), ["front"]);
        assert_eq!(names_for(&file, "admin"), ["front", "back"]);
        assert!(names_for(&file, "auditor").is_empty());
        assert!(names_for(&file, "").is_empty());
    }

    #[test]
    fn absent_access_fails_closed_like_an_absent_backing_auth() {
        let file = file(None, vec![camera("front", "front", 0, true)]);
        assert!(names_for(&file, "admin").is_empty());
    }

    #[test]
    fn empty_access_roles_fail_closed_like_an_empty_backing_roles_map() {
        let file = file(
            Some(serde_json::json!({})),
            vec![camera("front", "front", 0, true)],
        );
        assert!(names_for(&file, "admin").is_empty());
    }

    #[test]
    fn a_role_list_with_a_non_string_name_grants_nothing() {
        let file = file(
            Some(serde_json::json!({ "admin": ["front", 2] })),
            vec![camera("front", "front", 0, true)],
        );
        assert!(names_for(&file, "admin").is_empty());
    }

    #[test]
    fn orders_outside_the_entry_range_saturate() {
        let file = file(
            Some(serde_json::json!({ "admin": [] })),
            vec![
                camera("top", "top", i64::from(i32::MAX) + 1, true),
                camera("bottom", "bottom", i64::from(i32::MIN) - 1, true),
            ],
        );
        let entries = from_camera_file(&file).camera_entries_for_role("admin");
        assert_eq!(
            entries
                .iter()
                .map(|entry| (entry.name.as_str(), entry.order))
                .collect::<Vec<_>>(),
            [("bottom", i32::MIN), ("top", i32::MAX)]
        );
    }
}
