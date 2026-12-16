//! Wire codec for the `MQTT` 3.1.1 subset this crate speaks: `CONNECT`,
//! `CONNACK`, `PUBLISH` (`QoS` 0 and 1), `PUBACK`, `SUBSCRIBE`, `SUBACK`,
//! `PINGREQ`, `PINGRESP`, `DISCONNECT`.

use std::fmt;

/// Protocol ceiling: `Remaining Length` is a four-byte varint, so a body can
/// never exceed this.
pub const MAX_REMAINING_LENGTH: usize = 268_435_455;

const TYPE_CONNECT: u8 = 1;
const TYPE_CONNACK: u8 = 2;
const TYPE_PUBLISH: u8 = 3;
const TYPE_PUBACK: u8 = 4;
const TYPE_SUBSCRIBE: u8 = 8;
const TYPE_SUBACK: u8 = 9;
const TYPE_PINGREQ: u8 = 12;
const TYPE_PINGRESP: u8 = 13;
const TYPE_DISCONNECT: u8 = 14;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum QoS {
    AtMostOnce,
    AtLeastOnce,
}

impl QoS {
    pub(crate) const fn bits(self) -> u8 {
        match self {
            Self::AtMostOnce => 0,
            Self::AtLeastOnce => 1,
        }
    }

    const fn from_bits(bits: u8) -> Option<Self> {
        match bits {
            0 => Some(Self::AtMostOnce),
            1 => Some(Self::AtLeastOnce),
            _ => None,
        }
    }
}

/// The last message a broker publishes on an unclean disconnect.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LastWill {
    pub topic: String,
    pub payload: Vec<u8>,
    pub qos: QoS,
    pub retain: bool,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Subscription {
    pub topic: String,
    pub qos: QoS,
}

