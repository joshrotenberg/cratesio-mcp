//! Crate-related API endpoints.

use std::collections::HashMap;

use super::CratesIoClient;
use super::error::Error;
use super::query::CratesQuery;
use super::types::{
    Crate, CrateDownloads, CrateResponse, CrateSettings, CratesPage, FollowingResponse, OkResponse,
    ReverseDependencies, ReverseDependency, Summary,
};
use super::wire::{ReverseDependenciesRaw, UpdateCrateRequest};
use crate::client::types::CrateVersion;

impl CratesIoClient {
    /// Get crates.io summary statistics.
    pub async fn summary(&self) -> Result<Summary, Error> {
        self.get_json("/summary").await
    }

    /// Search for crates.
    pub async fn crates(&self, query: CratesQuery) -> Result<CratesPage, Error> {
        let mut params: Vec<(String, String)> = Vec::new();
        if let Some(search) = query.search {
            params.push(("q".into(), search));
        }
        if let Some(sort) = query.sort {
            params.push(("sort".into(), sort.as_str().into()));
        }
        if let Some(page) = query.page {
            params.push(("page".into(), page.to_string()));
        }
        if let Some(per_page) = query.per_page {
            params.push(("per_page".into(), per_page.to_string()));
        }
        self.get_json_query("/crates", &params).await
    }

    /// Get detailed information about a crate.
    pub async fn get_crate(&self, name: &str) -> Result<CrateResponse, Error> {
        let name = super::validate::validate_crate_name(name)?;
        self.get_json(&format!("/crates/{name}")).await
    }

    /// Maximum crate ids crates.io will return from one `ids[]` lookup.
    ///
    /// The `/crates` index caps `per_page` at 100.
    pub const MAX_IDS_PER_LOOKUP: usize = 100;

    /// Look up several crates by exact name in a single request.
    ///
    /// Uses the `ids[]` filter on the crates index, which returns the same
    /// [`Crate`] summaries as a search but selected by exact name. This is the
    /// cheap way to resolve many `max_version` values at once: one rate-limited
    /// call instead of one [`Self::get_crate`] per name.
    ///
    /// `per_page` is sent explicitly because the index otherwise defaults to 10
    /// results and silently paginates the rest away. Names beyond
    /// [`Self::MAX_IDS_PER_LOOKUP`] are ignored, so callers that may exceed it
    /// must chunk; [`Self::crates_by_ids`] returns only what the server sent.
    ///
    /// Crates that do not exist are simply absent from the result rather than
    /// producing an error, so the caller must treat a missing name as
    /// unresolvable. A name that is not a valid crate name cannot exist, so it
    /// is left out of the request and is likewise absent from the result.
    pub async fn crates_by_ids(&self, names: &[String]) -> Result<Vec<Crate>, Error> {
        let capped = &names[..names.len().min(Self::MAX_IDS_PER_LOOKUP)];
        let valid: Vec<&String> = capped
            .iter()
            .filter(|name| super::validate::validate_crate_name(name).is_ok())
            .collect();
        if valid.is_empty() {
            return Ok(Vec::new());
        }
        let mut params: Vec<(String, String)> = Vec::with_capacity(valid.len() + 1);
        params.push(("per_page".into(), valid.len().to_string()));
        for name in valid {
            params.push(("ids[]".into(), name.clone()));
        }
        let page: CratesPage = self.get_json_query("/crates", &params).await?;
        Ok(page.crates)
    }

    /// Get download statistics for a crate (last 90 days, all versions).
    pub async fn crate_downloads(&self, name: &str) -> Result<CrateDownloads, Error> {
        let name = super::validate::validate_crate_name(name)?;
        self.get_json(&format!("/crates/{name}/downloads")).await
    }

    /// Get reverse dependencies (crates that depend on this crate).
    pub async fn crate_reverse_dependencies(
        &self,
        name: &str,
    ) -> Result<ReverseDependencies, Error> {
        let name = super::validate::validate_crate_name(name)?;
        let raw: ReverseDependenciesRaw = self
            .get_json(&format!("/crates/{name}/reverse_dependencies"))
            .await?;

        // Build a lookup from version ID to (crate_name, version_num)
        let version_map: HashMap<u64, (String, String)> = raw
            .versions
            .into_iter()
            .map(|v| (v.id, (v.krate, v.num)))
            .collect();

        // Join dependencies with their version info
        let dependencies = raw
            .dependencies
            .into_iter()
            .filter_map(|dep| {
                let version_id = dep.version_id;
                version_map
                    .get(&version_id)
                    .map(|(crate_name, num)| ReverseDependency {
                        crate_version: CrateVersion {
                            crate_name: crate_name.clone(),
                            num: num.clone(),
                        },
                        dependency: dep,
                    })
            })
            .collect();

        Ok(ReverseDependencies {
            dependencies,
            meta: raw.meta,
        })
    }

    // ── Authenticated endpoints ─────────────────────────────────────────

    /// Update crate settings (description, docs, homepage, repository).
    ///
    /// Requires authentication.
    pub async fn update_crate(
        &self,
        name: &str,
        settings: CrateSettings,
    ) -> Result<CrateResponse, Error> {
        let name = super::validate::validate_crate_name(name)?;
        let body = UpdateCrateRequest {
            crate_data: settings,
        };
        self.patch_json(&format!("/crates/{name}"), &body).await
    }

    /// Delete a crate (only if it has a single owner and no dependents).
    ///
    /// Requires authentication.
    pub async fn delete_crate(&self, name: &str) -> Result<(), Error> {
        let name = super::validate::validate_crate_name(name)?;
        self.delete_ok(&format!("/crates/{name}")).await
    }

    /// Follow a crate to receive notifications.
    ///
    /// Requires authentication.
    pub async fn follow_crate(&self, name: &str) -> Result<OkResponse, Error> {
        let name = super::validate::validate_crate_name(name)?;
        self.put_empty(&format!("/crates/{name}/follow")).await
    }

    /// Unfollow a crate.
    ///
    /// Requires authentication.
    pub async fn unfollow_crate(&self, name: &str) -> Result<OkResponse, Error> {
        let name = super::validate::validate_crate_name(name)?;
        self.delete_json(&format!("/crates/{name}/follow")).await
    }

    /// Check if the authenticated user follows a crate.
    ///
    /// Requires authentication.
    pub async fn is_following(&self, name: &str) -> Result<bool, Error> {
        let name = super::validate::validate_crate_name(name)?;
        let resp: FollowingResponse = self
            .get_json_auth(&format!("/crates/{name}/following"))
            .await?;
        Ok(resp.following)
    }
}
