//! Keyword-related API endpoints.

use super::CratesIoClient;
use super::error::Error;
use super::types::{Keyword, KeywordsPage};
use super::wire::KeywordResponse;

impl CratesIoClient {
    /// Get paginated list of all keywords.
    pub async fn keywords(
        &self,
        page: Option<u64>,
        per_page: Option<u64>,
    ) -> Result<KeywordsPage, Error> {
        let mut params: Vec<(String, String)> = Vec::new();
        super::push_paging(&mut params, page, per_page);
        self.get_json_query("/keywords", &params).await
    }

    /// Get a single keyword by ID.
    pub async fn keyword(&self, id: &str) -> Result<Keyword, Error> {
        let id = super::validate::path_segment("keyword", id)?;
        let resp: KeywordResponse = self.get_json(&format!("/keywords/{id}")).await?;
        Ok(resp.keyword)
    }
}
