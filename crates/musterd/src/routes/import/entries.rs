//! Counting what a line of an export holds, before any of it is kept.

use core::fmt;

use serde::de::{DeserializeSeed, Deserializer, Error, IgnoredAny, MapAccess, SeqAccess, Visitor};

/// The most entries an export's lists and objects may have, all together. One of a letter takes
/// four bytes of the file and many times that in memory. 10,000 tasks that each have a run and a
/// decision have some 440,000.
pub(in crate::routes) const MAX_ENTRIES: usize = 500_000;

/// The most on one line. The store writes a task whole, which takes several times its size.
pub(in crate::routes) const MAX_LINE_ENTRIES: usize = 100_000;

/// The fields of a line that aren't counted. A line has 25 at most, and the lines are limited
/// already.
const FIELDS: usize = 64;

/// The entries counted so far.
#[derive(Debug, Default)]
pub(super) struct Entries {
    file: usize,
    line: usize,
}

impl Entries {
    /// Counts the entries of one line, reading no further than the limits.
    ///
    /// # Errors
    /// When the line isn't JSON, or is over a limit or takes the file over one.
    pub(super) fn count(&mut self, raw: &[u8]) -> serde_json::Result<()> {
        self.line = 0;
        let mut json = serde_json::Deserializer::from_slice(raw);
        json.deserialize_any(Line(self))?;
        json.end()
    }

    fn add<E: Error>(&mut self) -> Result<(), E> {
        self.line += 1;
        self.file += 1;
        let (what, most) = if self.line > MAX_LINE_ENTRIES {
            ("a line of an export", MAX_LINE_ENTRIES)
        } else if self.file > MAX_ENTRIES {
            ("an export", MAX_ENTRIES)
        } else {
            return Ok(());
        };
        Err(E::custom(format_args!(
            "{what} holds at most {most} entries in its lists and objects, such as labels, \
             acceptance criteria and evidence"
        )))
    }
}

/// A line: its own fields are free, up to [`FIELDS`].
struct Line<'a>(&'a mut Entries);

/// A value in a line, whose entries all count.
struct Nested<'a>(&'a mut Entries);

impl<'de> DeserializeSeed<'de> for Nested<'_> {
    type Value = ();

    fn deserialize<D: Deserializer<'de>>(self, from: D) -> Result<(), D::Error> {
        from.deserialize_any(self)
    }
}

/// A value with no entries is passed over.
macro_rules! scalars {
    ($($visit:ident($of:ty)),*) => {$(
        fn $visit<E: Error>(self, _: $of) -> Result<(), E> {
            Ok(())
        }
    )*};
}

impl<'de> Visitor<'de> for Nested<'_> {
    type Value = ();

    fn expecting(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("a JSON value")
    }

    scalars!(
        visit_bool(bool),
        visit_i64(i64),
        visit_u64(u64),
        visit_f64(f64),
        visit_str(&str)
    );

    fn visit_unit<E: Error>(self) -> Result<(), E> {
        Ok(())
    }

    fn visit_seq<A: SeqAccess<'de>>(self, mut list: A) -> Result<(), A::Error> {
        while list.next_element_seed(Nested(self.0))?.is_some() {
            self.0.add()?;
        }
        Ok(())
    }

    fn visit_map<A: MapAccess<'de>>(self, mut fields: A) -> Result<(), A::Error> {
        while fields.next_key::<IgnoredAny>()?.is_some() {
            self.0.add()?;
            fields.next_value_seed(Nested(self.0))?;
        }
        Ok(())
    }
}

impl<'de> Visitor<'de> for Line<'_> {
    type Value = ();

    fn expecting(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("an export record")
    }

    fn visit_map<A: MapAccess<'de>>(self, mut fields: A) -> Result<(), A::Error> {
        let mut free = FIELDS;
        while fields.next_key::<IgnoredAny>()?.is_some() {
            match free.checked_sub(1) {
                Some(left) => free = left,
                None => self.0.add()?,
            }
            fields.next_value_seed(Nested(self.0))?;
        }
        Ok(())
    }
}
