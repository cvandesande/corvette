use corvette_detect_proto::{
    AliveLine, AliveState, DecodeError, HeaderError, LineError, Reply, Request, TrackFrame,
    TrackInfo, decode_alive_line, decode_track_line, encode_alive_line, encode_track_line,
    track_line_sequence,
};

fn frame(kind_byte: u8, declared: u32, body: &[u8]) -> Vec<u8> {
    let mut out = vec![3, kind_byte];
    out.extend_from_slice(&declared.to_le_bytes());
    out.extend_from_slice(body);
    out
}

fn info() -> TrackInfo {
    TrackInfo {
        camera: "front".to_owned(),
        track_id: "7".to_owned(),
        label: "person".to_owned(),
        bounds: [0.1, 0.2, 0.3, 0.4],
        zones: vec!["drive".to_owned()],
        first_motion: None,
        last_seen: 12.5,
    }
}

fn alive_line() -> AliveLine {
    AliveLine {
        camera: "front".to_owned(),
        sequence: 7,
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
fn every_prefix_of_an_infer_request_is_refused() {
    let tensor_bytes = vec![0_u8; 1_228_800];
    let tensor = <&[u8; 1_228_800]>::try_from(tensor_bytes.as_slice()).expect("tensor fits");
    let request = Request::InferRequest {
        id: 3,
        deadline_ms: 500,
        tensor,
    };
    let full = request.encode();
    assert_eq!(
        Request::decode(&full).expect("the full frame decodes"),
        request
    );
    for len in 0..full.len() {
        assert!(
            Request::decode(&full[..len]).is_err(),
            "a prefix of {len} bytes was accepted"
        );
    }
}

#[test]
fn every_prefix_of_a_raw_reply_is_refused() {
    let reply = Reply::Raw {
        id: 3,
        values: vec![0.0; 420_000],
    };
    let full = reply.encode().expect("a raw reply encodes");
    assert_eq!(Reply::decode(&full).expect("the full frame decodes"), reply);
    for len in 0..full.len() {
        assert!(
            Reply::decode(&full[..len]).is_err(),
            "a prefix of {len} bytes was accepted"
        );
    }
}

#[test]
fn every_prefix_of_a_health_reply_is_refused() {
    let health = Reply::Health {
        id: 300,
        cpu_usec: 40,
        mem_current: 123_456_789,
        mem_max: u64::MAX,
        model: "yolov9t-640".to_string(),
        device: "AMD Radeon RX 560 Series".to_string(),
    };
    let full = health.encode().expect("a health reply encodes");
    assert_eq!(
        Reply::decode(&full).expect("the full frame decodes"),
        health
    );
    for len in 0..full.len() {
        assert!(
            Reply::decode(&full[..len]).is_err(),
            "a prefix of {len} bytes was accepted"
        );
    }
}

#[test]
fn an_oversize_declared_length_is_refused_by_both_frame_decoders() {
    assert_eq!(
        Request::decode(&frame(0x03, 1_680_009, &[])),
        Err(DecodeError::Header(HeaderError::BodyTooLarge(1_680_009)))
    );
    assert_eq!(
        Request::decode(&frame(0x01, u32::MAX, &[])),
        Err(DecodeError::Header(HeaderError::BodyTooLarge(u32::MAX)))
    );
    assert_eq!(
        Reply::decode(&frame(0x81, 1_680_009, &[])),
        Err(DecodeError::Header(HeaderError::BodyTooLarge(1_680_009)))
    );
    assert_eq!(
        Reply::decode(&frame(0x8F, u32::MAX, &[])),
        Err(DecodeError::Header(HeaderError::BodyTooLarge(u32::MAX)))
    );
}

#[test]
fn every_prefix_of_a_track_line_is_refused() {
    let line = encode_track_line(&TrackFrame::Start(info()), 7);
    let (last, body) = line.split_last().expect("an encoded line has bytes");
    assert_eq!(*last, b'\n', "an encoded line ends with a newline");
    decode_track_line(body).expect("the whole line decodes");
    for len in 0..body.len() {
        assert!(
            decode_track_line(&body[..len]).is_err(),
            "a prefix of {len} bytes was accepted"
        );
    }
}

#[test]
fn every_prefix_of_an_alive_line_is_refused() {
    let line = encode_alive_line(&alive_line());
    let (last, body) = line.split_last().expect("an encoded line has bytes");
    assert_eq!(*last, b'\n', "an encoded line ends with a newline");
    decode_alive_line(body).expect("the whole line decodes");
    for len in 0..body.len() {
        assert!(
            decode_alive_line(&body[..len]).is_err(),
            "a prefix of {len} bytes was accepted"
        );
    }
}

#[test]
fn a_truncated_line_yields_no_sequence() {
    let line = encode_track_line(&TrackFrame::Start(info()), 7);
    assert_eq!(track_line_sequence(&line), Some(7));
    let body = &line[..line.len() - 1];
    for len in 0..body.len() {
        assert_eq!(
            track_line_sequence(&body[..len]),
            None,
            "a prefix of {len} bytes must not carry a sequence"
        );
    }
}

#[test]
fn a_sequence_number_beyond_the_u64_range_is_refused_by_every_reader() {
    let too_big = "18446744073709551616";
    assert_eq!(
        decode_track_line(format!("1\te\tfront\tt\t{too_big}").as_bytes()),
        Err(LineError::Number("sequence"))
    );
    assert_eq!(
        decode_track_line(format!("1\tm\tfront\t{too_big}\t7").as_bytes()),
        Err(LineError::Number("second"))
    );
    assert_eq!(
        track_line_sequence(format!("1\te\tfront\tt\t{too_big}\n").as_bytes()),
        None
    );
    let alive = format!("1\ta\tfront\t1\t2\t3\t4\t0\t0\tok\t{too_big}");
    assert_eq!(
        decode_alive_line(alive.as_bytes()),
        Err(LineError::Number("sequence"))
    );
}
