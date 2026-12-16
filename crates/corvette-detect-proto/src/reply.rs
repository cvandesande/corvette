use std::fmt;

use crate::header::{DecodeError, Header, Kind};
use crate::{HEADER_LEN, ID_LEN, MAX_ROWS, RAW_VALUES, ROW_LEN};

#[derive(Clone, Debug, PartialEq)]
pub struct Row {
    pub class_id: u32,
    pub score: f32,
    pub y_min: f32,
    pub x_min: f32,
    pub y_max: f32,
    pub x_max: f32,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum ErrorCode {
    DeviceLost,
    DeadlineOverrun,
    BadRequest,
}

impl ErrorCode {
    #[must_use]
    pub const fn byte(self) -> u8 {
        match self {
            Self::DeviceLost => 1,
            Self::DeadlineOverrun => 2,
            Self::BadRequest => 3,
        }
    }

    #[must_use]
    pub const fn from_byte(byte: u8) -> Option<Self> {
        match byte {
            1 => Some(Self::DeviceLost),
            2 => Some(Self::DeadlineOverrun),
            3 => Some(Self::BadRequest),
            _ => None,
        }
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum EncodeError {
    RowCount(usize),
    RawLength(usize),
}

impl fmt::Display for EncodeError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::RowCount(count) => write!(f, "row count {count} exceeds {MAX_ROWS}"),
            Self::RawLength(len) => write!(f, "raw value count {len} differs from {RAW_VALUES}"),
        }
    }
}

impl std::error::Error for EncodeError {}

const WORKER_US_LEN: usize = 4;
const NAME_LEN: usize = 4;
const HEALTH_HEAD_LEN: usize = ID_LEN + 3 * 8;
const ROWS_HEAD_LEN: usize = ID_LEN + 1 + WORKER_US_LEN;

#[derive(Clone, Debug, PartialEq)]
pub enum Reply {
    Rows {
        id: u64,
        worker_us: u32,
        rows: Vec<Row>,
    },
    Raw {
        id: u64,
        values: Vec<f32>,
    },
    /// The worker's own figures; `u64::MAX` marks a figure the machine does not provide.
    Health {
        id: u64,
        cpu_usec: u64,
        mem_current: u64,
        mem_max: u64,
        model: String,
        device: String,
    },
    Error {
        id: u64,
        code: ErrorCode,
    },
}

impl Reply {
    /// # Errors
    /// Returns an `EncodeError` when the payload cannot be described within the wire limits.
    pub fn encode(&self) -> Result<Vec<u8>, EncodeError> {
        match self {
            Self::Rows {
                id,
                worker_us,
                rows,
            } => {
                if rows.len() > MAX_ROWS {
                    return Err(EncodeError::RowCount(rows.len()));
                }
                let count = u8::try_from(rows.len()).unwrap_or(0);
                let body_len =
                    ROWS_HEAD_LEN.saturating_add(usize::from(count).saturating_mul(ROW_LEN));
                let mut out = Vec::with_capacity(HEADER_LEN.saturating_add(body_len));
                Kind::RowsReply.push_header(body_len, &mut out);
                out.extend_from_slice(&id.to_le_bytes());
                out.push(count);
                out.extend_from_slice(&worker_us.to_le_bytes());
                for row in rows {
                    out.extend_from_slice(&row.class_id.to_le_bytes());
                    for value in [row.score, row.y_min, row.x_min, row.y_max, row.x_max] {
                        out.extend_from_slice(&value.to_le_bytes());
                    }
                }
                Ok(out)
            }
            Self::Raw { id, values } => {
                if values.len() != RAW_VALUES {
                    return Err(EncodeError::RawLength(values.len()));
                }
                let body_len = ID_LEN + RAW_VALUES * 4;
                let mut out = Vec::with_capacity(HEADER_LEN + body_len);
                Kind::RawReply.push_header(body_len, &mut out);
                out.extend_from_slice(&id.to_le_bytes());
                for value in values {
                    out.extend_from_slice(&value.to_le_bytes());
                }
                Ok(out)
            }
            Self::Health {
                id,
                cpu_usec,
                mem_current,
                mem_max,
                model,
                device,
            } => {
                let name = model.as_bytes();
                let device_name = device.as_bytes();
                let body_len = (HEALTH_HEAD_LEN + 2 * NAME_LEN)
                    .saturating_add(name.len())
                    .saturating_add(device_name.len());
                let mut out = Vec::with_capacity(HEADER_LEN.saturating_add(body_len));
                Kind::HealthReply.push_header(body_len, &mut out);
                out.extend_from_slice(&id.to_le_bytes());
                out.extend_from_slice(&cpu_usec.to_le_bytes());
                out.extend_from_slice(&mem_current.to_le_bytes());
                out.extend_from_slice(&mem_max.to_le_bytes());
                let name_len = u32::try_from(name.len()).unwrap_or(u32::MAX);
                out.extend_from_slice(&name_len.to_le_bytes());
                out.extend_from_slice(name);
                let device_len = u32::try_from(device_name.len()).unwrap_or(u32::MAX);
                out.extend_from_slice(&device_len.to_le_bytes());
                out.extend_from_slice(device_name);
                Ok(out)
            }
            Self::Error { id, code } => {
                let body_len = ID_LEN + 1;
                let mut out = Vec::with_capacity(HEADER_LEN + body_len);
                Kind::ErrorReply.push_header(body_len, &mut out);
                out.extend_from_slice(&id.to_le_bytes());
                out.push(code.byte());
                Ok(out)
            }
        }
    }

