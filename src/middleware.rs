//! MCP-level middleware for the HTTP transport.
//!
//! The response cache and the layer that keeps it correct are built here
//! together, and the binary takes the pair from [`response_cache_stack`]
//! rather than assembling either in place. That is deliberate: a caller that
//! applied [`response_cache`] on its own would ship an unprotected cache,
//! which is the defect this module exists to prevent.
//!
//! `SharedCacheLayer` stores the service's whole `RouterResponse` and replays
//! it on a hit. A `RouterResponse` carries `id: RequestId`, the correlation id
//! of the request that produced it, so a hit answers the caller with the id of
//! whichever request first populated the entry. A client correlating replies
//! by id, as JSON-RPC requires, cannot match that reply to its request: it
//! sees a response for an id it never sent while its own request goes
//! unanswered (#199). The cache cannot know that one of the fields it stores
//! is a correlation id, so the repair belongs here.

use std::fmt;
use std::future::Future;
use std::net::IpAddr;
use std::pin::Pin;
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::task::{Context, Poll};
use std::time::Duration;

use axum::http::{HeaderMap, HeaderName};

use tower::layer::util::{Identity, Stack};
use tower::{Layer, Service, ServiceBuilder};
use tower_mcp::protocol::{CallToolParams, McpRequest};
use tower_mcp::router::{RouterRequest, RouterResponse};
use tower_resilience::cache::SharedCacheLayer;

/// The response cache layer on its own, without the correlation-id repair.
///
/// Only [`response_cache_stack`] and the test that pins the defect should use
/// this directly. Everything else wants the stack.
pub type ResponseCache = SharedCacheLayer<RouterRequest, String, RouterResponse>;

/// The cache and its repair as one layer, cache innermost.
pub type ResponseCacheStack = Stack<ResponseCache, Stack<RestoreRequestIdLayer, Identity>>;

/// Cache key for a router request.
///
/// Only tool calls are cached, keyed by tool name plus serialized arguments.
/// Every other method gets a process-unique counter -- NOT the client-supplied
/// request id, which a client may reuse and thereby collide on a stale entry
/// (see #132) -- so its key can never hit.
fn cache_key(req: &RouterRequest) -> String {
    match &req.inner {
        McpRequest::CallTool(CallToolParams {
            name, arguments, ..
        }) => {
            let args_str = serde_json::to_string(arguments).unwrap_or_default();
            format!("tool:{}:{}", name, args_str)
        }
        _ => {
            static NON_TOOL_NONCE: AtomicU64 = AtomicU64::new(0);
            format!("nocache:{}", NON_TOOL_NONCE.fetch_add(1, Ordering::Relaxed))
        }
    }
}

/// The shared response cache, with no correlation-id repair over it.
///
/// `SharedCacheLayer` shares one store across every `layer()` call, so all
/// HTTP sessions share the cache. Prefer [`response_cache_stack`]: a bare
/// cache replays stale request ids.
pub fn response_cache(max_size: usize, ttl: Duration) -> ResponseCache {
    SharedCacheLayer::builder()
        .max_size(max_size)
        .ttl(ttl)
        .key_extractor(cache_key)
        .on_hit(|| tracing::debug!("Cache hit"))
        .on_miss(|| tracing::debug!("Cache miss"))
        .build()
}

/// The response cache with [`RestoreRequestIdLayer`] over it.
///
/// This is what the HTTP transport applies. The repair sits outside the
/// cache so it sees both a freshly computed response and a replayed one.
pub fn response_cache_stack(max_size: usize, ttl: Duration) -> ResponseCacheStack {
    ServiceBuilder::new()
        .layer(RestoreRequestIdLayer)
        .layer(response_cache(max_size, ttl))
        .into_inner()
}

/// Layer that writes the caller's request id onto the response.
#[derive(Clone, Copy, Debug, Default)]
pub struct RestoreRequestIdLayer;

impl<S> Layer<S> for RestoreRequestIdLayer {
    type Service = RestoreRequestId<S>;

    fn layer(&self, inner: S) -> Self::Service {
        RestoreRequestId { inner }
    }
}

/// Service produced by [`RestoreRequestIdLayer`].
#[derive(Clone, Debug)]
pub struct RestoreRequestId<S> {
    inner: S,
}

impl<S> Service<RouterRequest> for RestoreRequestId<S>
where
    S: Service<RouterRequest, Response = RouterResponse>,
    S::Future: Send + 'static,
{
    type Response = RouterResponse;
    type Error = S::Error;
    type Future = Pin<Box<dyn Future<Output = Result<Self::Response, Self::Error>> + Send>>;

    fn poll_ready(&mut self, cx: &mut Context<'_>) -> Poll<Result<(), Self::Error>> {
        self.inner.poll_ready(cx)
    }

    fn call(&mut self, req: RouterRequest) -> Self::Future {
        let id = req.id.clone();
        let future = self.inner.call(req);
        Box::pin(async move {
            let mut response = future.await?;
            response.id = id;
            Ok(response)
        })
    }
}