impl From<&str> for Subscription {
    fn from(topic: &str) -> Self {
        Self {
            topic: topic.to_string(),
            qos: QoS::AtLeastOnce,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct Connect {
    pub client_id: String,
    pub keepalive_secs: u16,
    pub clean_session: bool,
    pub last_will: Option<LastWill>,
    pub username: Option<String>,
    pub password: Option<String>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ConnAck {
    pub session_present: bool,
    pub return_code: u8,
}

/// A `PUBLISH` body; `packet_id` is `Some` exactly for [`QoS::AtLeastOnce`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Publish {
    pub topic: String,
    pub payload: Vec<u8>,
    pub qos: QoS,
    pub retain: bool,
    pub dup: bool,
    pub packet_id: Option<u16>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Subscribe {
    pub packet_id: u16,
    pub topics: Vec<Subscription>,
}

/// A `SUBACK` body: one return code per filter, in order; `0x80` refused.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SubAck {
    pub packet_id: u16,
    pub return_codes: Vec<u8>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Packet {
    Connect(Connect),
    ConnAck(ConnAck),
    Publish(Publish),
    PubAck { packet_id: u16 },
    Subscribe(Subscribe),
    SubAck(SubAck),
    PingReq,
    PingResp,
    Disconnect,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum EncodeError {
    LengthPrefixedTooLong { kind: &'static str, len: usize },
    BodyTooLarge { len: usize },
    PasswordWithoutUserName,
    MissingPacketId,
    DupWithoutQos1,
    EmptyTopic,
    EmptySubscribeList,
    StringHasNul { kind: &'static str },
}

impl fmt::Display for EncodeError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::LengthPrefixedTooLong { kind, len } => {
                write!(f, "{kind} is {len} bytes, over the 65535-byte string limit")
            }
            Self::BodyTooLarge { len } => {
                write!(f, "packet body is {len} bytes, over {MAX_REMAINING_LENGTH}")
            }
            Self::PasswordWithoutUserName => write!(f, "password set without username"),
            Self::MissingPacketId => write!(f, "qos 1 publish has no packet id"),
            Self::DupWithoutQos1 => write!(f, "dup flag set on a qos 0 publish"),
            Self::EmptyTopic => write!(f, "publish topic name is empty"),
            Self::EmptySubscribeList => write!(f, "subscribe list is empty"),
            Self::StringHasNul { kind } => {
                write!(f, "{kind} contains a U+0000, which MQTT strings exclude")
            }
        }
    }
}

impl std::error::Error for EncodeError {}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ProtocolError {
    /// The `Remaining Length` varint uses five bytes, or ends in a byte that
    /// makes the encoding non-minimal.
    MalformedRemainingLength,
    /// `Remaining Length` exceeds the configured packet maximum.
    PacketTooLarge {
        remaining: usize,
        max: usize,
    },
    TruncatedBody,
    TrailingBytes,
    UnknownPacketType(u8),
    BadFlags {
        packet_type: u8,
        flags: u8,
    },
    BadQoS(u8),
    InvalidUtf8,
    UnsupportedProtocol {
        name: String,
        level: u8,
    },
    BadReturnCode {
        packet_type: u8,
        code: u8,
    },
    SessionPresent,
    WildcardInPublishTopic,
    PasswordWithoutUserName,
    EmptySubscribeList,
    EmptyTopic,
    UnexpectedBody,
    StringHasNul,
}

impl fmt::Display for ProtocolError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::MalformedRemainingLength => {
                write!(
                    f,
                    "remaining length uses five bytes or a non-minimal encoding"
                )
            }
            Self::PacketTooLarge { remaining, max } => {
                write!(
                    f,
                    "packet declares {remaining} bytes, over the {max}-byte maximum"
                )
            }
            Self::TruncatedBody => write!(f, "packet body ends in the middle of a field"),
            Self::TrailingBytes => write!(f, "packet body has unread bytes after its fields"),
            Self::UnknownPacketType(t) => write!(f, "packet type {t} is not defined"),
            Self::BadFlags { packet_type, flags } => {
                write!(
                    f,
                    "packet type {packet_type} arrived with reserved flags {flags:#06b}"
                )
            }
            Self::BadQoS(q) => write!(f, "qos value {q} is outside the 0/1 subset"),
            Self::InvalidUtf8 => write!(f, "string field is not valid UTF-8"),
            Self::UnsupportedProtocol { name, level } => {
                write!(f, "protocol {name:?} level {level} is not MQTT level 4")
            }
            Self::BadReturnCode { packet_type, code } => {
                write!(
                    f,
                    "packet type {packet_type} carried return code {code:#04x}"
                )
            }
            Self::SessionPresent => write!(f, "connack set session_present for a clean session"),
            Self::WildcardInPublishTopic => write!(f, "publish topic contains a wildcard"),
            Self::PasswordWithoutUserName => write!(f, "password field set without username flag"),
            Self::EmptySubscribeList => write!(f, "subscribe carried no topic filters"),
            Self::EmptyTopic => write!(f, "topic name is empty"),
            Self::UnexpectedBody => write!(f, "keepalive or disconnect packet carried a body"),
            Self::StringHasNul => write!(f, "string field contains a U+0000"),
        }
    }
}

impl std::error::Error for ProtocolError {}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Decoded {
    /// A valid prefix of a packet that is not yet a whole packet.
    NeedMore,
    Complete {
        packet: Packet,
        used: usize,
    },
}

/// Encodes one packet to wire bytes.
/// # Errors
/// [`EncodeError`] for an over-long field or illegal flags.
pub fn encode(packet: &Packet) -> Result<Vec<u8>, EncodeError> {
    let mut body = Vec::new();
    let header: u8 = match packet {
        Packet::Connect(connect) => {
            encode_connect(connect, &mut body)?;
            TYPE_CONNECT << 4
        }
        Packet::ConnAck(ack) => {
            body.push(u8::from(ack.session_present));
            body.push(ack.return_code);
            TYPE_CONNACK << 4
        }
        Packet::Publish(publish) => TYPE_PUBLISH << 4 | encode_publish(publish, &mut body)?,
        Packet::PubAck { packet_id } => {
            body.extend(packet_id.to_be_bytes());
            TYPE_PUBACK << 4
        }
        Packet::Subscribe(sub) => {
            encode_subscribe(sub, &mut body)?;
            // SUBSCRIBE is the one type whose fixed-header flags are non-zero.
            TYPE_SUBSCRIBE << 4 | 0x02
        }
        Packet::SubAck(ack) => {
            body.extend(ack.packet_id.to_be_bytes());
            body.extend(&ack.return_codes);
            TYPE_SUBACK << 4
        }
        Packet::PingReq => TYPE_PINGREQ << 4,
        Packet::PingResp => TYPE_PINGRESP << 4,
        Packet::Disconnect => TYPE_DISCONNECT << 4,
    };
    let mut out = Vec::with_capacity(body.len().saturating_add(5));
    out.push(header);
    put_remaining_length(&mut out, body.len())?;
    out.extend(body);
    Ok(out)
}

/// Decodes the first packet in `buf`; a longer body refuses.
/// # Errors
/// [`ProtocolError`] on malformed or unsupported input.
pub fn decode(buf: &[u8], max_packet_len: usize) -> Result<Decoded, ProtocolError> {
    let Some((&first, rest)) = buf.split_first() else {
        return Ok(Decoded::NeedMore);
    };
    let mut remaining: usize = 0;
    let mut multiplier: usize = 1;
    let mut idx = 0usize;
    loop {
        let Some(&byte) = rest.get(idx) else {
            return Ok(Decoded::NeedMore);
        };
        remaining = remaining.saturating_add(usize::from(byte & 0x7f).saturating_mul(multiplier));
        if byte & 0x80 == 0 {
            if idx > 0 && byte == 0 {
                return Err(ProtocolError::MalformedRemainingLength);
            }
            break;
        }
        idx = idx.saturating_add(1);
        if idx == 4 {
            return Err(ProtocolError::MalformedRemainingLength);
        }
        multiplier = multiplier.saturating_mul(128);
    }
    let header_len = idx.saturating_add(2);
    if remaining > max_packet_len {
        return Err(ProtocolError::PacketTooLarge {
            remaining,
            max: max_packet_len,
        });
    }
    let total = header_len.saturating_add(remaining);
    if buf.len() < total {
        return Ok(Decoded::NeedMore);
    }
    let body = buf
        .get(header_len..total)
        .ok_or(ProtocolError::TruncatedBody)?;
    let packet = parse_body(first >> 4, first & 0x0f, body)?;
    Ok(Decoded::Complete {
        packet,
        used: total,
    })
}

fn put_remaining_length(out: &mut Vec<u8>, mut len: usize) -> Result<(), EncodeError> {
    if len > MAX_REMAINING_LENGTH {
        return Err(EncodeError::BodyTooLarge { len });
    }
    loop {
        let mut byte = (len % 128).to_le_bytes()[0];
        len /= 128;
        if len > 0 {
            byte |= 0x80;
        }
        out.push(byte);
        if len == 0 {
            return Ok(());
        }
    }
}

fn put_str(body: &mut Vec<u8>, kind: &'static str, value: &str) -> Result<(), EncodeError> {
    if value.contains('\0') {
        return Err(EncodeError::StringHasNul { kind });
    }
    put_bytes(body, kind, value.as_bytes())
}

fn put_bytes(body: &mut Vec<u8>, kind: &'static str, value: &[u8]) -> Result<(), EncodeError> {
    let Ok(len) = u16::try_from(value.len()) else {
        return Err(EncodeError::LengthPrefixedTooLong {
            kind,
            len: value.len(),
        });
    };
    body.extend(len.to_be_bytes());
    body.extend(value);
    Ok(())
}

fn encode_connect(connect: &Connect, body: &mut Vec<u8>) -> Result<(), EncodeError> {
    put_str(body, "protocol name", "MQTT")?;
    body.push(4);
    let mut flags: u8 = u8::from(connect.clean_session) << 1;
    if let Some(will) = &connect.last_will {
        flags |= 0b0000_0100 | will.qos.bits() << 3 | u8::from(will.retain) << 5;
    }
    if connect.username.is_some() {
        flags |= 0b1000_0000;
    }
    if connect.password.is_some() {
        if connect.username.is_none() {
            return Err(EncodeError::PasswordWithoutUserName);
        }
        flags |= 0b0100_0000;
    }
    body.push(flags);
    body.extend(connect.keepalive_secs.to_be_bytes());
    put_str(body, "client id", &connect.client_id)?;
    if let Some(will) = &connect.last_will {
        put_str(body, "will topic", &will.topic)?;
        put_bytes(body, "will payload", &will.payload)?;
    }
    if let Some(username) = &connect.username {
        put_str(body, "username", username)?;
    }
    if let Some(password) = &connect.password {
        put_str(body, "password", password)?;
    }
    Ok(())
}

fn encode_publish(publish: &Publish, body: &mut Vec<u8>) -> Result<u8, EncodeError> {
    if publish.topic.is_empty() {
        return Err(EncodeError::EmptyTopic);
    }
    let mut flags = publish.qos.bits() << 1;
    if publish.dup {
        if publish.qos == QoS::AtMostOnce {
            return Err(EncodeError::DupWithoutQos1);
        }
        flags |= 0b0000_1000;
    }
    if publish.retain {
        flags |= 0b0000_0001;
    }
    put_str(body, "topic", &publish.topic)?;
    match (publish.qos, publish.packet_id) {
        (QoS::AtMostOnce, _) => {}
        (QoS::AtLeastOnce, Some(id)) => body.extend(id.to_be_bytes()),
        (QoS::AtLeastOnce, None) => return Err(EncodeError::MissingPacketId),
    }
    body.extend(&publish.payload);
    Ok(flags)
}

fn encode_subscribe(sub: &Subscribe, body: &mut Vec<u8>) -> Result<(), EncodeError> {
    if sub.topics.is_empty() {
        return Err(EncodeError::EmptySubscribeList);
    }
    body.extend(sub.packet_id.to_be_bytes());
    for topic in &sub.topics {
        put_str(body, "topic filter", &topic.topic)?;
        body.push(topic.qos.bits());
    }
    Ok(())
}

/// Reads one body field at a time; every short read is [`ProtocolError::TruncatedBody`].
struct BodyReader<'a> {
    bytes: &'a [u8],
    pos: usize,
}

