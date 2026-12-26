//! Core and audio-worker contract.
//!
//! Frame: payload length (u32 LE), kind (u8), payload. Lengths are checked
//! against the limit of their kind before anything is allocated.
#![forbid(unsafe_code)]
mod wire;
use serde::{Deserialize, Serialize, de::DeserializeOwned};
use std::io::Read;
use theater_domain::Scope;

pub const VERSION: u32 = 1;
pub const RATE: u64 = 16_000;
/// Largest PCM message: one second.
pub const MAX_PCM: usize = RATE as usize;
/// PCM the worker accepts ahead of what it has consumed: ten seconds.
pub const WINDOW: u64 = 10 * RATE;
pub const MAX_JSON: usize = 64 * 1024;
const MAX_ID: usize = 128;
/// Keeps every sample position far from overflow when converted.
pub const MAX_SAMPLE: u64 = 1 << 48;
pub const HEADER: usize = 5;

#[derive(Debug, thiserror::Error)]
pub enum Error {
    #[error("frame length {0} not allowed")]
    Length(usize),
    #[error("unknown frame kind {0}")]
    Kind(u8),
    #[error("malformed message")]
    Malformed,
    #[error("connection closed inside a frame")]
    Truncated,
    #[error("I/O: {0}")]
    Io(#[from] std::io::Error),
}
pub type Result<T> = std::result::Result<T, Error>;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Kind {
    Json,
    Pcm,
}
/// Validated frame header.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Header {
    pub kind: Kind,
    pub len: usize,
}
impl Header {
    pub fn parse(bytes: [u8; HEADER]) -> Result<Self> {
        let len = u32::from_le_bytes([bytes[0], bytes[1], bytes[2], bytes[3]]) as usize;
        let (kind, max) = match bytes[4] {
            1 => (Kind::Json, MAX_JSON),
            2 => (Kind::Pcm, 2 + 1024 + 8 + 4 * MAX_PCM),
            other => return Err(Error::Kind(other)),
        };
        if len == 0 || len > max {
            return Err(Error::Length(len));
        }
        Ok(Self { kind, len })
    }
}

/// Contiguous 16 kHz mono samples. `start` is the absolute media sample index.
#[derive(Debug, Clone, PartialEq)]
pub struct Pcm {
    pub scope: Scope,
    pub start: u64,
    pub samples: Vec<f32>,
}

/// Core to worker.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case", deny_unknown_fields)]
pub enum Command {
    Hello {
        version: u32,
    },
    /// Resets speech state. Models stay loaded.
    Start {
        #[serde(with = "wire")]
        scope: Scope,
        origin: u64,
    },
    /// Sent as a binary frame only.
    #[serde(skip)]
    Pcm(Pcm),
    /// All PCM up to `end` was delivered and the source ended normally.
    End {
        #[serde(with = "wire")]
        scope: Scope,
        end: u64,
    },
    Cancel {
        #[serde(with = "wire")]
        scope: Scope,
    },
    Ping {
        seq: u64,
    },
    Shutdown {},
}