    /// # Errors
    /// Returns a `DecodeError` when the frame is not a well-formed reply frame.
    pub fn decode(frame: &[u8]) -> Result<Self, DecodeError> {
        let (header, body) = Header::from_frame(frame)?;
        if matches!(
            header.kind,
            Kind::InferRequest | Kind::InferRawRequest | Kind::HealthRequest
        ) {
            return Err(DecodeError::UnexpectedKind(header.kind));
        }
        header.check_body(body)?;
        match header.kind {
            Kind::RowsReply => decode_rows(body),
            Kind::RawReply => decode_raw(body),
            Kind::HealthReply => decode_health(body),
            Kind::ErrorReply => {
                let required = ID_LEN + 1;
                if body.len() != required {
                    return Err(DecodeError::BodyLength {
                        expected: required,
                        found: body.len(),
                    });
                }
                let code_byte = body.get(ID_LEN).copied().ok_or(DecodeError::Truncated)?;
                Ok(Self::Error {
                    id: Header::read_id(body).ok_or(DecodeError::Truncated)?,
                    code: ErrorCode::from_byte(code_byte)
                        .ok_or(DecodeError::ErrorCode(code_byte))?,
                })
            }
            Kind::InferRequest | Kind::InferRawRequest | Kind::HealthRequest => {
                Err(DecodeError::UnexpectedKind(header.kind))
            }
        }
    }
}

fn decode_rows(body: &[u8]) -> Result<Reply, DecodeError> {
    if body.len() < ID_LEN + 1 {
        return Err(DecodeError::BodyLength {
            expected: ID_LEN + 1,
            found: body.len(),
        });
    }
    let count = usize::from(body.get(ID_LEN).copied().ok_or(DecodeError::Truncated)?);
    if count > MAX_ROWS {
        return Err(DecodeError::RowCount(count));
    }
    let required = ROWS_HEAD_LEN.saturating_add(count.saturating_mul(ROW_LEN));
    if body.len() != required {
        return Err(DecodeError::BodyLength {
            expected: required,
            found: body.len(),
        });
    }
    let elapsed_bytes = body
        .get(ID_LEN + 1..ROWS_HEAD_LEN)
        .ok_or(DecodeError::Truncated)?;
    let worker_us = u32::from_le_bytes(
        *elapsed_bytes
            .first_chunk::<4>()
            .ok_or(DecodeError::Truncated)?,
    );
    let row_bytes = body
        .split_at_checked(ROWS_HEAD_LEN)
        .ok_or(DecodeError::Truncated)?
        .1;
    let mut rows = Vec::with_capacity(count);
    for chunk in row_bytes.chunks_exact(ROW_LEN) {
        rows.push(row_from_bytes(chunk).ok_or(DecodeError::Truncated)?);
    }
    Ok(Reply::Rows {
        id: Header::read_id(body).ok_or(DecodeError::Truncated)?,
        worker_us,
        rows,
    })
}

