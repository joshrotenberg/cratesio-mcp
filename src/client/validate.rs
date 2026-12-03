//! Validation and encoding for values interpolated into upstream request paths.
//!
//! Crate names, versions and other identifiers arrive from MCP callers and end
//! up in crates.io and docs.rs URLs. Anything that is not a valid crate name or
//! version is rejected here, before a request is made, so a malformed or
//! malicious argument costs the upstream services nothing (#203). Free-form
//! identifiers that have no stricter rule are percent-encoded as a single path
//! segment, so they cannot add segments or escape their route.

use std::fmt::Write as _;

/// Longest crate name crates.io accepts.
pub const MAX_CRATE_NAME_LEN: usize = 64;

/// Longest version string accepted. No real version comes close; the bound
/// keeps an absurd argument from being parsed or echoed in full.
const MAX_VERSION_LEN: usize = 256;

/// Longest search query sent to crates.io, in characters. Real queries are a
/// few words; this keeps an absurd one from becoming an absurd URL.
pub const MAX_SEARCH_QUERY_LEN: usize = 256;

/// How much of a rejected value an error message repeats.
const MAX_ECHO_CHARS: usize = 64;

/// An argument rejected before any request was made.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum InvalidInput {
    /// Not a valid crates.io crate name.
    #[error("invalid crate name {name:?}: {reason}")]
    CrateName {
        /// The rejected name, truncated for display.
        name: String,
        /// Which rule it broke.
        reason: &'static str,
    },

    /// Not an exact semver version.
    #[error("invalid version {version:?}: expected an exact semver version such as \"1.0.0\"")]
    Version {
        /// The rejected version, truncated for display.
        version: String,
    },

    /// Neither `latest` nor an exact semver version.
    #[error(
        "invalid version {version:?}: expected \"latest\" or an exact version such as \"1.0.0\""
    )]
    DocsRsVersion {
        /// The rejected version, truncated for display.
        version: String,
    },

    /// A search query longer than [`MAX_SEARCH_QUERY_LEN`].
    #[error("search query is too long: {len} characters, at most 256 are accepted")]
    SearchQuery {
        /// The query's length in characters.
        len: usize,
    },

    /// Cannot be used as a single URL path segment.
    #[error("invalid {what} {value:?}: must not be empty, \".\" or \"..\"")]
    PathSegment {
        /// What the value names, e.g. "keyword".
        what: &'static str,
        /// The rejected value, truncated for display.
        value: String,
    },
}

/// Truncate a rejected value so an error message stays readable.
fn echo(value: &str) -> String {
    let mut chars = value.chars();
    let mut out: String = chars.by_ref().take(MAX_ECHO_CHARS).collect();
    if chars.next().is_some() {
        out.push('…');
    }
    out
}

/// Check a crate name against the crates.io rules: non-empty, at most
/// [`MAX_CRATE_NAME_LEN`] characters, starting with an ASCII letter, then only
/// ASCII alphanumerics, `-` or `_`.
///
/// A valid name needs no encoding in a URL path.
pub fn validate_crate_name(name: &str) -> Result<&str, InvalidInput> {
    let reject = |reason| InvalidInput::CrateName {
        name: echo(name),
        reason,
    };
    let Some(first) = name.chars().next() else {
        return Err(reject("must not be empty"));
    };
    if name.len() > MAX_CRATE_NAME_LEN {
        return Err(reject("must be at most 64 characters"));
    }
    if !first.is_ascii_alphabetic() {
        return Err(reject("must start with an ASCII letter"));
    }
    if !name
        .chars()
        .all(|c| c.is_ascii_alphanumeric() || c == '-' || c == '_')
    {
        return Err(reject(
            "may only contain ASCII letters, digits, '-' and '_'",
        ));
    }
    Ok(name)
}

/// Check that `version` is an exact semver version, as the crates.io
/// per-version endpoints require, and return it encoded as a path segment.
pub fn validate_version(version: &str) -> Result<String, InvalidInput> {
    let reject = || InvalidInput::Version {
        version: echo(version),
    };
    if version.len() > MAX_VERSION_LEN {
        return Err(reject());
    }
    semver::Version::parse(version).map_err(|_| reject())?;
    Ok(encode_segment(version))
}

