//! Values of the sets `/v1` may grow, as a client reads them.

use core::fmt;

use serde::de::DeserializeOwned;
use serde::de::value::{Error as ValueError, StrDeserializer};
use serde::{Deserialize, Deserializer, Serialize, Serializer};

/// A value of a set that `/v1` may grow (docs/versioning.md lists them): one this build
/// knows, or the wire name of one added since.
///
/// `musterd` only sends values it knows, so [`Growing::Unknown`] is only ever read, by a
/// client older than the server. It keeps the name, to show and to pass on, instead of
/// refusing the whole answer, as `/v1`'s promise that it only grows needs.
///
/// It is written as the value itself, so a field's schema is the set's own. Only response
/// views carry it: a request takes the set's own type, which refuses a value it doesn't
/// know (exit 1).
///
/// ```
/// use muster_api::Growing;
/// use muster_core::Status;
///
/// let known: Growing<Status> = serde_json::from_str(r#""blocked""#).unwrap();
/// assert_eq!(known, Status::Blocked);
/// let newer: Growing<Status> = serde_json::from_str(r#""frozen""#).unwrap();
/// assert_eq!(newer, Growing::Unknown("frozen".to_owned()));
/// assert_eq!(serde_json::to_string(&newer).unwrap(), r#""frozen""#);
/// assert_eq!(newer.to_string(), "frozen (unknown)");
/// // A value that isn't a name at all is still refused.
/// assert!(serde_json::from_str::<Growing<Status>>("7").is_err());
/// ```
#[derive(Debug, Clone, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub enum Growing<T> {
    /// A value this build knows.
    Known(T),
    /// The wire name of a value this build doesn't know.
    Unknown(String),
}

impl<T> Growing<T> {
    /// The value, if this build knows it.
    pub const fn known(&self) -> Option<&T> {
        match self {
            Self::Known(value) => Some(value),
            Self::Unknown(_) => None,
        }
    }
}

impl<T> From<T> for Growing<T> {
    fn from(value: T) -> Self {
        Self::Known(value)
    }
}

/// A known value equals the value itself; an unknown one equals no value this build has.
impl<T: PartialEq> PartialEq<T> for Growing<T> {
    fn eq(&self, other: &T) -> bool {
        self.known() == Some(other)
    }
}

impl<T: Serialize> Serialize for Growing<T> {
    fn serialize<S: Serializer>(&self, s: S) -> Result<S::Ok, S::Error> {
        match self {
            Self::Known(value) => value.serialize(s),
            Self::Unknown(name) => s.serialize_str(name),
        }
    }
}

impl<'de, T: DeserializeOwned> Deserialize<'de> for Growing<T> {
    /// A name, read as `T` when it is one of `T`'s; any other name is kept as unknown.
    /// What isn't a name is refused, as `T` would refuse it.
    fn deserialize<D: Deserializer<'de>>(d: D) -> Result<Self, D::Error> {
        let name = String::deserialize(d)?;
        let known = T::deserialize(StrDeserializer::<ValueError>::new(&name));
        Ok(known.map_or(Self::Unknown(name), Self::Known))
    }
}

impl<T: Serialize> fmt::Display for Growing<T> {
    /// The wire name, marked `(unknown)` for a value this build doesn't know.
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Known(value) => match serde_json::to_value(value) {
                Ok(serde_json::Value::String(name)) => f.write_str(&name),
                Ok(other) => write!(f, "{other}"),
                Err(_) => Err(fmt::Error),
            },
            Self::Unknown(name) => write!(f, "{name} (unknown)"),
        }
    }
}
