//! Changelog fetching from GitHub repositories.

use std::collections::HashMap;
use std::sync::{Mutex, PoisonError};
use std::time::{Duration, Instant};

use super::{CratesIoClient, Error, MAX_TEXT_RESPONSE_BYTES};

/// The result of a changelog fetch attempt.
pub enum ChangelogResult {
    /// Changelog content found. `filename` is the matched path relative to the
    /// repository root, so a workspace crate reports `tokio/CHANGELOG.md`
    /// rather than a bare `CHANGELOG.md`.
    Found { filename: String, content: String },
    /// The crate has no repository URL set.
    NoRepository,
    /// The repository is not hosted on GitHub.
    NotGitHub { url: String },
    /// Repository is on GitHub but no changelog file was found.
    NotFound,
}

/// How long a resolved changelog location is remembered.
///
/// A changelog is added or renamed rarely, and being wrong costs one wasted
/// request followed by a fresh probe, so this is generous.
pub const DEFAULT_PROBE_TTL: Duration = Duration::from_secs(3600);

/// Hard cap on remembered crates, so a flood of distinct lookups cannot grow
/// the map without bound.
const PROBE_MAX_ENTRIES: usize = 1024;

/// What a probe found: the matched path, or `None` for a repository with no
/// changelog under any candidate name.
#[derive(Clone, Debug)]
struct Probe {
    path: Option<String>,
    at: Instant,
}

/// Remembered probe results, keyed by `(owner, repo, crate name)`.
///
/// The crate name has to be part of the key. The candidate paths include
/// `<crate name>/CHANGELOG.md`, so two crates in one workspace resolve
/// differently: `tokio` and `tokio-util` both live in `tokio-rs/tokio` and
/// find `tokio/CHANGELOG.md` and `tokio-util/CHANGELOG.md`. Keying on
/// `(owner, repo)` alone would serve one crate's changelog as the other's,
/// and would also turn one crate's miss into a miss for every crate in the
/// repository.
#[derive(Debug, Default)]
pub struct ChangelogProbes(Mutex<HashMap<(String, String, String), Probe>>);

impl ChangelogProbes {
    /// What was remembered for this crate, if anything is still fresh.
    ///
    /// The outer `Option` is "we have an answer"; the inner one is the
    /// answer, where `None` means the repository has no changelog.
    fn get(&self, key: &(String, String, String), ttl: Duration) -> Option<Option<String>> {
        if ttl.is_zero() {
            return None;
        }
        let mut entries = self.lock();
        let probe = entries.get(key)?;
        if probe.at.elapsed() >= ttl {
            entries.remove(key);
            return None;
        }
        Some(probe.path.clone())
    }

    /// Remember what a probe found, evicting stale entries if the map is
    /// full.
    fn insert(&self, key: (String, String, String), path: Option<String>, ttl: Duration) {
        if ttl.is_zero() {
            return;
        }
        let mut entries = self.lock();
        if entries.len() >= PROBE_MAX_ENTRIES && !entries.contains_key(&key) {
            entries.retain(|_, probe| probe.at.elapsed() < ttl);
            if entries.len() >= PROBE_MAX_ENTRIES {
                // Still full of fresh entries, so drop the oldest.
                if let Some(oldest) = entries
                    .iter()
                    .min_by_key(|(_, probe)| probe.at)
                    .map(|(k, _)| k.clone())
                {
                    entries.remove(&oldest);
                }
            }
        }
        entries.insert(
            key,
            Probe {
                path,
                at: Instant::now(),
            },
        );
    }

    /// Take the lock, recovering from a poisoned one. This is a cache: a
    /// thread that panicked mid-update leaves at most one stale entry,
    /// whereas refusing the lock would fail every changelog lookup for the
    /// life of the process.
    fn lock(&self) -> std::sync::MutexGuard<'_, HashMap<(String, String, String), Probe>> {
        self.0.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// How many crates are currently remembered. Tests only.
    #[cfg(test)]
    fn len(&self) -> usize {
        self.lock().len()
    }
}