impl<'a> BodyReader<'a> {
    fn take(&mut self, len: usize) -> Result<&'a [u8], ProtocolError> {
        let end = self
            .pos
            .checked_add(len)
            .ok_or(ProtocolError::TruncatedBody)?;
        let slice = self
            .bytes
            .get(self.pos..end)
            .ok_or(ProtocolError::TruncatedBody)?;
        self.pos = end;
        Ok(slice)
    }

    fn u8(&mut self) -> Result<u8, ProtocolError> {
        let &[byte] = self.take(1)? else {
            return Err(ProtocolError::TruncatedBody);
        };
        Ok(byte)
    }

    fn u16(&mut self) -> Result<u16, ProtocolError> {
        let &[lead, trail] = self.take(2)? else {
            return Err(ProtocolError::TruncatedBody);
        };
        Ok(u16::from_be_bytes([lead, trail]))
    }

    fn string(&mut self) -> Result<String, ProtocolError> {
        let len = usize::from(self.u16()?);
        let bytes = self.take(len)?;
        let text = std::str::from_utf8(bytes)
            .map(str::to_string)
            .map_err(|_| ProtocolError::InvalidUtf8)?;
        if text.contains('\0') {
            return Err(ProtocolError::StringHasNul);
        }
        Ok(text)
    }

    fn payload(&mut self) -> Result<Vec<u8>, ProtocolError> {
        let rest = self
            .bytes
            .get(self.pos..)
            .ok_or(ProtocolError::TruncatedBody)?;
        let copied = rest.to_vec();
        self.pos = self.bytes.len();
        Ok(copied)
    }

    const fn expect_end(self) -> Result<(), ProtocolError> {
        if self.pos == self.bytes.len() {
            Ok(())
        } else {
            Err(ProtocolError::TrailingBytes)
        }
    }
}

