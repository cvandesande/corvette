use corvette_detect_proto::{
    AliveLine, AliveState, LineError, TrackFrame, TrackInfo, decode_alive_line, decode_track_line,
    encode_alive_line, encode_track_line, track_line_sequence,
};

const SEQ: u64 = 7;

fn info() -> TrackInfo {
    TrackInfo {
        camera: "front".to_owned(),
        track_id: "7".to_owned(),
        label: "person".to_owned(),
        bounds: [0.1, 0.2, 0.3, 0.4],
        zones: vec!["drive".to_owned(), "back yard".to_owned()],
        first_motion: None,
        last_seen: 12.5,
    }
}

fn round_trip(frame: &TrackFrame) -> TrackFrame {
    let line = encode_track_line(frame, SEQ);
    assert_eq!(*line.last().expect("line ends"), b'\n');
    let body = &line[..line.len() - 1];
    assert!(!body.contains(&b'\n'), "frame body carries a newline");
    decode_track_line(body).expect("line decodes")
}

fn alive_line() -> AliveLine {
    AliveLine {
        camera: "front".to_owned(),
        sequence: SEQ,
        second: 1_780_000_000,
        produced_through: 42,
        processed_through: 40,
        processed_in_second: 5,
        skipped_from_ms: 1_780_000_000_200,
        skipped_to_ms: 1_780_000_000_800,
        state: AliveState::Ok,
    }
}

#[test]
fn start_update_and_end_round_trip_byte_for_byte() {
    for frame in [
        TrackFrame::Start(info()),
        TrackFrame::Update(TrackInfo {
            first_motion: Some(9.25),
            ..info()
        }),
        TrackFrame::End {
            camera: "back".to_owned(),
            track_id: "12".to_owned(),
        },
        TrackFrame::Motion {
            camera: "front".to_owned(),
            second: 1_780_000_000,
        },
    ] {
        assert_eq!(round_trip(&frame), frame);
    }
}

#[test]
fn a_motion_tick_line_is_version_kind_camera_second_and_sequence() {
    let line = encode_track_line(
        &TrackFrame::Motion {
            camera: "front".to_owned(),
            second: 1_780_000_000,
        },
        SEQ,
    );
    assert_eq!(&line, b"1\tm\tfront\t1780000000\t7\n");
}

#[test]
fn the_sequence_number_is_the_last_field_of_every_kind_and_reads_back() {
    let cases = [
        encode_track_line(&TrackFrame::Start(info()), 11),
        encode_track_line(
            &TrackFrame::End {
                camera: "f".to_owned(),
                track_id: "1".to_owned(),
            },
            12,
        ),
        encode_track_line(
            &TrackFrame::Motion {
                camera: "f".to_owned(),
                second: 5,
            },
            13,
        ),
        encode_alive_line(&alive_line()),
    ];
    let sequences: Vec<Option<u64>> = cases.iter().map(|line| track_line_sequence(line)).collect();
    assert_eq!(sequences, vec![Some(11), Some(12), Some(13), Some(SEQ)]);
}

#[test]
fn an_alive_line_round_trips_and_decodes_its_state() {
    let line = encode_alive_line(&alive_line());
    let body = &line[..line.len() - 1];
    assert_eq!(
        decode_alive_line(body).expect("alive decodes"),
        alive_line()
    );
    let unavailable = AliveLine {
        state: AliveState::Unavailable,
        skipped_from_ms: 0,
        skipped_to_ms: 0,
        processed_in_second: 0,
        ..alive_line()
    };
    let line = encode_alive_line(&unavailable);
    assert!(
        String::from_utf8_lossy(&line).contains("\tunavailable\t7\n"),
        "the state word and trailing sequence are on the wire"
    );
    assert_eq!(
        decode_alive_line(&line[..line.len() - 1]).expect("decodes"),
        unavailable
    );
}

#[test]
fn an_alive_line_names_its_faults_and_the_track_reader_leaves_it_unknown() {
    let line = encode_alive_line(&alive_line());
    assert_eq!(
        decode_track_line(&line),
        Err(LineError::Kind(b'a')),
        "the track-line reader reports the alive kind as unknown"
    );
    assert_eq!(decode_alive_line(&line[..line.len() - 1]), Ok(alive_line()));
    let bad_state = b"1\ta\tfront\t1\t2\t3\t4\t0\t0\tnope\t9";
    assert_eq!(decode_alive_line(bad_state), Err(LineError::State("state")));
    let short = b"1\ta\tfront\t1\t2";
    assert_eq!(
        decode_alive_line(short),
        Err(LineError::Fields {
            wanted: 9,
            found: 3
        })
    );
}