fn row_from_bytes(chunk: &[u8]) -> Option<Row> {
    let (class_bytes, rest) = chunk.split_at_checked(4)?;
    let class_id = u32::from_le_bytes(*class_bytes.first_chunk::<4>()?);
    let (score_bytes, rest) = rest.split_at_checked(4)?;
    let (y_min_bytes, rest) = rest.split_at_checked(4)?;
    let (x_min_bytes, rest) = rest.split_at_checked(4)?;
    let (y_max_bytes, x_max_bytes) = rest.split_at_checked(4)?;
    let [score, y_min, x_min, y_max, x_max] = [
        f32::from_le_bytes(*score_bytes.first_chunk::<4>()?),
        f32::from_le_bytes(*y_min_bytes.first_chunk::<4>()?),
        f32::from_le_bytes(*x_min_bytes.first_chunk::<4>()?),
        f32::from_le_bytes(*y_max_bytes.first_chunk::<4>()?),
        f32::from_le_bytes(*x_max_bytes.first_chunk::<4>()?),
    ];
    Some(Row {
        class_id,
        score,
        y_min,
        x_min,
        y_max,
        x_max,
    })
}

fn decode_health(body: &[u8]) -> Result<Reply, DecodeError> {
    if body.len() < HEALTH_HEAD_LEN {
        return Err(DecodeError::BodyLength {
            expected: HEALTH_HEAD_LEN,
            found: body.len(),
        });
    }
    let (head, tail) = body
        .split_at_checked(HEALTH_HEAD_LEN)
        .ok_or(DecodeError::Truncated)?;
    let mut figures = head
        .get(ID_LEN..)
        .ok_or(DecodeError::Truncated)?
        .chunks_exact(8);
    let take_figure = |figures: &mut std::slice::ChunksExact<'_, u8>| {
        let bytes: [u8; 8] = figures
            .next()
            .and_then(|figure| figure.try_into().ok())
            .ok_or(DecodeError::Truncated)?;
        Ok(u64::from_le_bytes(bytes))
    };
    let cpu_usec = take_figure(&mut figures)?;
    let mem_current = take_figure(&mut figures)?;
    let mem_max = take_figure(&mut figures)?;
    let (model_bytes, rest) = decode_sized_name(tail)?;
    let model = std::str::from_utf8(model_bytes).map_err(|_| DecodeError::ModelUtf8)?;
    let (device_bytes, _) = decode_sized_name(rest)?;
    let device = std::str::from_utf8(device_bytes).map_err(|_| DecodeError::DeviceUtf8)?;
    Ok(Reply::Health {
        id: Header::read_id(body).ok_or(DecodeError::Truncated)?,
        cpu_usec,
        mem_current,
        mem_max,
        model: model.to_string(),
        device: device.to_string(),
    })
}

fn decode_sized_name(rest: &[u8]) -> Result<(&[u8], &[u8]), DecodeError> {
    let (length_bytes, names) = rest
        .split_at_checked(NAME_LEN)
        .ok_or(DecodeError::Truncated)?;
    let declared = u32::from_le_bytes(
        *length_bytes
            .first_chunk::<NAME_LEN>()
            .ok_or(DecodeError::Truncated)?,
    );
    let name_len = usize::try_from(declared).unwrap_or(usize::MAX);
    names
        .split_at_checked(name_len)
        .ok_or(DecodeError::Truncated)
}

fn decode_raw(body: &[u8]) -> Result<Reply, DecodeError> {
    let required = ID_LEN + RAW_VALUES * 4;
    if body.len() != required {
        return Err(DecodeError::BodyLength {
            expected: required,
            found: body.len(),
        });
    }
    let value_bytes = body
        .split_at_checked(ID_LEN)
        .ok_or(DecodeError::Truncated)?
        .1;
    let (words, leftover) = value_bytes.as_chunks::<4>();
    if !leftover.is_empty() {
        return Err(DecodeError::BodyLength {
            expected: required,
            found: body.len(),
        });
    }
    let values: Vec<f32> = words
        .iter()
        .copied()
        .map(u32::from_le_bytes)
        .map(f32::from_bits)
        .collect();
    Ok(Reply::Raw {
        id: Header::read_id(body).ok_or(DecodeError::Truncated)?,
        values,
    })
}