/// The default header naming the originating client.
///
/// Fly Proxy sets `Fly-Client-IP` on every inbound request and a client
/// cannot forge it, which is what makes it safe to key a rate limit on.
/// `X-Forwarded-For` is deliberately NOT consulted: on a deployment that is
/// not behind a proxy which overwrites it, any caller could set it per
/// request and give itself an unlimited number of buckets.
pub const DEFAULT_CLIENT_IP_HEADER: &str = "fly-client-ip";

/// Key identifying who a request came from, for per-client throttling.
///
/// Bridged from the HTTP request's extensions into the MCP request's
/// extensions by `HttpTransport::bridge_extension`, because the MCP-level
/// middleware stack sees parsed MCP requests and never the HTTP headers.
#[derive(Clone, Debug, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub struct ClientKey(Arc<str>);

impl ClientKey {
    /// The key used when the client cannot be identified.
    ///
    /// Every unidentified request shares this one bucket. That is the
    /// deliberate choice: exempting them instead would make "send no
    /// identifying header" a way to opt out of the limit. On Fly the header
    /// is set by the proxy, so a real client cannot reach this case.
    pub const UNKNOWN: &'static str = "unknown";

    pub fn new(key: impl AsRef<str>) -> Self {
        Self(Arc::from(key.as_ref()))
    }

    pub fn as_str(&self) -> &str {
        &self.0
    }

    /// Whether this key stands for a client we could not identify.
    pub fn is_unknown(&self) -> bool {
        &*self.0 == Self::UNKNOWN
    }
}

impl fmt::Display for ClientKey {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}

/// Derive the [`ClientKey`] for one request.
///
/// `header` is the operator-configured header naming the client (see
/// [`DEFAULT_CLIENT_IP_HEADER`]); `None` skips the header entirely and keys
/// on the peer address alone. `peer` is the TCP peer address, used when the
/// header is absent or unusable. Falls back to [`ClientKey::UNKNOWN`].
///
/// A header value that is empty or not valid UTF-8 is treated as absent
/// rather than as a key of its own, so a client cannot claim an empty
/// bucket distinct from everyone else's.
pub fn client_key(
    headers: &HeaderMap,
    header: Option<&HeaderName>,
    peer: Option<IpAddr>,
) -> ClientKey {
    let from_header = header
        .and_then(|name| headers.get(name))
        .and_then(|value| value.to_str().ok())
        .map(str::trim)
        .filter(|value| !value.is_empty());

    match from_header {
        Some(value) => ClientKey::new(value),
        None => match peer {
            Some(addr) => ClientKey::new(addr.to_string()),
            None => ClientKey::new(ClientKey::UNKNOWN),
        },
    }
}

#[cfg(test)]
mod tests {
    use std::convert::Infallible;
    use std::sync::Arc;
    use std::sync::atomic::AtomicUsize;

    use serde_json::json;
    use tower::{ServiceExt, service_fn};
    use tower_mcp::protocol::{CallToolResult, ListToolsParams, McpResponse, RequestId};

    use super::*;

    fn call_tool_request(id: RequestId, query: &str) -> RouterRequest {
        let params: CallToolParams = serde_json::from_value(json!({
            "name": "search_crates",
            "arguments": { "query": query },
        }))
        .expect("call tool params");
        RouterRequest::new(id, McpRequest::CallTool(params))
    }

    fn call_tool_response(id: RequestId) -> RouterResponse {
        let result: CallToolResult = serde_json::from_value(json!({
            "content": [{ "type": "text", "text": "ok" }],
        }))
        .expect("call tool result");
        RouterResponse {
            id,
            inner: Ok(McpResponse::CallTool(result)),
        }
    }

    #[tokio::test]
    async fn the_response_carries_the_caller_s_id_even_when_the_inner_service_answers_another() {
        let mut service = RestoreRequestIdLayer.layer(service_fn(|_req: RouterRequest| async {
            // Stands in for a cache hit primed by an earlier request.
            Ok::<_, Infallible>(call_tool_response(RequestId::Number(1)))
        }));

        let response = service
            .ready()
            .await
            .expect("ready")
            .call(call_tool_request(RequestId::Number(99), "tower-mcp"))
            .await
            .expect("response");

        assert_eq!(response.id, RequestId::Number(99));
    }

