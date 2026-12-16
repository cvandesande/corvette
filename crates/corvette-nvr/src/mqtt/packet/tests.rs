use super::*;

fn full_connect() -> Connect {
    Connect {
        client_id: "corvette".to_string(),
        keepalive_secs: 30,
        clean_session: true,
        last_will: Some(LastWill {
            topic: "corvette/available".to_string(),
            payload: b"offline".to_vec(),
            qos: QoS::AtLeastOnce,
            retain: true,
        }),
        username: Some("user".to_string()),
        password: Some("secret".to_string()),
    }
}

fn round_trip(packet: &Packet) {
    let bytes = encode(packet).expect("encode");
    match decode(&bytes, MAX_REMAINING_LENGTH).expect("decode") {
        Decoded::Complete {
            packet: decoded,
            used,
        } => {
            assert_eq!(&decoded, packet, "round trip changed the packet");
            assert_eq!(used, bytes.len(), "decoder under-consumed");
        }
        Decoded::NeedMore => panic!("complete buffer reported as need-more"),
    }
}

#[test]
fn every_packet_type_round_trips() {
    let cases = vec![
        Packet::Connect(full_connect()),
        Packet::Connect(Connect::default()),
        Packet::ConnAck(ConnAck {
            session_present: false,
            return_code: 4,
        }),
        Packet::Publish(Publish {
            topic: "a/b".to_string(),
            payload: vec![0, 1, 2],
            qos: QoS::AtMostOnce,
            retain: false,
            dup: false,
            packet_id: None,
        }),
        Packet::Publish(Publish {
            topic: "a/b".to_string(),
            payload: vec![9],
            qos: QoS::AtLeastOnce,
            retain: true,
            dup: true,
            packet_id: Some(7),
        }),
        Packet::PubAck { packet_id: 65_535 },
        Packet::Subscribe(Subscribe {
            packet_id: 1,
            topics: vec!["x".into(), "y".into()],
        }),
        Packet::SubAck(SubAck {
            packet_id: 1,
            return_codes: vec![0, 1, 0x80],
        }),
        Packet::PingReq,
        Packet::PingResp,
        Packet::Disconnect,
    ];
    for case in cases {
        round_trip(&case);
    }
}

#[test]
fn remaining_length_uses_minimal_bytes_at_the_boundaries() {
    let cases = [
        (0usize, vec![0x00u8]),
        (127, vec![0x7F]),
        (128, vec![0x80, 0x01]),
        (16383, vec![0xFF, 0x7F]),
        (16384, vec![0x80, 0x80, 0x01]),
        (MAX_REMAINING_LENGTH, vec![0xFF, 0xFF, 0xFF, 0x7F]),
    ];
    for (value, want) in cases {
        let mut out = Vec::new();
        put_remaining_length(&mut out, value).expect("encode varint");
        assert_eq!(out, want, "varint for {value}");
    }
    assert_eq!(
        put_remaining_length(&mut Vec::new(), MAX_REMAINING_LENGTH + 1),
        Err(EncodeError::BodyTooLarge {
            len: MAX_REMAINING_LENGTH + 1
        })
    );
}

#[derive(Debug, Clone, PartialEq)]
enum Expect {
    NeedMore,
    Err(ProtocolError),
}

fn expect_rows(cases: &[(&str, Vec<u8>, Expect)]) {
    for (name, bytes, want) in cases {
        let outcome = match decode(bytes, MAX_REMAINING_LENGTH) {
            Ok(Decoded::NeedMore) => Some(Expect::NeedMore),
            Ok(Decoded::Complete { .. }) => panic!("case {name}: accepted a bad packet"),
            Err(err) => Some(Expect::Err(err)),
        };
        assert_eq!(outcome, Some(want.clone()), "case {name}");
    }
}