#[test]
fn fields_after_the_sequence_are_ignored() {
    let mut end = encode_track_line(
        &TrackFrame::End {
            camera: "f".to_owned(),
            track_id: "1".to_owned(),
        },
        SEQ,
    );
    end.pop();
    end.extend_from_slice(b"\tfuture\t8\n");
    assert_eq!(
        decode_track_line(&end[..end.len() - 1]).expect("extra fields ignored"),
        TrackFrame::End {
            camera: "f".to_owned(),
            track_id: "1".to_owned(),
        }
    );
    assert_eq!(track_line_sequence(&end), Some(SEQ));
}

#[test]
fn separators_and_newlines_survive_the_escape() {
    let tricky = TrackFrame::Start(TrackInfo {
        camera: "cam\t1".to_owned(),
        track_id: "t,2".to_owned(),
        label: "a%b\n\r".to_owned(),
        bounds: [-0.5, 0.0, 1.0, 0.1],
        zones: vec!["z,1".to_owned(), "z%2".to_owned()],
        first_motion: Some(-3.75),
        last_seen: 0.0,
    });
    assert_eq!(round_trip(&tricky), tricky);
}

#[test]
fn negative_bounds_and_fractional_times_round_trip() {
    let frame = TrackFrame::Update(TrackInfo {
        bounds: [0.333_333_333_333_333_3, 0.666_666_666_666_666_6, 1.0, 0.0],
        first_motion: Some(0.1),
        last_seen: 1_699_999_999.123,
        ..info()
    });
    assert_eq!(round_trip(&frame), frame);
}

#[test]
fn unknown_version_and_kind_are_named() {
    let line = encode_track_line(&TrackFrame::Start(info()), SEQ);
    let mut body = line[..line.len() - 1].to_vec();
    body[0] = b'9';
    assert_eq!(decode_track_line(&body), Err(LineError::Version(b'9')));
    body[0] = b'1';
    body[2] = b'x';
    assert_eq!(decode_track_line(&body), Err(LineError::Kind(b'x')));
}

#[test]
fn field_count_and_number_and_escape_faults_are_named() {
    let missing = b"1\tu\tfront\t7";
    assert_eq!(
        decode_track_line(missing),
        Err(LineError::Fields {
            wanted: 11,
            found: 2
        })
    );
    let missing_sequence = b"1\te\tfront\t7";
    assert_eq!(
        decode_track_line(missing_sequence),
        Err(LineError::Fields {
            wanted: 3,
            found: 2
        })
    );
    let bad_number = b"1\ts\tfront\t7\tperson\t0.1\t0.2\t0.3\t0.4\t-\t-\tnotanumber\t5";
    assert_eq!(
        decode_track_line(bad_number),
        Err(LineError::Number("last_seen"))
    );
    let broken_escape = b"1\te\tfr%2ont\t7\t5";
    assert_eq!(decode_track_line(broken_escape), Err(LineError::Escape));
    let tick_missing_field = b"1\tm\tfront";
    assert_eq!(
        decode_track_line(tick_missing_field),
        Err(LineError::Fields {
            wanted: 3,
            found: 1
        })
    );
    let tick_not_a_number = b"1\tm\tfront\tsoon\t5";
    assert_eq!(
        decode_track_line(tick_not_a_number),
        Err(LineError::Number("second"))
    );
    let sequence_not_a_number = b"1\tm\tfront\t5\tsoon";
    assert_eq!(
        decode_track_line(sequence_not_a_number),
        Err(LineError::Number("sequence"))
    );
    for fractional_or_negative in ["-5", "1780000000.5"] {
        let line = format!("1\tm\tfront\t{fractional_or_negative}\t6");
        assert_eq!(
            decode_track_line(line.as_bytes()),
            Err(LineError::Number("second")),
            "a whole unsigned second is the only tick value"
        );
    }
}

#[test]
fn a_line_without_the_kind_separator_is_rejected() {
    let line = encode_track_line(
        &TrackFrame::End {
            camera: "f".to_owned(),
            track_id: "1".to_owned(),
        },
        SEQ,
    );
    let mut body = line[..line.len() - 1].to_vec();
    body[3] = b'x';
    assert_eq!(decode_track_line(&body), Err(LineError::Shape));
}

#[test]
fn a_line_terminator_is_not_part_of_the_frame() {
    let line = encode_track_line(
        &TrackFrame::End {
            camera: "f".to_owned(),
            track_id: "1".to_owned(),
        },
        SEQ,
    );
    // With the sequence last, a line passed whole lands its terminator in the sequence field, and the line is still refused.
    assert_eq!(decode_track_line(&line), Err(LineError::Number("sequence")));
}
