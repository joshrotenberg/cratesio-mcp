//! Stack review prompt

use std::collections::HashMap;

use tower_mcp::{GetPromptResult, Prompt, PromptBuilder, PromptMessage, PromptRole};

use crate::prompts::args::{optional, required};

pub fn build() -> Prompt {
    PromptBuilder::new("stack_review")
        .description("Evaluate a set of crates as a cohesive stack for compatibility and health")
        .required_arg("crates", "Comma-separated list of crate names")
        .optional_arg(
            "use_case",
            "What the stack is for (e.g. 'async web service', 'CLI tool')",
        )
        .handler(|args: HashMap<String, String>| async move {
            let crates = required(&args, "crates", "stack_review")?;
            let use_case = optional(&args, "use_case");

            let crate_list: Vec<&str> = crates.split(',').map(|s| s.trim()).collect();

            let mut prompt = format!(
                "Please evaluate the following Rust crates as a cohesive stack: {}\n\n\
                 Use the available tools to perform a thorough stack review:\n\n\
                 1. **Health Check**: Run get_crate_health on each crate to assess individual health\n\
                 2. **Dependency Analysis**: Run get_dependencies on each crate to identify shared \
                 transitive dependencies and potential version conflicts\n\
                 3. **Overlap Detection**: Check for overlapping functionality across the stack \
                 (e.g. two HTTP clients, two async runtimes, two logging frameworks) and flag redundancies\n\
                 4. **MSRV Compatibility**: Evaluate the collective minimum supported Rust version \
                 (MSRV) across all crates and flag any incompatibilities\n\
                 5. **Stack Summary**: Summarize overall stack health, highlight concerns, and \
                 provide recommendations for improving cohesion or replacing problematic crates",
                crate_list.join(", ")
            );

            if let Some(uc) = use_case {
                prompt.push_str(&format!(
                    "\n\nThis stack is intended for: {}\n\
                     Please evaluate specifically for this use case and note whether the chosen \
                     crates are well-suited for it.",
                    uc
                ));
            }

            Ok(GetPromptResult {
                description: Some(format!("Review crate stack: {}", crates)),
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

    #[tokio::test]
    async fn required_args_appear_in_text() {
        let prompt = build();
        let mut args = HashMap::new();
        args.insert("crates".to_string(), "serde, tokio".to_string());
        let result = prompt.get(args).await.unwrap();
        let text = result.first_message_text().expect("expected message text");
        assert!(text.contains("serde"));
        assert!(text.contains("tokio"));
    }

    #[tokio::test]
    async fn optional_use_case_appears_in_text() {
        let prompt = build();
        let mut args = HashMap::new();
        args.insert("crates".to_string(), "axum, tower".to_string());
        args.insert("use_case".to_string(), "async web service".to_string());
        let result = prompt.get(args).await.unwrap();
        let text = result.first_message_text().expect("expected message text");
        assert!(text.contains("axum"));
        assert!(text.contains("async web service"));
    }

    #[tokio::test]
    async fn description_is_set() {
        let prompt = build();
        let mut args = HashMap::new();
        args.insert("crates".to_string(), "serde".to_string());
        let result = prompt.get(args).await.unwrap();
        assert!(result.description.is_some());
        assert!(result.description.unwrap().contains("serde"));
    }

    /// A declared-required argument that is absent must be refused, not
    /// replaced with a placeholder (#181).
    #[tokio::test]
    async fn missing_crates_is_invalid_params() {
        let prompt = build();
        // No other arguments to supply: this prompt's only required
        // argument is the one being omitted.
        let args = HashMap::new();
        let err = prompt
            .get(args)
            .await
            .expect_err("missing crates must fail");
        assert_invalid_params(&err, &["crates", "stack_review"]);
    }

    /// Present but empty breaks these prompts the same way absent does.
    #[tokio::test]
    async fn empty_crates_is_invalid_params() {
        let prompt = build();
        let mut args = HashMap::new();
        args.insert("crates".to_string(), "".to_string());
        let err = prompt.get(args).await.expect_err("empty crates must fail");
        assert_invalid_params(&err, &["crates"]);
    }
}