/// Common changelog filenames to try, in order of preference.
const CHANGELOG_FILENAMES: &[&str] = &[
    "CHANGELOG.md",
    "CHANGES.md",
    "HISTORY.md",
    "RELEASES.md",
    "changelog.md",
    "changes.md",
    "history.md",
    "releases.md",
];

impl CratesIoClient {
    /// Fetch changelog content for a crate from its GitHub repository.
    ///
    /// Looks up the crate's repository URL, and if it points to GitHub, tries
    /// common changelog filenames via the raw.githubusercontent.com CDN, first
    /// at the repository root and then under the crate's own directory, which
    /// is where most Cargo workspaces keep them.
    /// Returns a [`ChangelogResult`] describing what was found (or why nothing
    /// could be fetched).
    pub async fn fetch_changelog(&self, name: &str) -> Result<ChangelogResult, Error> {
        let crate_resp = self.get_crate(name).await?;
        let repo_url = match crate_resp.crate_data.repository {
            Some(url) if !url.is_empty() => url,
            _ => return Ok(ChangelogResult::NoRepository),
        };

        // Parse owner/repo from a GitHub URL.
        // Accepts https://github.com/owner/repo (with or without trailing slash / .git)
        let (owner, repo) = match parse_github_repo(&repo_url) {
            Some(pair) => pair,
            None => return Ok(ChangelogResult::NotGitHub { url: repo_url }),
        };

        // Candidate directories, in order. Root first, so a crate whose
        // changelog is already at the root costs no extra requests.
        //
        // The crate-named directory is the only fallback with evidence behind
        // it. A survey of 20 popular crates found 11 changelogs at the root, 5
        // under `<crate-name>/` (tokio, tracing, tower, tokio-util,
        // tracing-subscriber) and none under `crates/<crate-name>/`; the four
        // with no changelog anywhere were checked against all filenames under
        // all three prefixes. See #175.
        let prefixes = [String::new(), format!("{name}/")];

        // A crate with no changelog costs one request per filename per
        // prefix, 16 in all, each paced by github_throttle, and it pays that
        // on every call. Remembering where the file was (or that there was
        // none) turns the repeat cost into one request or zero. See #207.
        let key = (owner.clone(), repo.clone(), name.to_string());
        if let Some(remembered) = self.changelog_probes.get(&key, self.changelog_probe_ttl) {
            match remembered {
                None => return Ok(ChangelogResult::NotFound),
                Some(path) => {
                    if let Some(content) = self.try_changelog(&owner, &repo, &path).await? {
                        return Ok(ChangelogResult::Found {
                            filename: path,
                            content,
                        });
                    }
                    // The file was renamed or removed. Fall through to a
                    // full probe, which replaces what we remembered.
                }
            }
        }

        for prefix in &prefixes {
            for filename in CHANGELOG_FILENAMES {
                let path = format!("{prefix}{filename}");
                if let Some(content) = self.try_changelog(&owner, &repo, &path).await? {
                    self.changelog_probes
                        .insert(key, Some(path.clone()), self.changelog_probe_ttl);
                    return Ok(ChangelogResult::Found {
                        // The matched path, so the caller can tell
                        // `CHANGELOG.md` from `tokio/CHANGELOG.md`.
                        filename: path,
                        content,
                    });
                }
            }
        }

        self.changelog_probes
            .insert(key, None, self.changelog_probe_ttl);
        Ok(ChangelogResult::NotFound)
    }

    /// Fetch one candidate path, returning `None` if it is not there.
    async fn try_changelog(
        &self,
        owner: &str,
        repo: &str,
        path: &str,
    ) -> Result<Option<String>, Error> {
        let url = format!(
            "{}/{}/{}/HEAD/{}",
            self.github_raw_base_url, owner, repo, path
        );
        self.github_throttle.wait().await;
        let resp = self.http.get(&url).send().await?;
        if resp.status().is_success() {
            Ok(Some(read_changelog(resp, path).await?))
        } else {
            Ok(None)
        }
    }
}

