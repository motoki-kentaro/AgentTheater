#![forbid(unsafe_code)]
//! One owner per viewing session. Only verified playback spans enter this model.
mod delivery;
mod playback;
pub use delivery::*;
pub use playback::*;

macro_rules! id {
    ($name:ident) => {
        #[derive(Debug, Clone, PartialEq, Eq, Hash)]
        pub struct $name(String);
        impl $name {
            pub fn new(value: impl Into<String>) -> Option<Self> {
                let value = value.into();
                (!value.is_empty() && !value.chars().any(|c| c.is_whitespace() || c.is_control()))
                    .then_some(Self(value))
            }
            pub fn as_str(&self) -> &str {
                &self.0
            }
        }
    };
}
id!(MediaId);
id!(SessionId);
id!(EventId);
id!(BatchId);

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub struct MediaMs(pub u64);
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub struct Epoch(pub u64);
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub struct Generation(pub u64);

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Scope {
    pub media: MediaId,
    pub session: SessionId,
    pub epoch: Epoch,
    pub generation: Generation,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Track {
    Video,
    Audio,
}

/// A frame can occupy a single timestamp. The entire context must be observed.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Dependency {
    pub from: MediaMs,
    pub start: MediaMs,
    pub end: MediaMs,
    pub required_until: MediaMs,
}
impl Dependency {
    pub fn valid(self) -> bool {
        self.from <= self.start && self.start <= self.end && self.end <= self.required_until
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Content {
    Frame { pts: i64 },
    Speech { text: String, provisional: bool },
}
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Event {
    pub id: EventId,
    pub scope: Scope,
    pub dependency: Dependency,
    pub complete: bool,
    pub content: Content,
}
impl Event {
    pub fn track(&self) -> Track {
        match self.content {
            Content::Frame { .. } => Track::Video,
            Content::Speech { .. } => Track::Audio,
        }
    }
}
