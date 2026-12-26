use super::{Error, MAX_ID, Result};
use serde::{Deserialize, Deserializer, Serialize, Serializer, de::Error as _};
use theater_domain::{Epoch, Generation, MediaId, Scope, SessionId};

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Wire {
    media: String,
    session: String,
    epoch: u64,
    generation: u64,
}
impl From<&Scope> for Wire {
    fn from(s: &Scope) -> Self {
        Self {
            media: s.media.as_str().into(),
            session: s.session.as_str().into(),
            epoch: s.epoch.0,
            generation: s.generation.0,
        }
    }
}
impl Wire {
    fn scope(self) -> Option<Scope> {
        if self.media.len() > MAX_ID || self.session.len() > MAX_ID {
            return None;
        }
        Some(Scope {
            media: MediaId::new(self.media)?,
            session: SessionId::new(self.session)?,
            epoch: Epoch(self.epoch),
            generation: Generation(self.generation),
        })
    }
}
pub fn serialize<S: Serializer>(scope: &Scope, s: S) -> std::result::Result<S::Ok, S::Error> {
    Wire::from(scope).serialize(s)
}
pub fn deserialize<'de, D: Deserializer<'de>>(d: D) -> std::result::Result<Scope, D::Error> {
    Wire::deserialize(d)?
        .scope()
        .ok_or_else(|| D::Error::custom("invalid scope"))
}
pub fn encode(scope: &Scope) -> Result<Vec<u8>> {
    if scope.media.as_str().len() > MAX_ID || scope.session.as_str().len() > MAX_ID {
        return Err(Error::Malformed);
    }
    serde_json::to_vec(&Wire::from(scope)).map_err(|_| Error::Malformed)
}
pub fn decode(bytes: &[u8]) -> Result<Scope> {
    serde_json::from_slice::<Wire>(bytes)
        .ok()
        .and_then(Wire::scope)
        .ok_or(Error::Malformed)
}
pub mod option {
    use super::*;
    pub fn serialize<S: Serializer>(
        scope: &Option<Scope>,
        s: S,
    ) -> std::result::Result<S::Ok, S::Error> {
        scope.as_ref().map(Wire::from).serialize(s)
    }
    pub fn deserialize<'de, D: Deserializer<'de>>(
        d: D,
    ) -> std::result::Result<Option<Scope>, D::Error> {
        Option::<Wire>::deserialize(d)?
            .map(|w| w.scope().ok_or_else(|| D::Error::custom("invalid scope")))
            .transpose()
    }
}