    /// Three callers ask for the same tool with the same arguments under three
    /// different ids. Each has to get its own id back, and the inner service
    /// has to run once, so this pins the cache hit as well as the repair.
    #[tokio::test]
    async fn cached_replies_carry_each_caller_s_own_id() {
        let calls = Arc::new(AtomicUsize::new(0));
        let inner_calls = Arc::clone(&calls);

        let mut service = response_cache_stack(16, Duration::from_secs(300)).layer(service_fn(
            move |req: RouterRequest| {
                let calls = Arc::clone(&inner_calls);
                async move {
                    calls.fetch_add(1, Ordering::Relaxed);
                    Ok::<_, Infallible>(call_tool_response(req.id))
                }
            },
        ));

        for id in [
            RequestId::Number(1),
            RequestId::Number(99),
            RequestId::String("abc".to_string()),
        ] {
            let response = service
                .ready()
                .await
                .expect("ready")
                .call(call_tool_request(id.clone(), "tower-mcp"))
                .await
                .expect("response");
            assert_eq!(response.id, id, "reply must answer the id it was asked by");
        }

        assert_eq!(
            calls.load(Ordering::Relaxed),
            1,
            "the last two calls must be served from the cache"
        );
    }

    #[test]
    fn tool_calls_key_on_name_and_arguments_while_other_methods_never_hit() {
        let a = cache_key(&call_tool_request(RequestId::Number(1), "tower-mcp"));
        let b = cache_key(&call_tool_request(RequestId::Number(99), "tower-mcp"));
        let c = cache_key(&call_tool_request(RequestId::Number(1), "serde"));
        assert_eq!(a, b, "the id must not be part of the key");
        assert_ne!(a, c, "different arguments must not share an entry");

        let list_params: ListToolsParams = serde_json::from_value(json!({})).expect("list params");
        let list = RouterRequest::new(RequestId::Number(1), McpRequest::ListTools(list_params));
        assert_ne!(
            cache_key(&list),
            cache_key(&list),
            "non-tool methods must never hit"
        );
    }
}

#[cfg(test)]
mod client_key_tests {
    use super::*;

    fn header_name() -> HeaderName {
        HeaderName::from_static(DEFAULT_CLIENT_IP_HEADER)
    }

    fn headers(pairs: &[(&'static str, &str)]) -> HeaderMap {
        let mut map = HeaderMap::new();
        for (name, value) in pairs {
            map.insert(
                HeaderName::from_static(name),
                value.parse().expect("header value"),
            );
        }
        map
    }

    #[test]
    fn the_configured_header_wins_over_the_peer_address() {
        let key = client_key(
            &headers(&[("fly-client-ip", "203.0.113.7")]),
            Some(&header_name()),
            Some("198.51.100.1".parse().expect("peer")),
        );
        assert_eq!(key.as_str(), "203.0.113.7");
    }

    #[test]
    fn the_peer_address_is_used_when_the_header_is_absent() {
        let key = client_key(
            &HeaderMap::new(),
            Some(&header_name()),
            Some("198.51.100.1".parse().expect("peer")),
        );
        assert_eq!(key.as_str(), "198.51.100.1");
    }

    /// `X-Forwarded-For` is client-settable on a deployment that is not
    /// behind a proxy which overwrites it. Keying on it would let any caller
    /// mint an unlimited number of buckets, so it is only ever read when the
    /// operator names it explicitly.
    #[test]
    fn x_forwarded_for_is_ignored_unless_the_operator_configures_it() {
        let headers = headers(&[("x-forwarded-for", "203.0.113.7")]);
        let peer: IpAddr = "198.51.100.1".parse().expect("peer");

        let default = client_key(&headers, Some(&header_name()), Some(peer));
        assert_eq!(
            default.as_str(),
            "198.51.100.1",
            "the default configuration must not trust x-forwarded-for"
        );

        let configured = client_key(
            &headers,
            Some(&HeaderName::from_static("x-forwarded-for")),
            Some(peer),
        );
        assert_eq!(
            configured.as_str(),
            "203.0.113.7",
            "an operator who names the header gets it"
        );
    }

    /// An empty or blank header value must not become a bucket of its own:
    /// that would be a one-request opt-out from everyone else's bucket.
    #[test]
    fn a_blank_header_value_falls_through_to_the_peer_address() {
        for blank in ["", "   "] {
            let key = client_key(
                &headers(&[("fly-client-ip", blank)]),
                Some(&header_name()),
                Some("198.51.100.1".parse().expect("peer")),
            );
            assert_eq!(
                key.as_str(),
                "198.51.100.1",
                "a blank value must be treated as absent, not as a key"
            );
        }
    }

    #[test]
    fn no_header_and_no_peer_is_the_shared_unknown_bucket() {
        let key = client_key(&HeaderMap::new(), Some(&header_name()), None);
        assert_eq!(key.as_str(), ClientKey::UNKNOWN);
        assert!(key.is_unknown());
    }

    #[test]
    fn passing_no_header_name_keys_on_the_peer_address_alone() {
        let key = client_key(
            &headers(&[("fly-client-ip", "203.0.113.7")]),
            None,
            Some("198.51.100.1".parse().expect("peer")),
        );
        assert_eq!(key.as_str(), "198.51.100.1");
    }
}
