//! The occupancy sensor fed by track lines: the alert-label gate on `Start`, the release by track id on `End`.

use corvette_nvr::mqtt::service::StateUpdate;
use corvette_nvr::mqtt_source::Occupancy;

fn start(camera: &str, track: &str, label: &str) -> Vec<u8> {
    format!("1\ts\t{camera}\t{track}\t{label}\t0\t0\t1\t1\t-\t-\t1\t1\n").into_bytes()
}

fn end(camera: &str, track: &str) -> Vec<u8> {
    format!("1\te\t{camera}\t{track}\t1\n").into_bytes()
}

fn occupied(camera: &str) -> StateUpdate {
    StateUpdate::Occupancy {
        camera: camera.to_owned(),
        occupied: true,
    }
}

fn released(camera: &str) -> StateUpdate {
    StateUpdate::Occupancy {
        camera: camera.to_owned(),
        occupied: false,
    }
}

#[test]
fn an_alert_label_start_line_occupies_the_camera() {
    let mut occupancy = Occupancy::default();
    assert_eq!(
        occupancy.apply(&start("front", "1", "person")),
        Some(occupied("front"))
    );
    assert_eq!(
        occupancy.apply(&start("front", "2", "car")),
        None,
        "a second member holds the camera open"
    );
}

#[test]
fn a_start_line_outside_the_alert_labels_changes_nothing() {
    let mut occupancy = Occupancy::default();
    assert_eq!(occupancy.apply(&start("front", "9", "dog")), None);
    assert_eq!(
        occupancy.apply(&start("front", "1", "person")),
        Some(occupied("front")),
        "the unlisted start left the camera unoccupied, so person still flips it on"
    );
}

#[test]
fn only_a_removed_member_flips_the_camera_off() {
    let mut occupancy = Occupancy::default();
    assert_eq!(occupancy.apply(&start("front", "9", "dog")), None);
    assert_eq!(
        occupancy.apply(&end("front", "9")),
        None,
        "an end for a track that never occupied changes nothing"
    );
    assert_eq!(
        occupancy.apply(&start("front", "1", "person")),
        Some(occupied("front"))
    );
    assert_eq!(occupancy.apply(&start("front", "2", "car")), None);
    assert_eq!(
        occupancy.apply(&end("front", "1")),
        None,
        "a member remains open, so the camera holds"
    );
    assert_eq!(
        occupancy.apply(&end("front", "2")),
        Some(released("front")),
        "the last member leaving flips the camera off"
    );
    assert_eq!(
        occupancy.apply(&end("front", "2")),
        None,
        "an end for an already-released track changes nothing"
    );
}

#[test]
fn an_alert_labels_override_moves_the_occupancy_gate() {
    let mut occupancy = Occupancy::new(vec![("front".to_owned(), vec!["dog".to_owned()])]);
    assert_eq!(
        occupancy.apply(&start("front", "1", "dog")),
        Some(occupied("front")),
        "the camera's own alert labels admit the dog"
    );
    assert_eq!(
        occupancy.apply(&start("front", "2", "person")),
        None,
        "person holds no place on this camera"
    );
    assert_eq!(
        occupancy.apply(&start("yard", "1", "dog")),
        None,
        "a camera absent from the list keeps the default person and car"
    );
    assert_eq!(
        occupancy.apply(&start("yard", "2", "person")),
        Some(occupied("yard"))
    );
}