#[test]
fn malformed_inputs_are_errors_not_panics() {
    let cases: Vec<(&str, Vec<u8>, Expect)> = vec![
        ("empty", vec![], Expect::NeedMore),
        ("header only", vec![0x10], Expect::NeedMore),
        (
            "five-byte varint",
            vec![0x30, 0x80, 0x80, 0x80, 0x80, 0x7F, 0x00],
            Expect::Err(ProtocolError::MalformedRemainingLength),
        ),
        (
            "non-minimal two-byte zero",
            vec![0x10, 0x80, 0x00, 0x02, 0x00, 0x04],
            Expect::Err(ProtocolError::MalformedRemainingLength),
        ),
        (
            "unknown type 0",
            vec![0x00, 0x00],
            Expect::Err(ProtocolError::UnknownPacketType(0)),
        ),
        (
            "unknown type 15",
            vec![0xF0, 0x00],
            Expect::Err(ProtocolError::UnknownPacketType(15)),
        ),
        (
            "pingreq with body",
            vec![0xE0, 0x01, 0x00],
            Expect::Err(ProtocolError::UnexpectedBody),
        ),
        (
            "puback trailing byte",
            vec![0x40, 0x03, 0x00, 0x01, 0x00],
            Expect::Err(ProtocolError::TrailingBytes),
        ),
        (
            "invalid utf-8 client id",
            vec![
                0x10, 0x12, 0x00, 0x04, b'M', b'Q', b'T', b'T', 0x04, 0x00, 0x00, 0x1E, 0x00, 0x02,
                0xFF, 0xFE, 0x00, 0x01, b'u', 0x00, 0x01, b'p',
            ],
            Expect::Err(ProtocolError::InvalidUtf8),
        ),
        (
            "wrong protocol name",
            vec![
                0x10, 0x0F, 0x00, 0x06, b'M', b'Q', b'I', b's', b'd', b'p', 0x03, 0x02, 0x00, 0x1E,
                0x00, 0x01, b'c',
            ],
            Expect::Err(ProtocolError::UnsupportedProtocol {
                name: "MQIsdp".to_string(),
                level: 3,
            }),
        ),
        (
            "connect client id with nul",
            vec![
                0x10, 0x0F, 0x00, 0x04, b'M', b'Q', b'T', b'T', 0x04, 0x00, 0x00, 0x1E, 0x00, 0x03,
                b'a', 0x00, b'b',
            ],
            Expect::Err(ProtocolError::StringHasNul),
        ),
        (
            "publish topic with nul",
            vec![0x30, 0x05, 0x00, 0x03, b'a', 0x00, b'b'],
            Expect::Err(ProtocolError::StringHasNul),
        ),
        (
            "publish wildcard topic",
            encode(&Packet::Publish(Publish {
                topic: "a/#".to_string(),
                payload: vec![],
                qos: QoS::AtMostOnce,
                retain: false,
                dup: false,
                packet_id: None,
            }))
            .expect("encode"),
            Expect::Err(ProtocolError::WildcardInPublishTopic),
        ),
    ];
    expect_rows(&cases);
}

#[test]
fn connect_flag_violations_are_errors() {
    let cases: Vec<(&str, Vec<u8>, Expect)> = vec![
        (
            "connect variable-header reserved bit 0",
            {
                let mut b = encode(&Packet::Connect(Connect {
                    keepalive_secs: 30,
                    clean_session: true,
                    ..Default::default()
                }))
                .expect("encode");
                b[9] |= 0x01;
                b
            },
            Expect::Err(ProtocolError::BadFlags {
                packet_type: 1,
                flags: 0x03,
            }),
        ),
        (
            "connect reserved flag",
            {
                let mut b = encode(&Packet::Connect(Connect {
                    keepalive_secs: 30,
                    clean_session: true,
                    ..Default::default()
                }))
                .expect("encode");
                b[0] |= 0x01;
                b
            },
            Expect::Err(ProtocolError::BadFlags {
                packet_type: 1,
                flags: 1,
            }),
        ),
        (
            "connect will qos 3",
            {
                let mut b = encode(&Packet::Connect(Connect {
                    keepalive_secs: 30,
                    clean_session: true,
                    ..Default::default()
                }))
                .expect("encode");
                b[9] |= 0x18;
                b
            },
            Expect::Err(ProtocolError::BadFlags {
                packet_type: 1,
                flags: 0x1A,
            }),
        ),
        (
            "connect will retain without will",
            {
                let mut b = encode(&Packet::Connect(Connect {
                    keepalive_secs: 30,
                    clean_session: true,
                    ..Default::default()
                }))
                .expect("encode");
                b[9] |= 0x20;
                b
            },
            Expect::Err(ProtocolError::BadFlags {
                packet_type: 1,
                flags: 0x22,
            }),
        ),
        (
            "password flag without username",
            {
                let mut b = encode(&Packet::Connect(Connect {
                    keepalive_secs: 30,
                    clean_session: true,
                    ..Default::default()
                }))
                .expect("encode");
                b[9] |= 0x40;
                b.extend(b"\x00\x01p".as_slice().to_vec());
                b[1] += 3;
                b
            },
            Expect::Err(ProtocolError::PasswordWithoutUserName),
        ),
    ];
    expect_rows(&cases);
}