fn parse_body(ptype: u8, flags: u8, body: &[u8]) -> Result<Packet, ProtocolError> {
    match ptype {
        TYPE_CONNECT => Ok(Packet::Connect(parse_connect(flags, body)?)),
        TYPE_CONNACK => Ok(Packet::ConnAck(parse_connack(flags, body)?)),
        TYPE_PUBLISH => Ok(Packet::Publish(parse_publish(flags, body)?)),
        TYPE_PUBACK => {
            if flags != 0 {
                return Err(ProtocolError::BadFlags {
                    packet_type: ptype,
                    flags,
                });
            }
            let mut r = BodyReader {
                bytes: body,
                pos: 0,
            };
            let packet_id = r.u16()?;
            r.expect_end()?;
            Ok(Packet::PubAck { packet_id })
        }
        TYPE_SUBSCRIBE => Ok(Packet::Subscribe(parse_subscribe(flags, body)?)),
        TYPE_SUBACK => Ok(Packet::SubAck(parse_suback(flags, body)?)),
        TYPE_PINGREQ | TYPE_PINGRESP | TYPE_DISCONNECT => {
            if flags != 0 || !body.is_empty() {
                return Err(ProtocolError::UnexpectedBody);
            }
            Ok(match ptype {
                TYPE_PINGREQ => Packet::PingReq,
                TYPE_PINGRESP => Packet::PingResp,
                _ => Packet::Disconnect,
            })
        }
        other => Err(ProtocolError::UnknownPacketType(other)),
    }
}

