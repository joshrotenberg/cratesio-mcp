//! Analyze crate prompt

use std::collections::HashMap;

use tower_mcp::{GetPromptResult, Prompt, PromptBuilder, PromptMessage, PromptRole};

use crate::prompts::args::{optional, required};

pub fn build() -> Prompt {
    PromptBuilder::new("analyze_crate")
        .description("Analyze a crate for quality, maintenance, and suitability")
        .required_arg("name", "Name of the crate to analyze")
        .optional_arg("use_case", "Your intended use case for the crate")
        .handler(|args: HashMap<String, String>| async move {
            let name = required(&args, "name", "analyze_crate")?;
            let use_case = optional(&args, "use_case");

            let mut prompt = format!(
                "Please analyze the Rust crate '{}' for the following aspects:\n\n\
                 1. **Quality**: Code quality, test coverage, documentation\n\
                 2. **Maintenance**: Activity level, responsiveness to issues\n\
                 3. **Popularity**: Download trends, community adoption\n\
                 4. **Alternatives**: Similar crates and how they compare\n\
                 5. **Recommendation**: Whether to use this crate\n\n\
                 Use the available tools to fetch data:\n\
                 - get_crate_info for details\n\
                 - get_crate_versions for release frequency\n\
                 - get_downloads for usage trends\n\
                 - get_reverse_dependencies for ecosystem impact\n\
                 - get_owners for maintainer info",
                name
            );

            if let Some(uc) = use_case {
                prompt.push_str(&format!(
                    "\n\nThe intended use case is: {}\n\
                     Please evaluate specifically for this use case.",
                    uc
                ));
            }

            Ok(GetPromptResult {
                description: Some(format!("Analyze the '{}' crate", name)),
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
    async fn missing_name_is_invalid_params() {
        let prompt = build();
        // No other arguments to supply: this prompt's only required
        // argument is the one being omitted.
        let args = HashMap::new();
        let err = prompt.get(args).await.expect_err("missing name must fail");
        assert_invalid_params(&err, &["name", "analyze_crate"]);
    }

    /// Present but empty breaks these prompts the same way absent does.
    #[tokio::test]
    async fn empty_name_is_invalid_params() {
        let prompt = build();
        let mut args = HashMap::new();
        args.insert("name".to_string(), "".to_string());
        let err = prompt.get(args).await.expect_err("empty name must fail");
        assert_invalid_params(&err, &["name"]);
    }

    #[tokio::test]
    async fn required_args_appear_in_text() {
        let prompt = build();
        let mut args = HashMap::new();
        args.insert("name".to_string(), "serde".to_string());
        let result = prompt.get(args).await.unwrap();
        let text = result.first_message_text().expect("expected message text");
        assert!(text.contains("serde"), "{text}");
    }

    #[tokio::test]
    async fn description_is_set() {
        let prompt = build();
        let mut args = HashMap::new();
        args.insert("name".to_string(), "serde".to_string());
        let result = prompt.get(args).await.unwrap();
        assert!(result.description.is_some());
    }
}
