use corvette_api::scrub::{self, Error, Picture};

const HEADER: usize = 12;
const ENTRY: usize = 16;

fn jpegs() -> Vec<Vec<u8>> {
    vec![
        vec![0xFF, 0xD8, 0x11, 0x00, 0xFF, 0xD9],
        vec![0xFF, 0xD8, 0x22, 0x33, 0x00, 0x44, 0xFF, 0xD9],
        vec![0xFF, 0xD8, 0xFF, 0xD9],
    ]
}

fn pictures(owned: &[Vec<u8>]) -> Vec<Picture<'_>> {
    owned
        .iter()
        .enumerate()
        .map(|(i, jpeg)| Picture {
            offset_ms: u64::try_from(i).unwrap() * 1000,
            jpeg,
        })
        .collect()
}

fn encoded() -> Vec<u8> {
    scrub::encode(&pictures(&jpegs())).unwrap()
}

#[test]
fn round_trip_preserves_pictures() {
    let owned = jpegs();
    let wanted = pictures(&owned);
    let file = encoded();
    let parsed = scrub::parse(&file).unwrap();
    assert_eq!(parsed.pictures(), wanted.as_slice());
}

#[test]
fn empty_picture_list_round_trips() {
    let file = scrub::encode(&[]).unwrap();
    assert_eq!(file.len(), HEADER);
    let parsed = scrub::parse(&file).unwrap();
    assert!(parsed.pictures().is_empty());
    assert!(parsed.span(0, u64::MAX).is_empty());
}

#[test]
fn truncation_at_every_length_refused() {
    let file = encoded();
    for cut in 0..file.len() {
        assert_eq!(
            scrub::parse(&file[..cut]),
            Err(Error::Truncated),
            "cut at {cut} must be refused as truncated"
        );
    }
}

#[test]
fn trailing_bytes_refused() {
    let mut file = encoded();
    file.push(0);
    assert_eq!(scrub::parse(&file), Err(Error::Inconsistent));
}

#[test]
fn split_recovers_each_picture() {
    let owned = jpegs();
    let mut stream = Vec::new();
    for jpeg in &owned {
        stream.extend_from_slice(jpeg);
    }
    let ranges = scrub::split(&stream);
    assert_eq!(ranges.len(), owned.len());
    let mut at = 0usize;
    for (range, jpeg) in ranges.iter().zip(&owned) {
        assert_eq!(range.0, at);
        assert_eq!(&stream[range.0..range.1], jpeg.as_slice());
        at = range.1;
    }
    assert!(scrub::split(&[]).is_empty());
}

#[test]
fn split_drops_partial_last_picture() {
    let mut stream = Vec::new();
    for jpeg in jpegs() {
        stream.extend_from_slice(&jpeg);
    }
    let expected = scrub::split(&stream);
    stream.extend_from_slice(&[0xFF, 0xD8, 0x99, 0x00]);
    assert_eq!(scrub::split(&stream), expected);
}

#[test]
fn split_skips_bytes_before_first_picture() {
    let mut stream = vec![0x00, 0x41, 0x42];
    stream.extend_from_slice(&[0xFF, 0xD8, 0x01, 0xFF, 0xD9]);
    assert_eq!(scrub::split(&stream), vec![(3, 8)]);
    assert!(scrub::split(&[0x00, 0x41, 0x42]).is_empty());
}

#[test]
fn offsets_must_increase() {
    let mut file = encoded();
    file.copy_within(HEADER..HEADER + 8, HEADER + ENTRY);
    assert_eq!(scrub::parse(&file), Err(Error::Inconsistent));
    let owned = jpegs();
    let mut same_time = pictures(&owned);
    same_time[1].offset_ms = same_time[0].offset_ms;
    assert_eq!(scrub::encode(&same_time), Err(Error::Inconsistent));
}

#[test]
fn span_bounds_are_inclusive() {
    let file = encoded();
    let parsed = scrub::parse(&file).unwrap();
    assert_eq!(parsed.span(0, 2000).len(), 3);
    assert_eq!(parsed.span(1000, 1000).len(), 1);
    assert_eq!(parsed.span(0, 0).len(), 1);
    assert_eq!(parsed.span(2000, u64::MAX).len(), 1);
    assert_eq!(parsed.span(500, 1500).len(), 1);
    assert!(parsed.span(3000, 4000).is_empty());
}

#[test]
fn wrong_magic_refused() {
    let mut file = encoded();
    file[0] = b'X';
    assert_eq!(scrub::parse(&file), Err(Error::BadMagic));
}

#[test]
fn wrong_version_refused() {
    let mut file = encoded();
    file.splice(4..8, (scrub::VERSION + 1).to_be_bytes());
    assert_eq!(scrub::parse(&file), Err(Error::BadVersion));
}