fn parse_connect(flags: u8, body: &[u8]) -> Result<Connect, ProtocolError> {
    if flags != 0 {
        return Err(ProtocolError::BadFlags {
            packet_type: TYPE_CONNECT,
            flags,
        });
    }
    let mut r = BodyReader {
        bytes: body,
        pos: 0,
    };
    let name = r.string()?;
    let level = r.u8()?;
    if name != "MQTT" || level != 4 {
        return Err(ProtocolError::UnsupportedProtocol { name, level });
    }
    let flags = r.u8()?;
    if flags & 0b0000_0001 != 0 {
        return Err(ProtocolError::BadFlags {
            packet_type: TYPE_CONNECT,
            flags,
        });
    }
    let keepalive_secs = r.u16()?;
    let clean_session = flags & 0b0000_0010 != 0;
    let will_flag = flags & 0b0000_0100 != 0;
    let will_qos = (flags >> 3) & 0b11;
    let will_retain = flags & 0b0010_0000 != 0;
    let user_flag = flags & 0b1000_0000 != 0;
    let pass_flag = flags & 0b0100_0000 != 0;
    if !will_flag && (will_qos != 0 || will_retain) {
        return Err(ProtocolError::BadFlags {
            packet_type: TYPE_CONNECT,
            flags,
        });
    }
    let client_id = r.string()?;
    let last_will = if will_flag {
        let topic = r.string()?;
        if topic.is_empty() {
            return Err(ProtocolError::EmptyTopic);
        }
        let qos = QoS::from_bits(will_qos).ok_or(ProtocolError::BadQoS(will_qos))?;
        let plen = usize::from(r.u16()?);
        let payload = r.take(plen)?.to_vec();
        Some(LastWill {
            topic,
            payload,
            qos,
            retain: will_retain,
        })
    } else {
        None
    };
    let username = user_flag.then(|| r.string()).transpose()?;
    let password = if pass_flag {
        if !user_flag {
            return Err(ProtocolError::PasswordWithoutUserName);
        }
        Some(r.string()?)
    } else {
        None
    };
    r.expect_end()?;
    Ok(Connect {
        client_id,
        keepalive_secs,
        clean_session,
        last_will,
        username,
        password,
    })
}