/// Read a changelog body, bounded to [`MAX_TEXT_RESPONSE_BYTES`].
///
/// The file comes from whatever repository the crate's metadata names, so its
/// size is not ours to trust.
async fn read_changelog(resp: reqwest::Response, path: &str) -> Result<String, Error> {
    let too_large = |size| Error::ResponseTooLarge {
        path: path.to_string(),
        size,
        limit: MAX_TEXT_RESPONSE_BYTES,
    };
    if let Some(len) = resp.content_length()
        && len > MAX_TEXT_RESPONSE_BYTES
    {
        return Err(too_large(len));
    }
    let (bytes, truncated) = super::read_prefix(resp, MAX_TEXT_RESPONSE_BYTES as usize).await?;
    if truncated {
        return Err(too_large(bytes.len() as u64 + 1));
    }
    Ok(String::from_utf8_lossy(&bytes).into_owned())
}

/// Extract `(owner, repo)` from a GitHub URL, or return `None` if it is not
/// a recognisable GitHub URL.
fn parse_github_repo(url: &str) -> Option<(String, String)> {
    // Strip common prefixes
    let rest = url
        .trim_end_matches('/')
        .trim_end_matches(".git")
        .strip_prefix("https://github.com/")
        .or_else(|| url.strip_prefix("http://github.com/"))?;

    let mut parts = rest.splitn(3, '/');
    let owner = parts.next()?.to_string();
    let repo = parts.next()?.to_string();

    if owner.is_empty() || repo.is_empty() {
        return None;
    }

    Some((owner, repo))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::client::CratesIoClient;
    use std::time::Duration;
    use wiremock::matchers::{method, path};
    use wiremock::{Mock, MockServer, ResponseTemplate};

    fn crate_json(name: &str, repository: Option<&str>) -> serde_json::Value {
        let mut c = serde_json::json!({
            "name": name,
            "max_version": "1.0.0",
            "created_at": "2024-01-01T00:00:00Z",
            "updated_at": "2024-01-01T00:00:00Z",
        });
        if let Some(r) = repository {
            c["repository"] = serde_json::json!(r);
        }
        serde_json::json!({ "crate": c, "versions": [] })
    }

    #[tokio::test]
    async fn fetch_changelog_found() {
        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/crates/mycrate"))
            .respond_with(
                ResponseTemplate::new(200)
                    .set_body_json(crate_json("mycrate", Some("https://github.com/owner/repo"))),
            )
            .mount(&server)
            .await;
        // First filename tried (CHANGELOG.md) resolves on the raw host.
        Mock::given(method("GET"))
            .and(path("/owner/repo/HEAD/CHANGELOG.md"))
            .respond_with(
                ResponseTemplate::new(200).set_body_string("# Changelog\n\n## 1.0.0\n- initial"),
            )
            .mount(&server)
            .await;

        let client = CratesIoClient::with_base_url(
            "test",
            Duration::from_millis(0),
            Duration::from_secs(5),
            &server.uri(),
        )
        .unwrap()
        .with_github_raw_url(&server.uri());
        match client.fetch_changelog("mycrate").await.unwrap() {
            ChangelogResult::Found { filename, content } => {
                assert_eq!(filename, "CHANGELOG.md");
                assert!(content.contains("# Changelog"));
            }
            _ => panic!("expected ChangelogResult::Found"),
        }
    }

    /// The #175 case: a workspace crate whose changelog lives under its own
    /// directory. Unmounted paths 404 in wiremock, so the root candidates all
    /// miss and the fallback has to find it.
    #[tokio::test]
    async fn fetch_changelog_found_in_crate_subdirectory() {
        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/crates/mycrate"))
            .respond_with(
                ResponseTemplate::new(200)
                    .set_body_json(crate_json("mycrate", Some("https://github.com/owner/repo"))),
            )
            .mount(&server)
            .await;
        Mock::given(method("GET"))
            .and(path("/owner/repo/HEAD/mycrate/CHANGELOG.md"))
            .respond_with(ResponseTemplate::new(200).set_body_string("# Sub\n\n## 2.0.0\n- sub"))
            .mount(&server)
            .await;

        let client = CratesIoClient::with_base_url(
            "test",
            Duration::from_millis(0),
            Duration::from_secs(5),
            &server.uri(),
        )
        .unwrap()
        .with_github_raw_url(&server.uri());
        match client.fetch_changelog("mycrate").await.unwrap() {
            ChangelogResult::Found { filename, content } => {
                // The matched path, not the bare filename: that is what tells
                // the caller where it came from.
                assert_eq!(filename, "mycrate/CHANGELOG.md");
                assert!(content.contains("# Sub"));
            }
            _ => panic!("expected ChangelogResult::Found"),
        }
    }

    /// Root must win when both exist, so crates that already worked keep their
    /// current answer and pay nothing extra.
    #[tokio::test]
    async fn fetch_changelog_prefers_root_over_subdirectory() {
        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/crates/mycrate"))
            .respond_with(
                ResponseTemplate::new(200)
                    .set_body_json(crate_json("mycrate", Some("https://github.com/owner/repo"))),
            )
            .mount(&server)
            .await;
        Mock::given(method("GET"))
            .and(path("/owner/repo/HEAD/CHANGELOG.md"))
            .respond_with(ResponseTemplate::new(200).set_body_string("# Root"))
            .mount(&server)
            .await;
        Mock::given(method("GET"))
            .and(path("/owner/repo/HEAD/mycrate/CHANGELOG.md"))
            .respond_with(ResponseTemplate::new(200).set_body_string("# Sub"))
            .mount(&server)
            .await;

        let client = CratesIoClient::with_base_url(
            "test",
            Duration::from_millis(0),
            Duration::from_secs(5),
            &server.uri(),
        )
        .unwrap()
        .with_github_raw_url(&server.uri());
        match client.fetch_changelog("mycrate").await.unwrap() {
            ChangelogResult::Found { filename, content } => {
                assert_eq!(filename, "CHANGELOG.md");
                assert!(content.contains("# Root"));
            }
            _ => panic!("expected Found"),
        }
    }

    /// `serde` in miniature: a GitHub repository with no changelog file under
    /// either prefix must still report NotFound rather than inventing one.
    #[tokio::test]
    async fn fetch_changelog_not_found_under_either_prefix() {
        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/crates/mycrate"))
            .respond_with(
                ResponseTemplate::new(200)
                    .set_body_json(crate_json("mycrate", Some("https://github.com/owner/repo"))),
            )
            .mount(&server)
            .await;

        let client = CratesIoClient::with_base_url(
            "test",
            Duration::from_millis(0),
            Duration::from_secs(5),
            &server.uri(),
        )
        .unwrap()
        .with_github_raw_url(&server.uri());
        assert!(matches!(
            client.fetch_changelog("mycrate").await.unwrap(),
            ChangelogResult::NotFound
        ));
    }

    #[tokio::test]
    async fn fetch_changelog_no_repository() {
        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/crates/norepo"))
            .respond_with(ResponseTemplate::new(200).set_body_json(crate_json("norepo", None)))
            .mount(&server)
            .await;

        let client = CratesIoClient::with_base_url(
            "test",
            Duration::from_millis(0),
            Duration::from_secs(5),
            &server.uri(),
        )
        .unwrap();
        assert!(matches!(
            client.fetch_changelog("norepo").await.unwrap(),
            ChangelogResult::NoRepository
        ));
    }

    #[test]
    fn parse_github_repo_standard() {
        let (owner, repo) = parse_github_repo("https://github.com/serde-rs/serde").unwrap();
        assert_eq!(owner, "serde-rs");
        assert_eq!(repo, "serde");
    }

    #[test]
    fn parse_github_repo_trailing_slash() {
        let (owner, repo) = parse_github_repo("https://github.com/tokio-rs/tokio/").unwrap();
        assert_eq!(owner, "tokio-rs");
        assert_eq!(repo, "tokio");
    }

    #[test]
    fn parse_github_repo_git_suffix() {
        let (owner, repo) = parse_github_repo("https://github.com/dtolnay/anyhow.git").unwrap();
        assert_eq!(owner, "dtolnay");
        assert_eq!(repo, "anyhow");
    }

    #[test]
    fn parse_github_repo_with_subpath() {
        // URLs with extra path components (monorepos) — still extract owner/repo
        let (owner, repo) =
            parse_github_repo("https://github.com/rust-lang/rust/tree/master/library/std").unwrap();
        assert_eq!(owner, "rust-lang");
        assert_eq!(repo, "rust");
    }

    #[test]
    fn parse_github_repo_non_github() {
        assert!(parse_github_repo("https://gitlab.com/owner/repo").is_none());
        assert!(parse_github_repo("https://bitbucket.org/owner/repo").is_none());
        assert!(parse_github_repo("").is_none());
    }

    #[test]
    fn parse_github_repo_incomplete() {
        assert!(parse_github_repo("https://github.com/").is_none());
        assert!(parse_github_repo("https://github.com/owner").is_none());
    }

    #[tokio::test]
    async fn fetch_changelog_rejects_an_oversized_file() {
        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/crates/mycrate"))
            .respond_with(
                ResponseTemplate::new(200)
                    .set_body_json(crate_json("mycrate", Some("https://github.com/owner/repo"))),
            )
            .mount(&server)
            .await;
        Mock::given(method("GET"))
            .and(path("/owner/repo/HEAD/CHANGELOG.md"))
            .respond_with(
                ResponseTemplate::new(200)
                    .set_body_string("x".repeat(MAX_TEXT_RESPONSE_BYTES as usize + 1)),
            )
            .mount(&server)
            .await;

        let client = CratesIoClient::with_base_url(
            "test",
            Duration::from_millis(0),
            Duration::from_secs(5),
            &server.uri(),
        )
        .unwrap()
        .with_github_raw_url(&server.uri());
        match client.fetch_changelog("mycrate").await {
            Err(Error::ResponseTooLarge { path, limit, .. }) => {
                assert_eq!(path, "CHANGELOG.md");
                assert_eq!(limit, MAX_TEXT_RESPONSE_BYTES);
            }
            Err(other) => panic!("expected ResponseTooLarge, got {other:?}"),
            Ok(_) => panic!("expected ResponseTooLarge, got Ok"),
        }
    }

    #[tokio::test]
    async fn github_requests_are_paced_by_their_own_interval() {
        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/crates/mycrate"))
            .respond_with(
                ResponseTemplate::new(200)
                    .set_body_json(crate_json("mycrate", Some("https://github.com/owner/repo"))),
            )
            .mount(&server)
            .await;

        let interval = Duration::from_millis(20);
        let client = CratesIoClient::with_base_url(
            "test",
            Duration::from_millis(0),
            Duration::from_secs(5),
            &server.uri(),
        )
        .unwrap()
        .with_github_raw_url(&server.uri())
        .with_github_min_interval(interval);

        let start = std::time::Instant::now();
        client.fetch_changelog("mycrate").await.unwrap();
        // One crates.io request, then every filename under both prefixes.
        let github_requests = server.received_requests().await.unwrap().len() - 1;
        assert!(github_requests > 1);
        assert!(start.elapsed() >= interval * (github_requests as u32 - 1));
    }

    // ── Probe memory (#207) ────────────────────────────────────────────

    fn probe_client(server: &MockServer) -> CratesIoClient {
        CratesIoClient::with_base_url(
            "test",
            Duration::from_millis(0),
            Duration::from_secs(5),
            &server.uri(),
        )
        .unwrap()
        .with_github_raw_url(&server.uri())
    }

    /// Requests that went to the raw-GitHub host, which is the cost #207 is
    /// about. The crates.io lookup shares this mock server, so it has to be
    /// filtered out.
    async fn github_requests(server: &MockServer) -> usize {
        server
            .received_requests()
            .await
            .unwrap_or_default()
            .iter()
            .filter(|r| r.url.path().starts_with("/owner/repo/HEAD/"))
            .count()
    }

    async fn mount_crate(server: &MockServer, name: &str) {
        Mock::given(method("GET"))
            .and(path(format!("/crates/{name}")))
            .respond_with(
                ResponseTemplate::new(200)
                    .set_body_json(crate_json(name, Some("https://github.com/owner/repo"))),
            )
            .mount(server)
            .await;
    }

    /// The case in the issue: a crate with no changelog cost 16 requests on
    /// every call, because nothing remembered the miss.
    #[tokio::test]
    async fn a_remembered_miss_costs_no_github_requests() {
        let server = MockServer::start().await;
        mount_crate(&server, "mycrate").await;
        let client = probe_client(&server);

        assert!(matches!(
            client.fetch_changelog("mycrate").await.unwrap(),
            ChangelogResult::NotFound
        ));
        let after_first = github_requests(&server).await;
        assert_eq!(
            after_first, 16,
            "8 filenames under 2 prefixes, which is the cost being removed"
        );

        assert!(matches!(
            client.fetch_changelog("mycrate").await.unwrap(),
            ChangelogResult::NotFound
        ));
        assert_eq!(
            github_requests(&server).await,
            after_first,
            "a remembered miss must not probe again"
        );
    }

    /// A hit under the crate subdirectory costs 9 requests cold and 1 warm.
    #[tokio::test]
    async fn a_remembered_hit_costs_one_github_request() {
        let server = MockServer::start().await;
        mount_crate(&server, "mycrate").await;
        Mock::given(method("GET"))
            .and(path("/owner/repo/HEAD/mycrate/CHANGELOG.md"))
            .respond_with(ResponseTemplate::new(200).set_body_string("# Sub"))
            .mount(&server)
            .await;
        let client = probe_client(&server);

        client.fetch_changelog("mycrate").await.unwrap();
        assert_eq!(
            github_requests(&server).await,
            9,
            "8 root misses then the subdirectory hit"
        );

        match client.fetch_changelog("mycrate").await.unwrap() {
            ChangelogResult::Found { filename, content } => {
                assert_eq!(filename, "mycrate/CHANGELOG.md");
                assert!(content.contains("# Sub"));
            }
            other => panic!("expected Found, got {}", result_name(&other)),
        }
        assert_eq!(
            github_requests(&server).await,
            10,
            "the remembered path is fetched directly, so one request"
        );
    }

    /// A changelog that was renamed or removed must not become a permanent
    /// wrong answer: the direct fetch 404s and a full probe follows.
    #[tokio::test]
    async fn a_remembered_path_that_disappeared_triggers_a_fresh_probe() {
        let server = MockServer::start().await;
        mount_crate(&server, "mycrate").await;
        Mock::given(method("GET"))
            .and(path("/owner/repo/HEAD/CHANGELOG.md"))
            .respond_with(ResponseTemplate::new(200).set_body_string("# Root"))
            .up_to_n_times(1)
            .mount(&server)
            .await;
        let client = probe_client(&server);

        assert!(matches!(
            client.fetch_changelog("mycrate").await.unwrap(),
            ChangelogResult::Found { .. }
        ));

        // Now the file is gone. The remembered path is tried once, misses,
        // and the full probe runs: 1 + 16 more requests.
        assert!(matches!(
            client.fetch_changelog("mycrate").await.unwrap(),
            ChangelogResult::NotFound
        ));
        assert_eq!(github_requests(&server).await, 1 + 1 + 16);

        // And the miss is what is remembered now.
        assert!(matches!(
            client.fetch_changelog("mycrate").await.unwrap(),
            ChangelogResult::NotFound
        ));
        assert_eq!(github_requests(&server).await, 18);
    }

    /// Two crates in one workspace resolve to different paths, so the crate
    /// name has to be part of the key. Keying on `(owner, repo)` alone would
    /// serve one crate's changelog as the other's.
    #[tokio::test]
    async fn two_crates_in_one_repository_are_remembered_separately() {
        let server = MockServer::start().await;
        mount_crate(&server, "first").await;
        mount_crate(&server, "second").await;
        for name in ["first", "second"] {
            Mock::given(method("GET"))
                .and(path(format!("/owner/repo/HEAD/{name}/CHANGELOG.md")))
                .respond_with(ResponseTemplate::new(200).set_body_string(format!("# {name}")))
                .mount(&server)
                .await;
        }
        let client = probe_client(&server);

        for name in ["first", "second", "first", "second"] {
            match client.fetch_changelog(name).await.unwrap() {
                ChangelogResult::Found { filename, content } => {
                    assert_eq!(filename, format!("{name}/CHANGELOG.md"));
                    assert!(content.contains(name));
                }
                other => panic!("expected Found for {name}, got {}", result_name(&other)),
            }
        }
        assert_eq!(client.changelog_probes.len(), 2);
    }

    /// A zero TTL turns the memory off, so the old behaviour is still
    /// reachable and the tests above cannot be passing by accident.
    #[tokio::test]
    async fn a_zero_ttl_remembers_nothing() {
        let server = MockServer::start().await;
        mount_crate(&server, "mycrate").await;
        let client = probe_client(&server).with_changelog_probe_ttl(Duration::ZERO);

        client.fetch_changelog("mycrate").await.unwrap();
        client.fetch_changelog("mycrate").await.unwrap();

        assert_eq!(
            github_requests(&server).await,
            32,
            "with no memory, both calls pay the full 16"
        );
        assert_eq!(client.changelog_probes.len(), 0);
    }

    /// An expired entry is dropped rather than served.
    #[tokio::test]
    async fn an_expired_entry_is_not_served() {
        let server = MockServer::start().await;
        mount_crate(&server, "mycrate").await;
        let client = probe_client(&server).with_changelog_probe_ttl(Duration::from_millis(50));

        client.fetch_changelog("mycrate").await.unwrap();
        assert_eq!(github_requests(&server).await, 16);

        tokio::time::sleep(Duration::from_millis(80)).await;

        client.fetch_changelog("mycrate").await.unwrap();
        assert_eq!(
            github_requests(&server).await,
            32,
            "a stale entry must be re-probed"
        );
    }

    /// The map is bounded, so a flood of distinct crates cannot grow it
    /// without end. Driven directly: reaching the cap through
    /// `fetch_changelog` would cost over 16,000 requests.
    #[test]
    fn the_probe_map_is_bounded() {
        let probes = ChangelogProbes::default();
        let ttl = Duration::from_secs(3600);

        for i in 0..PROBE_MAX_ENTRIES + 500 {
            probes.insert(
                ("owner".into(), "repo".into(), format!("crate{i}")),
                None,
                ttl,
            );
        }

        assert_eq!(probes.len(), PROBE_MAX_ENTRIES);
    }

    /// Re-remembering a crate already in the map must not evict anything.
    #[test]
    fn refreshing_a_known_crate_evicts_nothing() {
        let probes = ChangelogProbes::default();
        let ttl = Duration::from_secs(3600);
        for i in 0..PROBE_MAX_ENTRIES {
            probes.insert(
                ("owner".into(), "repo".into(), format!("crate{i}")),
                None,
                ttl,
            );
        }

        let key = (
            "owner".to_string(),
            "repo".to_string(),
            "crate0".to_string(),
        );
        probes.insert(key.clone(), Some("CHANGELOG.md".into()), ttl);

        assert_eq!(probes.len(), PROBE_MAX_ENTRIES);
        assert_eq!(
            probes.get(&key, ttl),
            Some(Some("CHANGELOG.md".to_string()))
        );
    }

    /// Names a result for an assertion message.
    fn result_name(result: &ChangelogResult) -> &'static str {
        match result {
            ChangelogResult::Found { .. } => "Found",
            ChangelogResult::NoRepository => "NoRepository",
            ChangelogResult::NotGitHub { .. } => "NotGitHub",
            ChangelogResult::NotFound => "NotFound",
        }
    }
}