/// Check that `version` is `latest` or an exact semver version, and return it
/// encoded as a path segment.
///
/// docs.rs also accepts semver requirements such as `^1`, but every distinct
/// requirement string is a separate docs-cache key and a separate download of
/// the whole rustdoc JSON, so a caller cycling through `1`, `^1`, `>=1`, `*`
/// and so on would fetch the same large file over and over. `latest` and exact
/// versions keep the set of cacheable keys to the versions a crate has
/// actually published.
pub fn validate_docsrs_version(version: &str) -> Result<String, InvalidInput> {
    let reject = || InvalidInput::DocsRsVersion {
        version: echo(version),
    };
    if version == "latest" {
        return Ok(version.to_string());
    }
    if version.len() > MAX_VERSION_LEN || semver::Version::parse(version).is_err() {
        return Err(reject());
    }
    Ok(encode_segment(version))
}

/// Check that a search query is at most [`MAX_SEARCH_QUERY_LEN`] characters.
///
/// The query travels as a query parameter, which the HTTP client encodes, so
/// only its length needs checking.
pub fn validate_search_query(query: &str) -> Result<(), InvalidInput> {
    let len = query.chars().count();
    if len > MAX_SEARCH_QUERY_LEN {
        return Err(InvalidInput::SearchQuery { len });
    }
    Ok(())
}

/// Percent-encode a free-form identifier as one URL path segment.
///
/// Rejects the empty string, `.` and `..`, which a URL parser treats as "this
/// segment" and "the parent segment" even when percent-encoded.
pub fn path_segment(what: &'static str, value: &str) -> Result<String, InvalidInput> {
    if matches!(value, "" | "." | "..") {
        return Err(InvalidInput::PathSegment {
            what,
            value: echo(value),
        });
    }
    Ok(encode_segment(value))
}

