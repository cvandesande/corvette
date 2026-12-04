pub const MAGIC: [u8; 4] = *b"SCRB";
pub const VERSION: u32 = 1;

const HEADER_LEN: usize = 12;
const ENTRY_LEN: usize = 16;
const SOI: [u8; 2] = [0xFF, 0xD8];
const EOI: [u8; 2] = [0xFF, 0xD9];

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Error {
    Truncated,
    BadMagic,
    BadVersion,
    Inconsistent,
}

impl std::fmt::Display for Error {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let reason = match self {
            Self::Truncated => "input ends inside the header or a picture",
            Self::BadMagic => "wrong magic word",
            Self::BadVersion => "unknown scrub format version",
            Self::Inconsistent => "header disagrees with the picture bytes",
        };
        f.write_str(reason)
    }
}

impl std::error::Error for Error {}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct Picture<'a> {
    pub offset_ms: u64,
    pub jpeg: &'a [u8],
}

/// Encodes a picture file: header table first, then the concatenated JPEGs.
///
/// # Errors
pub fn encode(pictures: &[Picture<'_>]) -> Result<Vec<u8>, Error> {
    let count = u32::try_from(pictures.len()).map_err(|_| Error::Inconsistent)?;
    let mut table = Vec::new();
    let mut body = Vec::new();
    let mut data_off: u32 = 0;
    let mut prev_ms: Option<u64> = None;
    for picture in pictures {
        if prev_ms.is_some_and(|last| picture.offset_ms <= last) {
            return Err(Error::Inconsistent);
        }
        prev_ms = Some(picture.offset_ms);
        let len = u32::try_from(picture.jpeg.len()).map_err(|_| Error::Inconsistent)?;
        let off = data_off;
        data_off = data_off.checked_add(len).ok_or(Error::Inconsistent)?;
        table.extend_from_slice(&picture.offset_ms.to_be_bytes());
        table.extend_from_slice(&len.to_be_bytes());
        table.extend_from_slice(&off.to_be_bytes());
        body.extend_from_slice(picture.jpeg);
    }
    let mut file = Vec::new();
    file.extend_from_slice(&MAGIC);
    file.extend_from_slice(&VERSION.to_be_bytes());
    file.extend_from_slice(&count.to_be_bytes());
    file.extend_from_slice(&table);
    file.extend_from_slice(&body);
    Ok(file)
}

/// Parses a picture file, refusing truncated or inconsistent input.
///
/// # Errors
pub fn parse(bytes: &[u8]) -> Result<PictureFile<'_>, Error> {
    let header = bytes.get(..HEADER_LEN).ok_or(Error::Truncated)?;
    if header.get(..4) != Some(&MAGIC) {
        return Err(Error::BadMagic);
    }
    if be32(bytes, 4) != Some(VERSION) {
        return Err(Error::BadVersion);
    }
    let count_raw = be32(bytes, 8).ok_or(Error::Truncated)?;
    let count = usize::try_from(count_raw).map_err(|_| Error::Truncated)?;
    let entries_len = ENTRY_LEN.checked_mul(count).ok_or(Error::Truncated)?;
    let data_start = HEADER_LEN
        .checked_add(entries_len)
        .ok_or(Error::Truncated)?;
    let entries = bytes.get(HEADER_LEN..data_start).ok_or(Error::Truncated)?;
    let mut table = Vec::with_capacity(count);
    let mut running = 0usize;
    let mut prev_ms: Option<u64> = None;
    for entry in entries.chunks_exact(ENTRY_LEN) {
        let offset_ms = be64(entry, 0).ok_or(Error::Truncated)?;
        if prev_ms.is_some_and(|last| offset_ms <= last) {
            return Err(Error::Inconsistent);
        }
        prev_ms = Some(offset_ms);
        let len = usize::try_from(be32(entry, 8).ok_or(Error::Truncated)?)
            .map_err(|_| Error::Inconsistent)?;
        let off = usize::try_from(be32(entry, 12).ok_or(Error::Truncated)?)
            .map_err(|_| Error::Inconsistent)?;
        if off != running {
            return Err(Error::Inconsistent);
        }
        let end = running.checked_add(len).ok_or(Error::Inconsistent)?;
        table.push((offset_ms, running, end));
        running = end;
    }
    let needed = data_start.checked_add(running).ok_or(Error::Inconsistent)?;
    if bytes.len() != needed {
        return Err(if bytes.len() < needed {
            Error::Truncated
        } else {
            Error::Inconsistent
        });
    }
    let data = bytes.get(data_start..needed).ok_or(Error::Inconsistent)?;
    let pictures = table
        .iter()
        .map(|(offset_ms, off, end)| {
            let jpeg = data.get(*off..*end).ok_or(Error::Inconsistent)?;
            Ok(Picture {
                offset_ms: *offset_ms,
                jpeg,
            })
        })
        .collect::<Result<Vec<Picture<'_>>, Error>>()?;
    Ok(PictureFile { pictures })
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct PictureFile<'a> {
    pictures: Vec<Picture<'a>>,
}

impl<'a> PictureFile<'a> {
    #[must_use]
    pub fn pictures(&self) -> &[Picture<'_>] {
        &self.pictures
    }

    #[must_use]
    pub fn span(&self, start_ms: u64, end_ms: u64) -> Vec<Picture<'a>> {
        self.pictures
            .iter()
            .copied()
            .filter(|picture| picture.offset_ms >= start_ms && picture.offset_ms <= end_ms)
            .collect()
    }
}

/// Byte ranges of the whole pictures in a concatenated JPEG stream.
#[must_use]
pub fn split(stream: &[u8]) -> Vec<(usize, usize)> {
    let mut ranges = Vec::new();
    let mut start: Option<usize> = None;
    for (at, window) in stream.windows(2).enumerate() {
        match start {
            None => {
                if window == SOI {
                    start = Some(at);
                }
            }
            Some(soi) => {
                if window == EOI {
                    ranges.push((soi, at + 2));
                    start = None;
                }
            }
        }
    }
    ranges
}

fn be32(bytes: &[u8], at: usize) -> Option<u32> {
    let window = bytes.get(at..at.checked_add(4)?)?;
    let array: [u8; 4] = window.try_into().ok()?;
    Some(u32::from_be_bytes(array))
}

fn be64(bytes: &[u8], at: usize) -> Option<u64> {
    let window = bytes.get(at..at.checked_add(8)?)?;
    let array: [u8; 8] = window.try_into().ok()?;
    Some(u64::from_be_bytes(array))
}