fn parse_connack(flags: u8, body: &[u8]) -> Result<ConnAck, ProtocolError> {
    if flags != 0 {
        return Err(ProtocolError::BadFlags {
            packet_type: TYPE_CONNACK,
            flags,
        });
    }
    let mut r = BodyReader {
        bytes: body,
        pos: 0,
    };
    let session_present = r.u8()? != 0;
    let return_code = r.u8()?;
    r.expect_end()?;
    if session_present {
        return Err(ProtocolError::SessionPresent);
    }
    if return_code > 5 {
        return Err(ProtocolError::BadReturnCode {
            packet_type: TYPE_CONNACK,
            code: return_code,
        });
    }
    Ok(ConnAck {
        session_present: false,
        return_code,
    })
}

fn parse_publish(flags: u8, body: &[u8]) -> Result<Publish, ProtocolError> {
    let dup = flags & 0b0000_1000 != 0;
    let qos =
        QoS::from_bits((flags >> 1) & 0b11).ok_or(ProtocolError::BadQoS((flags >> 1) & 0b11))?;
    if dup && qos == QoS::AtMostOnce {
        return Err(ProtocolError::BadFlags {
            packet_type: TYPE_PUBLISH,
            flags,
        });
    }
    let mut r = BodyReader {
        bytes: body,
        pos: 0,
    };
    let topic = r.string()?;
    if topic.is_empty() {
        return Err(ProtocolError::EmptyTopic);
    }
    if topic.contains(['+', '#']) {
        return Err(ProtocolError::WildcardInPublishTopic);
    }
    let packet_id = (qos == QoS::AtLeastOnce).then(|| r.u16()).transpose()?;
    let payload = r.payload()?;
    Ok(Publish {
        topic,
        payload,
        qos,
        retain: flags & 0b0000_0001 != 0,
        dup,
        packet_id,
    })
}

fn parse_subscribe(flags: u8, body: &[u8]) -> Result<Subscribe, ProtocolError> {
    if flags != 0b0000_0010 {
        return Err(ProtocolError::BadFlags {
            packet_type: TYPE_SUBSCRIBE,
            flags,
        });
    }
    let mut r = BodyReader {
        bytes: body,
        pos: 0,
    };
    let packet_id = r.u16()?;
    let mut topics = Vec::new();
    while r.pos < body.len() {
        let topic = r.string()?;
        let bits = r.u8()?;
        let qos = QoS::from_bits(bits).ok_or(ProtocolError::BadQoS(bits))?;
        topics.push(Subscription { topic, qos });
    }
    if topics.is_empty() {
        return Err(ProtocolError::EmptySubscribeList);
    }
    Ok(Subscribe { packet_id, topics })
}

fn parse_suback(flags: u8, body: &[u8]) -> Result<SubAck, ProtocolError> {
    if flags != 0 {
        return Err(ProtocolError::BadFlags {
            packet_type: TYPE_SUBACK,
            flags,
        });
    }
    let mut r = BodyReader {
        bytes: body,
        pos: 0,
    };
    let packet_id = r.u16()?;
    let mut return_codes = Vec::new();
    while r.pos < body.len() {
        let code = r.u8()?;
        if !matches!(code, 0 | 1 | 2 | 0x80) {
            return Err(ProtocolError::BadReturnCode {
                packet_type: TYPE_SUBACK,
                code,
            });
        }
        return_codes.push(code);
    }
    if return_codes.is_empty() {
        return Err(ProtocolError::BadReturnCode {
            packet_type: TYPE_SUBACK,
            code: 0,
        });
    }
    Ok(SubAck {
        packet_id,
        return_codes,
    })
}

#[cfg(test)]
mod tests;