#[test]
fn type_flag_violations_are_errors() {
    let cases: Vec<(&str, Vec<u8>, Expect)> = vec![
        (
            "publish dup on qos 0",
            {
                let mut b = encode(&Packet::Publish(Publish {
                    topic: "t".to_string(),
                    payload: vec![1],
                    qos: QoS::AtMostOnce,
                    retain: false,
                    dup: false,
                    packet_id: None,
                }))
                .expect("encode");
                b[0] |= 0x08;
                b
            },
            Expect::Err(ProtocolError::BadFlags {
                packet_type: 3,
                flags: 8,
            }),
        ),
        (
            "publish reserved qos 2",
            {
                let mut b = encode(&Packet::Publish(Publish {
                    topic: "t".to_string(),
                    payload: vec![1],
                    qos: QoS::AtMostOnce,
                    retain: false,
                    dup: false,
                    packet_id: None,
                }))
                .expect("encode");
                b[0] |= 0x04;
                b
            },
            Expect::Err(ProtocolError::BadQoS(2)),
        ),
        (
            "connack session present",
            vec![0x20, 0x02, 0x01, 0x00],
            Expect::Err(ProtocolError::SessionPresent),
        ),
        (
            "connack code above five",
            vec![0x20, 0x02, 0x00, 0x06],
            Expect::Err(ProtocolError::BadReturnCode {
                packet_type: 2,
                code: 6,
            }),
        ),
        (
            "suback reserved code",
            vec![0x90, 0x03, 0x00, 0x01, 0x05],
            Expect::Err(ProtocolError::BadReturnCode {
                packet_type: 9,
                code: 5,
            }),
        ),
        (
            "subscribe wrong flags",
            vec![0x80, 0x04, 0x00, 0x01, 0x00, 0x01],
            Expect::Err(ProtocolError::BadFlags {
                packet_type: 8,
                flags: 0,
            }),
        ),
    ];
    expect_rows(&cases);
}

#[test]
fn truncating_a_connect_at_every_offset_never_panics() {
    let bytes = encode(&Packet::Connect(full_connect())).expect("encode");
    for cut in 0..bytes.len() {
        let result = decode(&bytes[..cut], MAX_REMAINING_LENGTH);
        assert!(
            matches!(result, Ok(Decoded::NeedMore)),
            "offset {cut} produced {result:?}"
        );
    }
}

#[test]
fn truncating_a_qos1_publish_at_every_offset_never_panics() {
    let bytes = encode(&Packet::Publish(Publish {
        topic: "a/b".to_string(),
        payload: vec![0xAA; 40],
        qos: QoS::AtLeastOnce,
        retain: true,
        dup: false,
        packet_id: Some(31),
    }))
    .expect("encode");
    for cut in 0..bytes.len() {
        assert!(matches!(
            decode(&bytes[..cut], MAX_REMAINING_LENGTH),
            Ok(Decoded::NeedMore)
        ));
    }
}

#[test]
fn encoding_refuses_overlong_strings_and_bad_credentials() {
    let long = "x".repeat(65536);
    assert_eq!(
        encode(&Packet::Connect(Connect {
            client_id: long,
            ..Default::default()
        })),
        Err(EncodeError::LengthPrefixedTooLong {
            kind: "client id",
            len: 65536
        })
    );
    assert_eq!(
        encode(&Packet::Connect(Connect {
            client_id: "c".to_string(),
            password: Some("p".to_string()),
            ..Default::default()
        })),
        Err(EncodeError::PasswordWithoutUserName)
    );
    assert_eq!(
        encode(&Packet::Publish(Publish {
            topic: String::new(),
            payload: vec![],
            qos: QoS::AtMostOnce,
            retain: false,
            dup: false,
            packet_id: None,
        })),
        Err(EncodeError::EmptyTopic)
    );
    assert_eq!(
        encode(&Packet::Subscribe(Subscribe {
            packet_id: 1,
            topics: Vec::new(),
        })),
        Err(EncodeError::EmptySubscribeList)
    );
    assert_eq!(
        encode(&Packet::Publish(Publish {
            topic: "a\0b".to_string(),
            payload: vec![],
            qos: QoS::AtMostOnce,
            retain: false,
            dup: false,
            packet_id: None,
        })),
        Err(EncodeError::StringHasNul { kind: "topic" })
    );
}