/// Sample positions of one analysis, never estimated.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Positions {
    pub received: u64,
    pub vad: u64,
    /// Start of speech that is not settled yet, padding included.
    pub open: Option<u64>,
    /// Every utterance that starts before this has been recognised.
    pub recognized: u64,
    /// No later utterance can start before this. Absent until analysis has covered anything.
    pub watermark: Option<u64>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Utterance {
    /// First sample that influenced the detector state.
    pub from: u64,
    pub start: u64,
    pub end: u64,
    /// Last sample examined to settle this utterance.
    pub ready: u64,
    pub provisional: bool,
    pub text: String,
    pub tokens: Vec<String>,
    pub token_ms: Vec<u64>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum FaultKind {
    Version,
    Load,
    Protocol,
    Inference,
}

/// Worker to core.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case", deny_unknown_fields)]
pub enum Reply {
    Ready {
        version: u32,
        load_ms: u64,
    },
    /// Everything settled before this position was sent earlier on this connection.
    Progress {
        #[serde(with = "wire")]
        scope: Scope,
        positions: Positions,
        /// PCM may be sent up to this absolute sample.
        credit: u64,
    },
    Speech {
        #[serde(with = "wire")]
        scope: Scope,
        utterance: Utterance,
    },
    /// Normal end. Not used for cancellation or failure.
    Finished {
        #[serde(with = "wire")]
        scope: Scope,
        positions: Positions,
    },
    /// Nothing for this scope follows.
    Cancelled {
        #[serde(with = "wire")]
        scope: Scope,
    },
    Pong {
        seq: u64,
        /// Time spent so far in the native call that is running, if any.
        busy_ms: Option<u64>,
    },
    Fault {
        #[serde(with = "wire::option")]
        scope: Option<Scope>,
        kind: FaultKind,
        message: String,
    },
}

fn frame(kind: u8, payload: &[u8]) -> Result<Vec<u8>> {
    let len = u32::try_from(payload.len()).map_err(|_| Error::Length(payload.len()))?;
    let [a, b, c, d] = len.to_le_bytes();
    Header::parse([a, b, c, d, kind])?;
    let mut out = Vec::with_capacity(HEADER + payload.len());
    out.extend([a, b, c, d, kind]);
    out.extend_from_slice(payload);
    Ok(out)
}
fn json(value: &impl Serialize) -> Result<Vec<u8>> {
    frame(1, &serde_json::to_vec(value).map_err(|_| Error::Malformed)?)
}
fn parse<T: DeserializeOwned>(payload: &[u8]) -> Result<T> {
    serde_json::from_slice(payload).map_err(|_| Error::Malformed)
}

impl Command {
    pub fn encode(&self) -> Result<Vec<u8>> {
        let Self::Pcm(pcm) = self else {
            return json(self);
        };
        if pcm.samples.is_empty() || pcm.samples.len() > MAX_PCM {
            return Err(Error::Length(pcm.samples.len()));
        }
        let scope = wire::encode(&pcm.scope)?;
        let mut out = Vec::with_capacity(10 + scope.len() + 4 * pcm.samples.len());
        out.extend((scope.len() as u16).to_le_bytes());
        out.extend(scope);
        out.extend(pcm.start.to_le_bytes());
        out.extend(pcm.samples.iter().flat_map(|x| x.to_le_bytes()));
        frame(2, &out)
    }
    pub fn decode(kind: Kind, payload: &[u8]) -> Result<Self> {
        if kind == Kind::Json {
            return parse(payload);
        }
        let split = |data: &'_ [u8], at: usize| {
            data.split_at_checked(at)
                .map(|(a, b)| (a.to_vec(), b.to_vec()))
                .ok_or(Error::Malformed)
        };
        let (len, rest) = split(payload, 2)?;
        let (scope, rest) = split(&rest, usize::from(u16::from_le_bytes([len[0], len[1]])))?;
        let (start, data) = split(&rest, 8)?;
        let samples: Vec<f32> = data
            .as_chunks::<4>()
            .0
            .iter()
            .map(|b| f32::from_le_bytes(*b))
            .collect();
        if data.len() % 4 != 0
            || samples.is_empty()
            || samples.len() > MAX_PCM
            || !samples.iter().all(|x| x.is_finite())
        {
            return Err(Error::Malformed);
        }
        Ok(Self::Pcm(Pcm {
            scope: wire::decode(&scope)?,
            start: u64::from_le_bytes(start.try_into().map_err(|_| Error::Malformed)?),
            samples,
        }))
    }
}
impl Reply {
    pub fn encode(&self) -> Result<Vec<u8>> {
        json(self)
    }
    pub fn decode(kind: Kind, payload: &[u8]) -> Result<Self> {
        match kind {
            Kind::Json => parse(payload),
            Kind::Pcm => Err(Error::Malformed),
        }
    }
}

/// Blocking read of one frame. None is a close on a frame boundary.
pub fn read(r: &mut impl Read) -> Result<Option<(Kind, Vec<u8>)>> {
    let mut head = [0; HEADER];
    let mut n = 0;
    while n < HEADER {
        match r.read(&mut head[n..]) {
            Ok(0) if n == 0 => return Ok(None),
            Ok(0) => return Err(Error::Truncated),
            Ok(k) => n += k,
            Err(e) if e.kind() == std::io::ErrorKind::Interrupted => {}
            Err(e) => return Err(e.into()),
        }
    }
    let head = Header::parse(head)?;
    let mut data = vec![0; head.len];
    r.read_exact(&mut data).map_err(|e| match e.kind() {
        std::io::ErrorKind::UnexpectedEof => Error::Truncated,
        _ => e.into(),
    })?;
    Ok(Some((head.kind, data)))
}

pub fn floor_ms(sample: u64) -> u64 {
    sample * 1000 / RATE
}
pub fn ceil_ms(sample: u64) -> u64 {
    (sample * 1000).div_ceil(RATE)
}
