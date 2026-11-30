//! Migration guide prompt

use std::collections::HashMap;

use tower_mcp::{GetPromptResult, Prompt, PromptBuilder, PromptMessage, PromptRole};

use crate::prompts::args::required;

pub fn build() -> Prompt {
    PromptBuilder::new("migration_guide")
        .description("Generate a migration guide for switching between two crates")
        .required_arg("from_crate", "The crate being replaced")
        .required_arg("to_crate", "The crate being adopted")
        .handler(|args: HashMap<String, String>| async move {
            let from_crate = required(&args, "from_crate", "migration_guide")?;
            let to_crate = required(&args, "to_crate", "migration_guide")?;

            let prompt = format!(
                "Please generate a migration guide for switching from '{}' to '{}'.\n\n\
                 Use the available tools to gather data:\n\
                 - compare_crates on both crates to get a side-by-side overview\n\
                 - get_crate_docs for '{}' to understand its API surface\n\
                 - get_crate_docs for '{}' to understand its API surface\n\n\
                 Then analyze and document the following:\n\n\
                 1. **Dependencies**: Compare dependency counts and notable differences\n\
                 2. **Features**: Feature flags available in each crate and equivalents\n\
                 3. **MSRV**: Minimum Supported Rust Version for each crate\n\
                 4. **License**: License compatibility concerns\n\
                 5. **Key Differences**: API changes, renamed types/functions, removed or added concepts\n\
                 6. **Migration Concerns**: Breaking changes, behavioral differences, known pitfalls\n\n\
                 Produce a structured migration guide with step-by-step instructions for \
                 switching from '{}' to '{}'.",
                from_crate,
                to_crate,
                from_crate,
                to_crate,
                from_crate,
                to_crate,
            );

            Ok(GetPromptResult {
                description: Some(format!(
                    "Migration guide from '{}' to '{}'",
                    from_crate, to_crate
                )),
                messages: vec![PromptMessage {
                    role: PromptRole::User,
                    content: tower_mcp::protocol::Content::Text {
                        text: prompt,
                        annotations: None,
                        meta: None,
                    },
                    meta: None,
                }],
                meta: None,
            })
        })
        .build()
}

// migration_guide has no optional arguments; tests 1 and 3 only.
#[cfg(test)]
mod tests {
    use super::*;

    use crate::prompts::args::assert_invalid_params;

    #[tokio::test]
    async fn required_args_appear_in_text() {
        let prompt = build();
        let mut args = HashMap::new();
        args.insert("from_crate".to_string(), "hyper".to_string());
        args.insert("to_crate".to_string(), "reqwest".to_string());
        let result = prompt.get(args).await.unwrap();
        let text = result.first_message_text().expect("expected message text");
        assert!(text.contains("hyper"));
        assert!(text.contains("reqwest"));
    }

    #[tokio::test]
    async fn description_is_set() {
        let prompt = build();
        let mut args = HashMap::new();
        args.insert("from_crate".to_string(), "hyper".to_string());
        args.insert("to_crate".to_string(), "reqwest".to_string());
        let result = prompt.get(args).await.unwrap();
        assert!(result.description.is_some());
        let desc = result.description.unwrap();
        assert!(desc.contains("hyper"));
        assert!(desc.contains("reqwest"));
    }

    /// A declared-required argument that is absent must be refused, not
    /// replaced with a placeholder (#181).
    #[tokio::test]
    async fn missing_from_crate_is_invalid_params() {
        let prompt = build();
        let mut args = HashMap::new();
        args.insert("to_crate".to_string(), "clap".to_string());
        let err = prompt
            .get(args)
            .await
            .expect_err("missing from_crate must fail");
        assert_invalid_params(&err, &["from_crate", "migration_guide"]);
    }

    /// Present but empty breaks these prompts the same way absent does.
    #[tokio::test]
    async fn empty_from_crate_is_invalid_params() {
        let prompt = build();
        let mut args = HashMap::new();
        args.insert("from_crate".to_string(), "".to_string());
        args.insert("to_crate".to_string(), "clap".to_string());
        let err = prompt
            .get(args)
            .await
            .expect_err("empty from_crate must fail");
        assert_invalid_params(&err, &["from_crate"]);
    }

    /// A declared-required argument that is absent must be refused, not
    /// replaced with a placeholder (#181).
    #[tokio::test]
    async fn missing_to_crate_is_invalid_params() {
        let prompt = build();
        let mut args = HashMap::new();
        args.insert("from_crate".to_string(), "structopt".to_string());
        let err = prompt
            .get(args)
            .await
            .expect_err("missing to_crate must fail");
        assert_invalid_params(&err, &["to_crate", "migration_guide"]);
    }

    /// Present but empty breaks these prompts the same way absent does.
    #[tokio::test]
    async fn empty_to_crate_is_invalid_params() {
        let prompt = build();
        let mut args = HashMap::new();
        args.insert("from_crate".to_string(), "structopt".to_string());
        args.insert("to_crate".to_string(), "".to_string());
        let err = prompt
            .get(args)
            .await
            .expect_err("empty to_crate must fail");
        assert_invalid_params(&err, &["to_crate"]);
    }
}
