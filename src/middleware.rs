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

use std::future::Future;
use std::pin::Pin;
use std::sync::atomic::{AtomicU64, Ordering};
use std::task::{Context, Poll};
use std::time::Duration;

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
