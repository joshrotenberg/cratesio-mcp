//! Compare crates prompt

use std::collections::HashMap;

use tower_mcp::{GetPromptResult, Prompt, PromptBuilder, PromptMessage, PromptRole};

use crate::prompts::args::required;

pub fn build() -> Prompt {
    PromptBuilder::new("compare_crates_analysis")
        .description("Compare two or more crates for a specific use case")
        .required_arg("crates", "Comma-separated list of crate names to compare")
        .required_arg("use_case", "What you want to use these crates for")
        .handler(|args: HashMap<String, String>| async move {
            let crates = required(&args, "crates", "compare_crates_analysis")?;
            let use_case = required(&args, "use_case", "compare_crates_analysis")?;

            let crate_list: Vec<&str> = crates.split(',').map(|s| s.trim()).collect();

            let prompt = format!(
                "Please compare the following Rust crates for {}: {}\n\n\
                 For each crate, use the available tools to gather data and evaluate:\n\n\
                 1. **Features**: What each crate offers\n\
                 2. **API Design**: Ease of use, ergonomics\n\
                 3. **Performance**: Any known performance characteristics\n\
                 4. **Dependencies**: Use get_dependencies to check dependency counts\n\
                 5. **Maintenance**: Use get_crate_versions and get_owners to assess\n\
                 6. **Popularity**: Use get_downloads and get_reverse_dependencies\n\n\
                 Provide a comparison table and a final recommendation with reasoning.",
                use_case,
                crate_list.join(", ")
            );

            Ok(GetPromptResult {
                description: Some(format!("Compare crates: {}", crates)),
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

#[cfg(test)]
mod tests {
    use super::*;

    use crate::prompts::args::assert_invalid_params;

    /// A declared-required argument that is absent must be refused, not
    /// replaced with a placeholder (#181).
    #[tokio::test]
    async fn missing_crates_is_invalid_params() {
        let prompt = build();
        let mut args = HashMap::new();
        args.insert("use_case".to_string(), "JSON parsing".to_string());
        let err = prompt
            .get(args)
            .await
            .expect_err("missing crates must fail");
        assert_invalid_params(&err, &["crates", "compare_crates_analysis"]);
    }

    /// Present but empty breaks these prompts the same way absent does.
    #[tokio::test]
    async fn empty_crates_is_invalid_params() {
        let prompt = build();
        let mut args = HashMap::new();
        args.insert("crates".to_string(), "".to_string());
        args.insert("use_case".to_string(), "JSON parsing".to_string());
        let err = prompt.get(args).await.expect_err("empty crates must fail");
        assert_invalid_params(&err, &["crates"]);
    }

    /// A declared-required argument that is absent must be refused, not
    /// replaced with a placeholder (#181).
    #[tokio::test]
    async fn missing_use_case_is_invalid_params() {
        let prompt = build();
        let mut args = HashMap::new();
        args.insert("crates".to_string(), "serde, serde_json".to_string());
        let err = prompt
            .get(args)
            .await
            .expect_err("missing use_case must fail");
        assert_invalid_params(&err, &["use_case", "compare_crates_analysis"]);
    }

    /// Present but empty breaks these prompts the same way absent does.
    #[tokio::test]
    async fn empty_use_case_is_invalid_params() {
        let prompt = build();
        let mut args = HashMap::new();
        args.insert("crates".to_string(), "serde, serde_json".to_string());
        args.insert("use_case".to_string(), "".to_string());
        let err = prompt
            .get(args)
            .await
            .expect_err("empty use_case must fail");
        assert_invalid_params(&err, &["use_case"]);
    }

    #[tokio::test]
    async fn required_args_appear_in_text() {
        let prompt = build();
        let mut args = HashMap::new();
        args.insert("crates".to_string(), "serde, serde_json".to_string());
        args.insert("use_case".to_string(), "JSON parsing".to_string());
        let result = prompt.get(args).await.unwrap();
        let text = result.first_message_text().expect("expected message text");
        assert!(text.contains("serde, serde_json"), "{text}");
        assert!(text.contains("JSON parsing"), "{text}");
    }

    #[tokio::test]
    async fn description_is_set() {
        let prompt = build();
        let mut args = HashMap::new();
        args.insert("crates".to_string(), "serde, serde_json".to_string());
        args.insert("use_case".to_string(), "JSON parsing".to_string());
        let result = prompt.get(args).await.unwrap();
        assert!(result.description.is_some());
    }
}
