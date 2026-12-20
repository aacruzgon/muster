//! The `muster` CLI's version, read and compared the same way by the CLI, which checks the
//! server's `Muster-Min-CLI-Version`, and by `musterd`, which checks `Muster-CLI-Version`.

use core::fmt;

/// `major.minor.patch`; a pre-release or build suffix is ignored.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub struct CliVersion(u64, u64, u64);

impl CliVersion {
    /// The version `text` names, or `None` if it isn't one.
    #[must_use]
    pub fn parse(text: &str) -> Option<Self> {
        let core = text.trim().split(['-', '+']).next()?;
        let mut parts = core.split('.');
        let version = Self(
            parts.next()?.parse().ok()?,
            parts.next()?.parse().ok()?,
            parts.next()?.parse().ok()?,
        );
        parts.next().is_none().then_some(version)
    }
}

impl fmt::Display for CliVersion {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}.{}.{}", self.0, self.1, self.2)
    }
}

/// The one line a CLI older than the server's minimum is told: by the CLI itself, and in
/// the detail of `musterd`'s 426.
#[must_use]
pub fn cli_too_old(min: &dyn fmt::Display, this: &dyn fmt::Display) -> String {
    format!("the server needs CLI {min} or newer, and this is {this}")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn versions_order_by_number_and_ignore_a_suffix() {
        let v = |text| CliVersion::parse(text).unwrap();
        assert!(v("0.2.0") > v("0.1.9"));
        assert!(v("0.10.0") > v("0.9.0"));
        assert_eq!(v(" 1.2.3-rc.1+build "), v("1.2.3"));
        assert_eq!(v("1.2.3-rc.1").to_string(), "1.2.3");
        for text in ["", "1.2", "1.2.3.4", "a.b.c", "v1.2.3", "curl/8.5.0"] {
            assert_eq!(CliVersion::parse(text), None, "{text}");
        }
    }
}