/// Wire bytes written by hand from the MQTT 3.1.1 layout, not from the
/// encoder, so a symmetric encoder/decoder bug cannot pass both ways.
fn hand_written_vectors() -> Vec<(&'static str, Vec<u8>, Packet)> {
    vec![
        (
            "connect clean session keepalive client id will qos1 retain user password",
            vec![
                0x10, 0x3F, //
                0x00, 0x04, b'M', b'Q', b'T', b'T', 0x04, 0xEE, 0x00, 0x1E, //
                0x00, 0x08, b'c', b'o', b'r', b'v', b'e', b't', b't', b'e', //
                0x00, 0x12, b'c', b'o', b'r', b'v', b'e', b't', b't', b'e', b'/', //
                b'a', b'v', b'a', b'i', b'l', b'a', b'b', b'l', b'e', //
                0x00, 0x07, b'o', b'f', b'f', b'l', b'i', b'n', b'e', //
                0x00, 0x04, b'u', b's', b'e', b'r', //
                0x00, 0x06, b's', b'e', b'c', b'r', b'e', b't',
            ],
            Packet::Connect(full_connect()),
        ),
        (
            "publish qos 1 retained with packet id",
            vec![0x33, 0x08, 0x00, 0x03, b'a', b'/', b'b', 0x00, 0x07, 0x09],
            Packet::Publish(Publish {
                topic: "a/b".to_string(),
                payload: vec![9],
                qos: QoS::AtLeastOnce,
                retain: true,
                dup: false,
                packet_id: Some(7),
            }),
        ),
        (
            "subscribe one topic qos 1",
            vec![0x82, 0x06, 0x00, 0x01, 0x00, 0x01, b'x', 0x01],
            Packet::Subscribe(Subscribe {
                packet_id: 1,
                topics: vec![Subscription {
                    topic: "x".to_string(),
                    qos: QoS::AtLeastOnce,
                }],
            }),
        ),
        (
            "suback granted 1",
            vec![0x90, 0x03, 0x00, 0x01, 0x01],
            Packet::SubAck(SubAck {
                packet_id: 1,
                return_codes: vec![1],
            }),
        ),
        (
            "suback failure 0x80",
            vec![0x90, 0x03, 0x00, 0x01, 0x80],
            Packet::SubAck(SubAck {
                packet_id: 1,
                return_codes: vec![0x80],
            }),
        ),
        (
            "puback",
            vec![0x40, 0x02, 0x01, 0x02],
            Packet::PubAck { packet_id: 258 },
        ),
    ]
}

#[test]
fn hand_written_wire_bytes_decode_to_the_expected_packets() {
    for (name, bytes, want) in hand_written_vectors() {
        match decode(&bytes, MAX_REMAINING_LENGTH).expect(name) {
            Decoded::Complete { packet, used } => {
                assert_eq!(packet, want, "case {name}");
                assert_eq!(used, bytes.len(), "case {name} under-consumed");
            }
            Decoded::NeedMore => panic!("case {name}: whole packet reported as partial"),
        }
    }
}

#[test]
fn the_encoder_reproduces_the_hand_written_wire_bytes() {
    for (name, want, packet) in hand_written_vectors() {
        assert_eq!(encode(&packet).expect(name), want, "case {name}");
    }
}

#[test]
fn a_decode_max_below_the_body_reports_too_large() {
    let bytes = encode(&Packet::Publish(Publish {
        topic: "t".to_string(),
        payload: vec![0u8; 64],
        qos: QoS::AtMostOnce,
        retain: false,
        dup: false,
        packet_id: None,
    }))
    .expect("encode");
    assert!(matches!(
        decode(&bytes, 8),
        Err(ProtocolError::PacketTooLarge {
            remaining: 67,
            max: 8
        })
    ));
}

#[test]
fn a_lying_four_byte_remaining_length_refuses_before_the_body_arrives() {
    let bytes = [0x30u8, 0xFF, 0xFF, 0xFF, 0x7F];
    assert!(matches!(
        decode(&bytes, 64),
        Err(ProtocolError::PacketTooLarge {
            remaining: 268_435_455,
            max: 64
        })
    ));
}

#[test]
fn a_topic_length_past_the_declared_body_is_refused() {
    let bytes = [0x10u8, 0x05, 0x00, 0x10, b'a', b'b', b'c'];
    assert!(matches!(
        decode(&bytes, MAX_REMAINING_LENGTH),
        Err(ProtocolError::TruncatedBody)
    ));
}

#[test]
fn a_publish_topic_length_past_the_declared_body_is_refused() {
    let bytes = [0x30u8, 0x05, 0x00, 0x10, b'a', b'b', b'c'];
    assert!(matches!(
        decode(&bytes, MAX_REMAINING_LENGTH),
        Err(ProtocolError::TruncatedBody)
    ));
}