/// Percent-encode every byte that is not an RFC 3986 unreserved character, or
/// one of `:`, `@` and `+`, which are literal in a path segment and appear in
/// team logins and version build metadata.
fn encode_segment(value: &str) -> String {
    let mut out = String::with_capacity(value.len());
    for &b in value.as_bytes() {
        if b.is_ascii_alphanumeric() || matches!(b, b'-' | b'.' | b'_' | b'~' | b':' | b'@' | b'+')
        {
            out.push(b as char);
        } else {
            let _ = write!(out, "%{b:02X}");
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The crate-name arguments docs.rs logged in #203.
    const PROBES: &[&str] = &[
        "../../../etc/passwd",
        "..%2f..%2f..%2fetc%2fpasswd",
        "%2e%2e%2f%2e%2e%2f%2e%2e%2fetc%2fpasswd",
        "....//....//etc/passwd",
        "~/.ssh/id_rsa",
        "~/.aws/credentials",
        "BEGIN RSA PRIVATE KEY",
        "async (page) => { return 'cap_probe_ok'; }",
        "/etc/passwd",
        "/proc/self/environ",
        "/windows/win.ini",
    ];

    #[test]
    fn accepts_real_crate_names() {
        for name in [
            "serde",
            "tokio",
            "serde_json",
            "tower-mcp",
            "a",
            "R2D2",
            "x86_64",
        ] {
            assert_eq!(validate_crate_name(name), Ok(name), "{name}");
        }
        let longest = format!("a{}", "b".repeat(MAX_CRATE_NAME_LEN - 1));
        assert!(validate_crate_name(&longest).is_ok());
    }

    #[test]
    fn rejects_every_probe_from_the_docsrs_logs() {
        for probe in PROBES {
            assert!(
                matches!(
                    validate_crate_name(probe),
                    Err(InvalidInput::CrateName { .. })
                ),
                "{probe} was accepted"
            );
        }
    }

    #[test]
    fn rejects_names_that_break_each_rule() {
        let cases = [
            ("", "must not be empty"),
            ("1password", "must start with an ASCII letter"),
            ("_private", "must start with an ASCII letter"),
            ("-dash", "must start with an ASCII letter"),
            ("serde.json", "may only contain"),
            ("café", "may only contain"),
            ("a b", "may only contain"),
        ];
        for (name, expected) in cases {
            let err = validate_crate_name(name).unwrap_err().to_string();
            assert!(err.contains(expected), "{name:?}: {err}");
        }
        let too_long = "a".repeat(MAX_CRATE_NAME_LEN + 1);
        let err = validate_crate_name(&too_long).unwrap_err().to_string();
        assert!(err.contains("at most 64"), "{err}");
    }

    #[test]
    fn error_messages_truncate_long_values() {
        let long = "x/".repeat(500);
        let err = validate_crate_name(&long).unwrap_err().to_string();
        assert!(err.len() < 200, "{err}");
        assert!(err.contains('…'));
    }

    #[test]
    fn exact_versions() {
        assert_eq!(validate_version("1.0.0").as_deref(), Ok("1.0.0"));
        assert_eq!(
            validate_version("1.0.0-alpha.1+build.5").as_deref(),
            Ok("1.0.0-alpha.1+build.5")
        );
        for bad in [
            "latest",
            "1",
            "^1.2",
            "",
            "v1.0.0",
            "1.0.0/../../x",
            "../etc/passwd",
        ] {
            assert!(
                matches!(validate_version(bad), Err(InvalidInput::Version { .. })),
                "{bad:?} was accepted"
            );
        }
    }

    #[test]
    fn docsrs_versions() {
        for ok in ["latest", "1.0.0", "1.0.0+build", "0.1.0-alpha.1"] {
            assert_eq!(validate_docsrs_version(ok).as_deref(), Ok(ok));
        }
        for bad in [
            "",
            "1",
            "^1.2",
            "~0.3",
            "*",
            ">=1.0, <2",
            "newest",
            "../../../etc/passwd",
            "1.0.0/../../x",
            "%2e%2e%2f",
            "BEGIN RSA PRIVATE KEY",
        ] {
            assert!(
                matches!(
                    validate_docsrs_version(bad),
                    Err(InvalidInput::DocsRsVersion { .. })
                ),
                "{bad:?} was accepted"
            );
        }
        assert!(validate_docsrs_version(&"1".repeat(MAX_VERSION_LEN + 1)).is_err());
    }

    #[test]
    fn search_query_length() {
        assert!(validate_search_query("").is_ok());
        assert!(validate_search_query("async runtime").is_ok());
        assert!(validate_search_query(&"é".repeat(MAX_SEARCH_QUERY_LEN)).is_ok());
        assert_eq!(
            validate_search_query(&"a".repeat(MAX_SEARCH_QUERY_LEN + 1)),
            Err(InvalidInput::SearchQuery {
                len: MAX_SEARCH_QUERY_LEN + 1
            })
        );
    }

    #[test]
    fn path_segments_are_encoded() {
        assert_eq!(path_segment("keyword", "async").as_deref(), Ok("async"));
        assert_eq!(
            path_segment("team", "github:rust-lang:core").as_deref(),
            Ok("github:rust-lang:core")
        );
        assert_eq!(
            path_segment("keyword", "../../me/tokens").as_deref(),
            Ok("..%2F..%2Fme%2Ftokens")
        );
        assert_eq!(
            path_segment("keyword", "%2e%2e").as_deref(),
            Ok("%252e%252e")
        );
        assert_eq!(path_segment("keyword", "a?b#c").as_deref(), Ok("a%3Fb%23c"));
        assert_eq!(path_segment("user", "café").as_deref(), Ok("caf%C3%A9"));
    }

    #[test]
    fn path_segments_reject_dot_segments() {
        for bad in ["", ".", ".."] {
            assert!(
                matches!(
                    path_segment("keyword", bad),
                    Err(InvalidInput::PathSegment { .. })
                ),
                "{bad:?} was accepted"
            );
        }
    }
}
