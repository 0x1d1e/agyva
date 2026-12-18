//! `agy --version` detection and parsing. All `agy` versions are accepted;
//! credential-shape validation still applies.

use std::fmt;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct AgyVersion {
    pub major: u32,
    pub minor: u32,
    pub patch: u32,
}

impl fmt::Display for AgyVersion {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}.{}.{}", self.major, self.minor, self.patch)
    }
}

/// Extract the first `X.Y.Z` token from `agy --version` output.
pub fn parse_version(output: &str) -> Option<AgyVersion> {
    output
        .split(|c: char| c.is_whitespace() || c == '(' || c == ')' || c == ',')
        .find_map(|tok| {
            let tok = tok.trim_start_matches('v');
            let core = tok.split(['-', '+']).next()?;
            let mut it = core.split('.');
            let major = it.next()?.parse().ok()?;
            let minor = it.next()?.parse().ok()?;
            let patch = it.next()?.parse().ok()?;
            it.next().is_none().then_some(AgyVersion {
                major,
                minor,
                patch,
            })
        })
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Compat {
    Supported(AgyVersion),
    /// Could not determine the version (agy missing or unparseable output).
    Unknown(String),
}

impl Compat {
    pub fn assess(detected: std::result::Result<AgyVersion, String>) -> Self {
        match detected {
            Ok(v) => Self::Supported(v),
            Err(why) => Self::Unknown(why),
        }
    }

    pub fn version_string(&self) -> Option<String> {
        match self {
            Self::Supported(v) => Some(v.to_string()),
            Self::Unknown(_) => None,
        }
    }

    pub fn is_supported(&self) -> bool {
        matches!(self, Self::Supported(_))
    }

    pub fn summary(&self) -> String {
        match self {
            Self::Supported(v) => format!("agy {v}"),
            Self::Unknown(why) => format!("agy version unknown ({why})"),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_common_shapes() {
        for (s, want) in [
            ("1.5.9", (1, 5, 9)),
            ("agy version 1.5.9\n", (1, 5, 9)),
            ("Antigravity CLI v1.6.0 (build abc)", (1, 6, 0)),
            ("agy 2.0.1-beta.1", (2, 0, 1)),
        ] {
            let v = parse_version(s).unwrap_or_else(|| panic!("parse {s}"));
            assert_eq!((v.major, v.minor, v.patch), want);
        }
        assert!(parse_version("no version here").is_none());
        assert!(parse_version("1.5").is_none());
    }

    #[test]
    fn accepts_any_parsed_version() {
        for (major, minor, patch) in [(1, 5, 9), (1, 6, 0), (2, 0, 0)] {
            let v = AgyVersion {
                major,
                minor,
                patch,
            };
            let compat = Compat::assess(Ok(v));
            assert_eq!(compat, Compat::Supported(v));
            assert!(compat.is_supported());
            assert_eq!(compat.summary(), format!("agy {major}.{minor}.{patch}"));
        }
        let unknown = Compat::assess(Err("agy not found".into()));
        assert!(!unknown.is_supported());
        assert_eq!(unknown.version_string(), None);
    }
}
