//! Argument access for prompt handlers.

use std::collections::HashMap;

use tower_mcp::{Error, Result};

/// Read an argument the prompt declares as required.
///
/// A prompt that declares an argument required and then substitutes a
/// placeholder when it is absent is worse than one that fails: the model goes to
/// work on the placeholder. `analyze_crate` with no `name` used to analyse a
/// crate called "unknown", and a caller who misspelled the key got exactly the
/// same result with nothing to indicate it (#181).
///
/// Whitespace-only counts as absent. A required argument present but empty has
/// the same effect on every prompt here as omitting it: `crates=""` renders an
/// empty crate list, which is the failure this is meant to prevent.
pub fn required<'a>(
    args: &'a HashMap<String, String>,
    name: &str,
    prompt: &str,
) -> Result<&'a str> {
    match args.get(name).map(|value| value.trim()) {
        Some(value) if !value.is_empty() => Ok(value),
        Some(_) => Err(Error::invalid_params(format!(
            "{prompt}: argument '{name}' is required and cannot be empty"
        ))),
        None => Err(Error::invalid_params(format!(
            "{prompt}: missing required argument '{name}'"
        ))),
    }
}

/// Read an argument the prompt declares as optional.
///
/// Returns `None` for absent, empty and whitespace-only alike, so a caller that
/// sends `use_case=""` does not get a prompt with a dangling "The intended use
/// case is:" and nothing after it.
pub fn optional<'a>(args: &'a HashMap<String, String>, name: &str) -> Option<&'a str> {
    args.get(name)
        .map(|value| value.trim())
        .filter(|value| !value.is_empty())
}

/// Assert an error is a JSON-RPC invalid-params error (-32602) whose message
/// names each of `needles`. Shared by the per-prompt tests, so they all check
/// the wire-level code and not just the text.
#[cfg(test)]
pub(crate) fn assert_invalid_params(err: &Error, needles: &[&str]) {
    match err {
        Error::JsonRpc(rpc) => {
            assert_eq!(rpc.code, -32602, "expected invalid params, got {rpc:?}");
            for needle in needles {
                assert!(
                    rpc.message.contains(needle),
                    "message {:?} should name {:?}",
                    rpc.message,
                    needle
                );
            }
        }
        other => panic!("expected a JSON-RPC error, got {other:?}"),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn args(pairs: &[(&str, &str)]) -> HashMap<String, String> {
        pairs
            .iter()
            .map(|(k, v)| (k.to_string(), v.to_string()))
            .collect()
    }

    #[test]
    fn required_returns_a_present_value_trimmed() {
        let a = args(&[("name", "  serde  ")]);
        assert_eq!(required(&a, "name", "analyze_crate").unwrap(), "serde");
    }

    #[test]
    fn required_names_the_missing_argument_and_the_prompt() {
        let err = required(&args(&[]), "name", "analyze_crate").unwrap_err();
        let message = err.to_string();
        assert!(message.contains("name"), "{message}");
        assert!(message.contains("analyze_crate"), "{message}");
        assert!(message.contains("missing required argument"), "{message}");
    }

    #[test]
    fn required_rejects_empty_and_whitespace_only() {
        for value in ["", "   ", "\t\n"] {
            let a = args(&[("crates", value)]);
            let err = required(&a, "crates", "stack_review").unwrap_err();
            assert!(
                err.to_string().contains("cannot be empty"),
                "value {value:?} should be rejected as empty: {err}"
            );
        }
    }

    #[test]
    fn required_does_not_confuse_a_different_key() {
        // The misspelling case from #181: crate_name instead of name.
        let a = args(&[("crate_name", "serde")]);
        assert!(required(&a, "name", "analyze_crate").is_err());
    }

    #[test]
    fn optional_treats_absent_empty_and_blank_alike() {
        assert_eq!(optional(&args(&[]), "use_case"), None);
        assert_eq!(optional(&args(&[("use_case", "")]), "use_case"), None);
        assert_eq!(optional(&args(&[("use_case", "  ")]), "use_case"), None);
    }

    #[test]
    fn optional_returns_a_present_value_trimmed() {
        let a = args(&[("use_case", " web service ")]);
        assert_eq!(optional(&a, "use_case"), Some("web service"));
    }
}
