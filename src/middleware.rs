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

use std::collections::HashMap;
use std::fmt;
use std::future::Future;
use std::net::{IpAddr, Ipv6Addr, SocketAddr};
use std::pin::Pin;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::task::{Context, Poll};
use std::time::{Duration, Instant};

use axum::http::{HeaderMap, HeaderName};

use tower::layer::util::{Identity, Stack};
use tower::{Layer, Service, ServiceBuilder};
use tower_mcp::error::JsonRpcError;
use tower_mcp::protocol::{CallToolParams, McpRequest};
use tower_mcp::router::{RouterRequest, RouterResponse};
use tower_resilience::bulkhead::BulkheadLayer;
use tower_resilience::cache::SharedCacheLayer;
use tower_resilience::ratelimiter::RateLimiterLayer;

/// The response cache layer on its own, without the correlation-id repair.
///
/// Only [`response_cache_stack`] and the test that pins the defect should use
/// this directly. Everything else wants the stack.
pub type ResponseCache = SharedCacheLayer<RouterRequest, String, RouterResponse>;

/// The cache and its repair as one layer, cache innermost.
pub type ResponseCacheStack = Stack<ResponseCache, Stack<RestoreRequestIdLayer, Identity>>;

/// The two across-all-clients limits as one layer, rate limit outermost.
pub type GlobalLimitStack = Stack<BulkheadLayer, Stack<RateLimiterLayer, Identity>>;

/// How long a request waits for global budget before being refused.
///
/// Matches the per-client wait, so a burst meets one queue rather than two
/// with different patience.
pub const GLOBAL_MAX_WAIT: Duration = Duration::from_millis(500);

/// The global rate limit and concurrency cap, over state shared by every
/// request.
///
/// Both are built with `build_with_handle`, never `build`. That is the only
/// constructor that stores the limiter and the semaphore in the layer, so
/// `layer()` clones a handle to one shared bucket. `build()` leaves each
/// `layer()` call to construct its own, and tower-mcp's HTTP transport calls
/// `layer()` once per request, so every request met a full allowance and
/// neither limit ever applied (#213). The same trap caught the response cache
/// in a different form, and it is why [`ClientThrottleLayer`] keeps its state
/// in the layer too.
///
/// The two come back as one layer so the HTTP transport cannot be handed a
/// correctly shared rate limit and an unshared bulkhead by accident.
///
/// `rate_limit_rps` and `max_concurrent` are permit counts, not raw flag
/// values: 0 means "refuse everything" to both layers, so a caller wanting no
/// limit passes a large number. See `inbound_limit` and `concurrency_limit`
/// in `main.rs`.
pub fn global_limits(
    rate_limit_rps: usize,
    max_concurrent: usize,
) -> Result<GlobalLimitStack, String> {
    let (rate_limiter, _handle) = RateLimiterLayer::builder()
        .limit_for_period(rate_limit_rps)
        .refresh_period(Duration::from_secs(1))
        .timeout_duration(GLOBAL_MAX_WAIT)
        .build_with_handle()
        .map_err(|e| format!("global rate limit is unusable: {e}"))?;

    let (bulkhead, _handle) = BulkheadLayer::builder()
        .max_concurrent_calls(max_concurrent)
        .max_wait_duration(GLOBAL_MAX_WAIT)
        .build_with_handle()
        .map_err(|e| format!("global concurrency limit is unusable: {e}"))?;

    Ok(ServiceBuilder::new()
        .layer(rate_limiter)
        .layer(bulkhead)
        .into_inner())
}

/// The same two limits with per-request state, which is to say no limits at
/// all on the HTTP transport.
///
/// Exists only so the test that pins #213 can build the broken shape. Nothing
/// else should call it.
#[doc(hidden)]
pub fn global_limits_unshared(
    rate_limit_rps: usize,
    max_concurrent: usize,
) -> Result<GlobalLimitStack, String> {
    let rate_limiter = RateLimiterLayer::builder()
        .limit_for_period(rate_limit_rps)
        .refresh_period(Duration::from_secs(1))
        .timeout_duration(GLOBAL_MAX_WAIT)
        .build()
        .map_err(|e| format!("global rate limit is unusable: {e}"))?;

    let bulkhead = BulkheadLayer::builder()
        .max_concurrent_calls(max_concurrent)
        .max_wait_duration(GLOBAL_MAX_WAIT)
        .build()
        .map_err(|e| format!("global concurrency limit is unusable: {e}"))?;

    Ok(ServiceBuilder::new()
        .layer(rate_limiter)
        .layer(bulkhead)
        .into_inner())
}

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
        // The only way `build` can fail is a missing key extractor, and one
        // is set three lines up.
        .expect("cache key extractor is set")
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

/// The header Fly Proxy sets naming the originating client.
///
/// This is NOT the default. A header is only trustworthy when something in
/// front of this server overwrites it on every request: behind Fly Proxy
/// `Fly-Client-IP` cannot be forged, but on a deployment exposed directly
/// any caller can set that same header per request and mint itself an
/// unlimited number of buckets. The same argument rules out defaulting to
/// `X-Forwarded-For`. So the default is the TCP peer address, which cannot
/// be forged anywhere, and an operator names their proxy's header with
/// `--client-ip-header` once they have one.
pub const FLY_CLIENT_IP_HEADER: &str = "fly-client-ip";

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
/// [`FLY_CLIENT_IP_HEADER`]); `None` skips the header entirely and keys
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
    // get_all(..).last(): a proxy that adds its own header line puts it
    // after any the client sent, so the last line is the trustworthy one.
    let from_header = header
        .and_then(|name| headers.get_all(name).iter().next_back())
        .and_then(|value| value.to_str().ok())
        .map(str::trim)
        .filter(|value| !value.is_empty());

    match from_header {
        Some(value) => ClientKey::new(normalize_key(value)),
        None => match peer {
            Some(addr) => ClientKey::new(normalize_addr(addr)),
            None => ClientKey::new(ClientKey::UNKNOWN),
        },
    }
}

/// Prefix length an IPv6 client is bucketed on.
///
/// A single IPv6 client is normally delegated a /64 or larger, so keying on
/// the full address would let one client mint a fresh bucket per request by
/// rotating within its own allocation, with every address genuine and
/// `Fly-Client-IP` unforgeable throughout. A /64 is one LAN by design, which
/// makes it the smallest unit that is not trivially bypassable. Clients
/// really sharing a /64 share a bucket, which is the intended trade.
pub const IPV6_KEY_PREFIX_BITS: u8 = 64;

/// Bucket an address: IPv4 whole, IPv6 by its [`IPV6_KEY_PREFIX_BITS`] prefix.
fn normalize_addr(addr: IpAddr) -> String {
    match addr {
        IpAddr::V4(addr) => addr.to_string(),
        // An IPv4-mapped address is an IPv4 client. Masking it to a /64
        // would collapse every such client onto `::/64`, which is the
        // opposite of what this function is for.
        IpAddr::V6(addr) => match addr.to_ipv4_mapped() {
            Some(v4) => v4.to_string(),
            None => {
                let mut octets = addr.octets();
                octets[usize::from(IPV6_KEY_PREFIX_BITS / 8)..].fill(0);
                format!("{}/{}", Ipv6Addr::from(octets), IPV6_KEY_PREFIX_BITS)
            }
        },
    }
}

/// Bucket a header value, which is an address when it parses as one.
///
/// A forwarded-for style header is often APPENDED to rather than
/// overwritten (nginx's `$proxy_add_x_forwarded_for`, an AWS ALB in its
/// default mode), so the value arrives as
/// `<what the client sent>, <what the proxy observed>`. Only the RIGHTMOST
/// entry was added by the nearest proxy; everything to its left is the
/// client's to choose, and keying on the whole string would hand a caller a
/// fresh bucket per request just by varying the forged part. It would also
/// skip the IPv6 prefix masking, since a list never parses as an address.
///
/// A value that is not an address is kept verbatim: an operator may be
/// keying on something else entirely, such as an API key or a tenant id.
fn normalize_key(value: &str) -> String {
    let had_list = value.contains(',');
    let nearest = value.rsplit(',').next().unwrap_or(value).trim();

    if let Ok(addr) = nearest.parse::<IpAddr>() {
        return normalize_addr(addr);
    }

    // Some proxies append the client as `ip:port` (Azure Application
    // Gateway, an AWS ALB with client port preservation). The source port
    // changes per connection, so leaving it in the key would be a fresh
    // bucket per request, which is the bypass the rightmost-entry rule is
    // there to close.
    if let Ok(addr) = nearest.parse::<SocketAddr>() {
        return normalize_addr(addr.ip());
    }

    // A bracketed IPv6 address with no port: `[2001:db8::1]`.
    if let Some(bracketed) = nearest.strip_prefix('[').and_then(|v| v.strip_suffix(']'))
        && let Ok(addr) = bracketed.parse::<IpAddr>()
    {
        return normalize_addr(addr);
    }

    if had_list {
        // Not an address, but still a list: the entry the nearest proxy
        // added is the only part the client did not choose.
        nearest.to_string()
    } else {
        value.trim().to_string()
    }
}

/// JSON-RPC error code for a request refused by the per-client throttle.
///
/// The JSON-RPC server-error range is -32000 to -32099. tower-mcp already
/// uses -32000 through -32010, -32020, -32022 and -32042, so this sits clear
/// of them.
pub const CLIENT_THROTTLED: i32 = -32050;

/// How a per-client limit refused a request.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Throttled {
    /// The client's token bucket was empty.
    RateLimited {
        /// Requests per second this client is allowed.
        limit: u32,
    },
    /// The client already had its maximum number of requests in flight.
    TooManyInFlight {
        /// In-flight requests this client is allowed.
        limit: u32,
    },
}

impl Throttled {
    /// The JSON-RPC error sent back to the client.
    ///
    /// `data` names which limit tripped so a client can tell "slow down"
    /// from "stop overlapping requests"; the two call for different fixes.
    pub fn to_json_rpc_error(self) -> JsonRpcError {
        let (kind, limit, message) = match self {
            Self::RateLimited { limit } => (
                "rate_limit",
                limit,
                format!("per-client rate limit of {limit} request(s) per second exceeded"),
            ),
            Self::TooManyInFlight { limit } => (
                "max_concurrent",
                limit,
                format!("per-client limit of {limit} concurrent request(s) exceeded"),
            ),
        };
        JsonRpcError {
            code: CLIENT_THROTTLED,
            message,
            data: Some(serde_json::json!({ "kind": kind, "limit": limit })),
        }
    }
}

/// Limits one client may consume.
#[derive(Clone, Copy, Debug)]
pub struct ClientThrottleConfig {
    /// Requests per second allowed to one client, which is also the burst
    /// size. 0 turns the rate limit off.
    pub rate_limit_rps: u32,
    /// Requests one client may have in flight at once. 0 turns the cap off.
    pub max_concurrent: u32,
    /// How long a client with no traffic and nothing in flight is kept
    /// before its bucket is dropped.
    pub idle_eviction: Duration,
    /// Hard cap on tracked clients, so a flood of distinct keys cannot grow
    /// the map without bound.
    pub max_keys: usize,
    /// How long a request waits for budget before being refused.
    ///
    /// Refusing the instant a limit is reached is the wrong shape for an MCP
    /// client: agents routinely fire several tool calls in parallel, and a
    /// graph-walking tool can hold a slot for tens of seconds, so a normal
    /// burst would fail outright. Waiting lets a burst through while a
    /// sustained excess is still refused, which is what the global bulkhead
    /// and rate limiter already do (`max_wait_duration` / `timeout_duration`,
    /// both 500 ms). `Duration::ZERO` refuses at once.
    pub max_wait: Duration,
}

impl Default for ClientThrottleConfig {
    fn default() -> Self {
        Self {
            rate_limit_rps: 10,
            max_concurrent: 8,
            idle_eviction: Duration::from_secs(300),
            max_keys: 10_000,
            max_wait: Duration::from_millis(500),
        }
    }
}

impl ClientThrottleConfig {
    /// Whether this configuration limits anything at all.
    fn is_enabled(&self) -> bool {
        self.rate_limit_rps > 0 || self.max_concurrent > 0
    }
}

/// One client's bucket.
#[derive(Debug)]
struct ClientState {
    /// Tokens left in this second's allowance, fractional so a refill
    /// part-way through a second is not rounded away.
    tokens: f64,
    /// When `tokens` was last brought up to date.
    last_refill: Instant,
    /// Requests currently in flight for this client.
    in_flight: u32,
    /// Last time this client was seen, for eviction.
    last_seen: Instant,
}

/// The keyed state behind [`ClientThrottle`].
///
/// Split out from the service so the limiting logic can be driven in tests
/// with synthetic `Instant`s instead of sleeping.
#[derive(Debug)]
struct Buckets {
    entries: HashMap<ClientKey, ClientState>,
    config: ClientThrottleConfig,
    last_sweep: Instant,
}

impl Buckets {
    fn new(config: ClientThrottleConfig, now: Instant) -> Self {
        Self {
            entries: HashMap::new(),
            config,
            last_sweep: now,
        }
    }

    /// Take one request's worth of budget for `key`, or say why not.
    ///
    /// On success the client's in-flight count has been incremented and the
    /// caller owes a [`Self::release`].
    fn try_acquire(&mut self, key: &ClientKey, now: Instant) -> Result<(), Throttled> {
        self.sweep_if_due(now);

        let rps = self.config.rate_limit_rps;
        let max_concurrent = self.config.max_concurrent;
        let capacity = f64::from(rps);

        if !self.entries.contains_key(key) {
            self.make_room(now);
            self.entries.insert(
                key.clone(),
                ClientState {
                    tokens: capacity,
                    last_refill: now,
                    in_flight: 0,
                    last_seen: now,
                },
            );
        }

        let state = self
            .entries
            .get_mut(key)
            .expect("entry was just inserted if missing");
        state.last_seen = now;

        // Concurrency is checked before the rate limit so a client that is
        // already at its in-flight cap is not also charged a token for the
        // request being refused.
        if max_concurrent > 0 && state.in_flight >= max_concurrent {
            return Err(Throttled::TooManyInFlight {
                limit: max_concurrent,
            });
        }

        if rps > 0 {
            let elapsed = now
                .saturating_duration_since(state.last_refill)
                .as_secs_f64();
            state.tokens = (state.tokens + elapsed * capacity).min(capacity);
            state.last_refill = now;

            if state.tokens < 1.0 {
                return Err(Throttled::RateLimited { limit: rps });
            }
            state.tokens -= 1.0;
        }

        state.in_flight += 1;
        Ok(())
    }

    /// Give back the in-flight slot taken by a successful `try_acquire`.
    fn release(&mut self, key: &ClientKey) {
        if let Some(state) = self.entries.get_mut(key) {
            state.in_flight = state.in_flight.saturating_sub(1);
        }
    }

    /// Drop buckets that have been idle longer than the eviction window.
    ///
    /// A client with requests in flight is never dropped: its guard still
    /// holds the key, and releasing into a bucket that had been recreated
    /// would decrement a count the request never incremented.
    fn sweep(&mut self, now: Instant) {
        let idle = self.config.idle_eviction;
        self.entries.retain(|_, state| {
            state.in_flight > 0 || now.saturating_duration_since(state.last_seen) < idle
        });
        self.last_sweep = now;
    }

    fn sweep_if_due(&mut self, now: Instant) {
        if now.saturating_duration_since(self.last_sweep) >= self.config.idle_eviction {
            self.sweep(now);
        }
    }

    /// Make space for one new key if the map is at its cap.
    ///
    /// Sweeps first, and if that frees nothing, drops the least recently
    /// seen idle bucket. A bucket with requests in flight is never dropped,
    /// so a map entirely full of in-flight clients grows past `max_keys`
    /// rather than corrupting a count; it shrinks as those requests finish.
    fn make_room(&mut self, now: Instant) {
        if self.entries.len() < self.config.max_keys {
            return;
        }

        self.sweep(now);
        if self.entries.len() < self.config.max_keys {
            return;
        }

        let victim = self
            .entries
            .iter()
            .filter(|(_, state)| state.in_flight == 0)
            .min_by_key(|(_, state)| state.last_seen)
            .map(|(key, _)| key.clone());

        if let Some(victim) = victim {
            self.entries.remove(&victim);
        }
    }

    #[cfg(test)]
    fn tracked_keys(&self) -> usize {
        self.entries.len()
    }
}

/// Layer applying [`ClientThrottleConfig`] per [`ClientKey`].
///
/// Belongs OUTSIDE the global rate limiter and bulkhead. Keyed limiting
/// placed inside them would let a heavy client take a global token or
/// bulkhead slot before being refused per-key, which is the starvation this
/// exists to prevent (#208).
///
/// A request carrying no [`ClientKey`] passes through untouched. That is the
/// stdio transport, where there is one local client and per-client limiting
/// means nothing. An HTTP request whose client could not be identified
/// carries [`ClientKey::UNKNOWN`] and IS limited, in a bucket shared with
/// every other unidentified client.
#[derive(Clone, Debug)]
pub struct ClientThrottleLayer {
    buckets: Arc<Mutex<Buckets>>,
    enabled: bool,
    max_wait: Duration,
}

impl ClientThrottleLayer {
    pub fn new(config: ClientThrottleConfig) -> Self {
        Self {
            enabled: config.is_enabled(),
            max_wait: config.max_wait,
            buckets: Arc::new(Mutex::new(Buckets::new(config, Instant::now()))),
        }
    }
}

impl<S> Layer<S> for ClientThrottleLayer {
    type Service = ClientThrottle<S>;

    /// The state lives in the layer and only the `Arc` is cloned here.
    /// tower-mcp's HTTP transport rebuilds the middleware stack for every
    /// request, so a layer that built its state in `layer()` would hand each
    /// request a fresh, empty allowance and never limit anything. That is
    /// issue #213, and it is what the global limiters do today.
    fn layer(&self, inner: S) -> Self::Service {
        ClientThrottle {
            inner,
            buckets: Arc::clone(&self.buckets),
            enabled: self.enabled,
            max_wait: self.max_wait,
        }
    }
}

/// Service produced by [`ClientThrottleLayer`].
#[derive(Clone, Debug)]
pub struct ClientThrottle<S> {
    inner: S,
    buckets: Arc<Mutex<Buckets>>,
    enabled: bool,
    max_wait: Duration,
}

/// How often a waiting request re-checks for budget.
///
/// Polling rather than being woken: a token arrives on a clock and a slot
/// frees when some other request finishes, so there is nothing single to
/// wait on without giving every key its own semaphore and timer. A wait
/// costs at most 25 wakeups and is paid only by requests already over a
/// limit. The trade is that waiters are not served in order.
const WAIT_POLL_INTERVAL: Duration = Duration::from_millis(20);

/// Returns a client's in-flight slot when the request finishes, however it
/// finishes.
struct InFlightGuard {
    buckets: Arc<Mutex<Buckets>>,
    key: ClientKey,
}

impl Drop for InFlightGuard {
    fn drop(&mut self) {
        // Recover from poisoning exactly as the acquire path does. Skipping
        // the release instead would leak the slot permanently: poisoning is
        // forever, so every client would get `max_concurrent` more requests
        // and then be refused for the life of the process, and buckets stuck
        // at `in_flight > 0` are never evicted, so the map would grow past
        // `max_keys`. That is the outage the acquire path fails open to
        // avoid, reintroduced on the way out.
        lock_recovering(&self.buckets).release(&self.key);
    }
}

/// Take the buckets lock, recovering from a poisoned one.
///
/// Throttling is a fairness control, not a security boundary. A thread that
/// panicked mid-update leaves at most one client's counters slightly wrong,
/// whereas refusing to serve anyone turns that panic into a total outage.
fn lock_recovering(buckets: &Arc<Mutex<Buckets>>) -> MutexGuard<'_, Buckets> {
    buckets.lock().unwrap_or_else(PoisonError::into_inner)
}

impl<S> Service<RouterRequest> for ClientThrottle<S>
where
    S: Service<RouterRequest, Response = RouterResponse> + Clone + Send + 'static,
    S::Future: Send + 'static,
{
    type Response = RouterResponse;
    type Error = S::Error;
    type Future = Pin<Box<dyn Future<Output = Result<Self::Response, Self::Error>> + Send>>;

    fn poll_ready(&mut self, cx: &mut Context<'_>) -> Poll<Result<(), Self::Error>> {
        // The key is only known once a request arrives, so the per-client
        // check lives in `call`. Readiness is the inner service's alone.
        self.inner.poll_ready(cx)
    }

    fn call(&mut self, req: RouterRequest) -> Self::Future {
        let key = if self.enabled {
            req.extensions.get::<ClientKey>().cloned()
        } else {
            None
        };

        let Some(key) = key else {
            let future = self.inner.call(req);
            return Box::pin(future);
        };

        // Take the service `poll_ready` made ready and leave a clone in its
        // place, the usual tower pattern for middleware that must await
        // before calling inner: using `self.inner` after the await below
        // would carry a readiness reservation across a suspension point.
        let ready = self.inner.clone();
        let mut inner = std::mem::replace(&mut self.inner, ready);

        let buckets = Arc::clone(&self.buckets);
        let max_wait = self.max_wait;

        Box::pin(async move {
            let deadline = Instant::now() + max_wait;

            let outcome = loop {
                // The lock is taken for this bookkeeping alone and dropped
                // before every await, so a waiting request never blocks
                // another client's check.
                let now = Instant::now();
                let attempt = lock_recovering(&buckets).try_acquire(&key, now);

                match attempt {
                    Ok(()) => break Ok(()),
                    Err(throttled) if now >= deadline => break Err(throttled),
                    Err(_) => {
                        let remaining = deadline.saturating_duration_since(now);
                        tokio::time::sleep(remaining.min(WAIT_POLL_INTERVAL)).await;
                    }
                }
            };

            if let Err(throttled) = outcome {
                tracing::debug!(
                    client = %key,
                    ?throttled,
                    waited_ms = max_wait.as_millis(),
                    "refused a request over a per-client limit"
                );
                return Ok(RouterResponse {
                    id: req.id,
                    inner: Err(throttled.to_json_rpc_error()),
                });
            }

            let guard = InFlightGuard {
                buckets: Arc::clone(&buckets),
                key,
            };
            let response = inner.call(req).await;
            drop(guard);
            response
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

    pub(super) fn call_tool_request(id: RequestId, query: &str) -> RouterRequest {
        let params: CallToolParams = serde_json::from_value(json!({
            "name": "search_crates",
            "arguments": { "query": query },
        }))
        .expect("call tool params");
        RouterRequest::new(id, McpRequest::CallTool(params))
    }

    pub(super) fn call_tool_response(id: RequestId) -> RouterResponse {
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
        HeaderName::from_static(FLY_CLIENT_IP_HEADER)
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

    /// An IPv6 client normally controls at least a /64, so keying on the
    /// full address lets it mint a fresh bucket per request without forging
    /// anything. Collapsing to the prefix is what makes the limit bind.
    #[test]
    fn ipv6_addresses_in_one_prefix_share_a_bucket() {
        let name = header_name();
        let keys: Vec<_> = [
            "2001:db8:1:2::1",
            "2001:db8:1:2::2",
            "2001:db8:1:2:ffff:ffff:ffff:ffff",
        ]
        .iter()
        .map(|addr| client_key(&headers(&[("fly-client-ip", addr)]), Some(&name), None))
        .collect();

        assert_eq!(keys[0], keys[1], "two addresses in one /64 are one client");
        assert_eq!(keys[0], keys[2], "the whole /64 is one client");
        assert_eq!(keys[0].as_str(), "2001:db8:1:2::/64");

        let other = client_key(
            &headers(&[("fly-client-ip", "2001:db8:1:3::1")]),
            Some(&name),
            None,
        );
        assert_ne!(keys[0], other, "a different /64 is a different client");
    }

    /// Masking an IPv4-mapped address to a /64 would put every IPv4 client
    /// behind it into one `::/64` bucket, which is the opposite of keying.
    #[test]
    fn an_ipv4_mapped_address_keys_as_ipv4() {
        let name = header_name();
        let mapped = client_key(
            &headers(&[("fly-client-ip", "::ffff:198.51.100.1")]),
            Some(&name),
            None,
        );
        let plain = client_key(
            &headers(&[("fly-client-ip", "198.51.100.1")]),
            Some(&name),
            None,
        );
        assert_eq!(mapped, plain);
        assert_eq!(mapped.as_str(), "198.51.100.1");

        let other_mapped = client_key(
            &headers(&[("fly-client-ip", "::ffff:198.51.100.2")]),
            Some(&name),
            None,
        );
        assert_ne!(
            mapped, other_mapped,
            "two IPv4-mapped clients must not collapse together"
        );
    }

    #[test]
    fn ipv4_addresses_are_keyed_whole() {
        let name = header_name();
        let a = client_key(
            &headers(&[("fly-client-ip", "198.51.100.1")]),
            Some(&name),
            None,
        );
        let b = client_key(
            &headers(&[("fly-client-ip", "198.51.100.2")]),
            Some(&name),
            None,
        );
        assert_ne!(a, b, "IPv4 is not collapsed to a prefix");
    }

    #[test]
    fn the_peer_address_is_normalized_the_same_way() {
        let a = client_key(
            &HeaderMap::new(),
            None,
            Some("2001:db8:1:2::1".parse().expect("peer")),
        );
        let b = client_key(
            &HeaderMap::new(),
            None,
            Some("2001:db8:1:2::9".parse().expect("peer")),
        );
        assert_eq!(a, b, "the peer-address path must not be the bypass");
        assert_eq!(a.as_str(), "2001:db8:1:2::/64");
    }

    /// An operator may point `--client-ip-header` at something that is not
    /// an address, such as a tenant id. It is then used as given.
    #[test]
    fn a_header_value_that_is_not_an_address_is_kept_verbatim() {
        let key = client_key(
            &headers(&[("fly-client-ip", "tenant-42")]),
            Some(&header_name()),
            None,
        );
        assert_eq!(key.as_str(), "tenant-42");
    }

    /// nginx's `$proxy_add_x_forwarded_for` and an AWS ALB in its default
    /// mode APPEND to the header rather than overwrite it, so the value is
    /// `<what the client sent>, <what the proxy observed>`. Keying on the
    /// whole string would give a caller a fresh bucket per request just by
    /// varying the part it controls.
    #[test]
    fn only_the_rightmost_forwarded_for_entry_is_trusted() {
        let name = HeaderName::from_static("x-forwarded-for");
        let forged: Vec<_> = ["1.1.1.1, 198.51.100.1", "2.2.2.2, 198.51.100.1"]
            .iter()
            .map(|value| client_key(&headers(&[("x-forwarded-for", value)]), Some(&name), None))
            .collect();

        assert_eq!(
            forged[0], forged[1],
            "changing the client-supplied part must not change the bucket"
        );
        assert_eq!(forged[0].as_str(), "198.51.100.1");
    }

    /// A list never parses as an address, so keying on it verbatim would
    /// also skip the IPv6 prefix masking.
    #[test]
    fn a_forwarded_for_list_still_gets_ipv6_prefix_masking() {
        let name = HeaderName::from_static("x-forwarded-for");
        let a = client_key(
            &headers(&[("x-forwarded-for", "1.1.1.1, 2001:db8:aa:bb::1")]),
            Some(&name),
            None,
        );
        let b = client_key(
            &headers(&[("x-forwarded-for", "9.9.9.9, 2001:db8:aa:bb::2")]),
            Some(&name),
            None,
        );
        assert_eq!(a, b);
        assert_eq!(a.as_str(), "2001:db8:aa:bb::/64");
    }

    /// A proxy that adds its own header LINE puts it after any the client
    /// sent, so the last line is the trustworthy one.
    #[test]
    fn the_last_header_line_wins_over_an_earlier_one() {
        let name = HeaderName::from_static("x-forwarded-for");
        let mut map = HeaderMap::new();
        map.append(name.clone(), "1.1.1.1".parse().expect("client's own line"));
        map.append(name.clone(), "198.51.100.1".parse().expect("proxy's line"));

        assert_eq!(
            client_key(&map, Some(&name), None).as_str(),
            "198.51.100.1",
            "the proxy appends after the client, so the last line is trusted"
        );
    }

    /// Azure Application Gateway, and an AWS ALB with client port
    /// preservation, append the client as `ip:port`. The source port changes
    /// per connection, so leaving it in the key is a new bucket per request.
    #[test]
    fn a_forwarded_for_entry_with_a_port_keys_on_the_address_alone() {
        let name = HeaderName::from_static("x-forwarded-for");
        let a = client_key(
            &headers(&[("x-forwarded-for", "1.1.1.1, 198.51.100.1:1000")]),
            Some(&name),
            None,
        );
        let b = client_key(
            &headers(&[("x-forwarded-for", "2.2.2.2, 198.51.100.1:2000")]),
            Some(&name),
            None,
        );
        assert_eq!(
            a, b,
            "neither the forged part nor the port may change the bucket"
        );
        assert_eq!(a.as_str(), "198.51.100.1");
    }

    #[test]
    fn a_bracketed_ipv6_entry_with_or_without_a_port_is_masked() {
        let name = HeaderName::from_static("x-forwarded-for");
        let with_port = client_key(
            &headers(&[("x-forwarded-for", "[2001:db8:aa:bb::1]:443")]),
            Some(&name),
            None,
        );
        let without_port = client_key(
            &headers(&[("x-forwarded-for", "[2001:db8:aa:bb::9]")]),
            Some(&name),
            None,
        );
        assert_eq!(with_port.as_str(), "2001:db8:aa:bb::/64");
        assert_eq!(without_port, with_port);
    }

    /// A list whose last entry is not an address at all still must not be
    /// keyed whole, or the client-chosen prefix comes back as the key.
    #[test]
    fn a_list_with_an_unparseable_last_entry_keys_on_that_entry() {
        let name = HeaderName::from_static("x-forwarded-for");
        let a = client_key(
            &headers(&[("x-forwarded-for", "1.1.1.1, proxy-a")]),
            Some(&name),
            None,
        );
        let b = client_key(
            &headers(&[("x-forwarded-for", "2.2.2.2, proxy-a")]),
            Some(&name),
            None,
        );
        assert_eq!(a, b);
        assert_eq!(a.as_str(), "proxy-a");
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

#[cfg(test)]
mod client_throttle_tests {
    use std::convert::Infallible;

    use serde_json::json;
    use tower::util::BoxCloneService;
    use tower::{ServiceExt, service_fn};
    use tower_mcp::protocol::RequestId;

    use super::tests::{call_tool_request, call_tool_response};
    use super::*;

    /// Instant refusal unless a test says otherwise, so the existing
    /// assertions stay about the limits rather than about the wait.
    fn config(rate_limit_rps: u32, max_concurrent: u32) -> ClientThrottleConfig {
        ClientThrottleConfig {
            rate_limit_rps,
            max_concurrent,
            max_wait: Duration::ZERO,
            ..ClientThrottleConfig::default()
        }
    }

    fn key(name: &str) -> ClientKey {
        ClientKey::new(name)
    }

    /// The point of #208: one client running at its limit must not spend
    /// another client's budget.
    #[test]
    fn a_client_at_its_rate_limit_does_not_touch_another_client_s_budget() {
        let base = Instant::now();
        let mut buckets = Buckets::new(config(2, 0), base);
        let (noisy, quiet) = (key("198.51.100.1"), key("203.0.113.7"));

        assert!(buckets.try_acquire(&noisy, base).is_ok());
        assert!(buckets.try_acquire(&noisy, base).is_ok());
        assert_eq!(
            buckets.try_acquire(&noisy, base),
            Err(Throttled::RateLimited { limit: 2 }),
            "the third request in one second is over the limit"
        );

        assert!(
            buckets.try_acquire(&quiet, base).is_ok(),
            "a different client must still be served while the first is throttled"
        );
    }

    #[test]
    fn tokens_refill_over_time() {
        let base = Instant::now();
        let mut buckets = Buckets::new(config(2, 0), base);
        let client = key("198.51.100.1");

        assert!(buckets.try_acquire(&client, base).is_ok());
        assert!(buckets.try_acquire(&client, base).is_ok());
        assert!(buckets.try_acquire(&client, base).is_err());

        assert!(
            buckets
                .try_acquire(&client, base + Duration::from_millis(500))
                .is_ok(),
            "half a second refills one of two tokens per second"
        );
    }

    /// The bulkhead half. `get_dependency_tree` can run for 20 s, so a client
    /// holding every in-flight slot is the worse of the two starvation paths.
    #[test]
    fn concurrency_is_counted_per_client_and_released() {
        let base = Instant::now();
        let mut buckets = Buckets::new(config(0, 2), base);
        let (noisy, quiet) = (key("198.51.100.1"), key("203.0.113.7"));

        assert!(buckets.try_acquire(&noisy, base).is_ok());
        assert!(buckets.try_acquire(&noisy, base).is_ok());
        assert_eq!(
            buckets.try_acquire(&noisy, base),
            Err(Throttled::TooManyInFlight { limit: 2 }),
            "a third concurrent request is over the cap"
        );

        assert!(
            buckets.try_acquire(&quiet, base).is_ok(),
            "another client's slots are its own"
        );

        buckets.release(&noisy);
        assert!(
            buckets.try_acquire(&noisy, base).is_ok(),
            "finishing a request gives the slot back"
        );
    }

    /// A request refused on concurrency must not also be charged a token:
    /// otherwise a client at its in-flight cap burns its rate budget on
    /// requests that were never served.
    #[test]
    fn a_request_refused_on_concurrency_is_not_charged_a_token() {
        let base = Instant::now();
        let mut buckets = Buckets::new(config(10, 1), base);
        let client = key("198.51.100.1");

        assert!(buckets.try_acquire(&client, base).is_ok());
        for _ in 0..5 {
            assert_eq!(
                buckets.try_acquire(&client, base),
                Err(Throttled::TooManyInFlight { limit: 1 })
            );
        }

        buckets.release(&client);
        // 10 tokens, 1 spent on the request that was served, so 9 remain.
        for _ in 0..9 {
            assert!(buckets.try_acquire(&client, base).is_ok());
            buckets.release(&client);
        }
        assert_eq!(
            buckets.try_acquire(&client, base),
            Err(Throttled::RateLimited { limit: 10 }),
            "only the served requests spent tokens"
        );
    }

    #[test]
    fn a_zero_limit_turns_that_limit_off() {
        let base = Instant::now();
        let mut buckets = Buckets::new(config(0, 0), base);
        let client = key("198.51.100.1");
        for _ in 0..1_000 {
            assert!(buckets.try_acquire(&client, base).is_ok());
        }
    }

    #[test]
    fn idle_buckets_are_evicted() {
        let base = Instant::now();
        let mut buckets = Buckets::new(
            ClientThrottleConfig {
                rate_limit_rps: 10,
                max_concurrent: 0,
                idle_eviction: Duration::from_secs(60),
                max_keys: 1_000,
                max_wait: Duration::ZERO,
            },
            base,
        );

        let gone = key("198.51.100.1");
        assert!(buckets.try_acquire(&gone, base).is_ok());
        buckets.release(&gone);
        assert_eq!(buckets.tracked_keys(), 1);

        let fresh = key("203.0.113.7");
        assert!(
            buckets
                .try_acquire(&fresh, base + Duration::from_secs(61))
                .is_ok()
        );
        assert_eq!(
            buckets.tracked_keys(),
            1,
            "the idle bucket is dropped, leaving only the new one"
        );
    }

    /// Releasing into a bucket that had been evicted and recreated would
    /// decrement a count the request never incremented, so a client with
    /// work in flight is never dropped.
    #[test]
    fn a_client_with_requests_in_flight_is_never_evicted() {
        let base = Instant::now();
        let mut buckets = Buckets::new(
            ClientThrottleConfig {
                rate_limit_rps: 10,
                max_concurrent: 0,
                idle_eviction: Duration::from_secs(60),
                max_keys: 1_000,
                max_wait: Duration::ZERO,
            },
            base,
        );

        let busy = key("198.51.100.1");
        assert!(buckets.try_acquire(&busy, base).is_ok());

        let fresh = key("203.0.113.7");
        assert!(
            buckets
                .try_acquire(&fresh, base + Duration::from_secs(61))
                .is_ok()
        );
        assert_eq!(
            buckets.tracked_keys(),
            2,
            "the in-flight bucket survives the sweep"
        );
    }

    #[test]
    fn the_map_stays_bounded_under_a_flood_of_distinct_keys() {
        let base = Instant::now();
        let mut buckets = Buckets::new(
            ClientThrottleConfig {
                rate_limit_rps: 100,
                max_concurrent: 0,
                idle_eviction: Duration::from_secs(300),
                max_keys: 4,
                max_wait: Duration::ZERO,
            },
            base,
        );

        for i in 0..500u64 {
            let client = key(&format!("198.51.100.{i}"));
            let now = base + Duration::from_millis(i);
            assert!(buckets.try_acquire(&client, now).is_ok());
            buckets.release(&client);
            assert!(
                buckets.tracked_keys() <= 4,
                "the map must never exceed max_keys, saw {}",
                buckets.tracked_keys()
            );
        }

        assert!(
            buckets.entries.contains_key(&key("198.51.100.499")),
            "eviction drops the least recently seen, not the newest"
        );
    }

    fn throttle_service(
        config: ClientThrottleConfig,
    ) -> impl Service<RouterRequest, Response = RouterResponse, Error = Infallible> + Clone {
        ClientThrottleLayer::new(config).layer(service_fn(|req: RouterRequest| async move {
            Ok::<_, Infallible>(call_tool_response(req.id))
        }))
    }

    fn keyed_request(id: RequestId, client: &str) -> RouterRequest {
        let mut req = call_tool_request(id, "tower-mcp");
        req.extensions.insert(ClientKey::new(client));
        req
    }

    /// stdio has one local client and no HTTP headers, so a request with no
    /// key must not be limited at all.
    #[tokio::test]
    async fn a_request_with_no_client_key_is_never_throttled() {
        let mut service = throttle_service(config(1, 1));
        for id in 0..10 {
            let response = service
                .ready()
                .await
                .expect("ready")
                .call(call_tool_request(RequestId::Number(id), "tower-mcp"))
                .await
                .expect("response");
            assert!(response.inner.is_ok(), "unkeyed requests pass through");
        }
    }

    /// A refusal is a JSON-RPC error carried inside the response, and it must
    /// answer the id that asked. Replying under another caller's id is the
    /// defect #199 was about, and a short-circuit is exactly where it would
    /// come back.
    #[tokio::test]
    async fn a_throttled_request_is_refused_under_its_own_id() {
        let mut service = throttle_service(config(1, 0));

        let first = service
            .ready()
            .await
            .expect("ready")
            .call(keyed_request(RequestId::Number(1), "198.51.100.1"))
            .await
            .expect("response");
        assert!(first.inner.is_ok(), "the first request is within the limit");

        let refused = service
            .ready()
            .await
            .expect("ready")
            .call(keyed_request(RequestId::Number(99), "198.51.100.1"))
            .await
            .expect("response");

        assert_eq!(
            refused.id,
            RequestId::Number(99),
            "the refusal must answer the caller that was refused"
        );
        let error = refused.inner.expect_err("the second request is refused");
        assert_eq!(error.code, CLIENT_THROTTLED);
        assert_eq!(
            error.data,
            Some(json!({ "kind": "rate_limit", "limit": 1 })),
            "the client is told which limit it hit"
        );
    }

    #[tokio::test]
    async fn a_throttled_client_does_not_block_another_client() {
        let mut service = throttle_service(config(1, 0));
        let noisy = "198.51.100.1";

        for _ in 0..5 {
            let _ = service
                .ready()
                .await
                .expect("ready")
                .call(keyed_request(RequestId::Number(1), noisy))
                .await
                .expect("response");
        }

        let quiet = service
            .ready()
            .await
            .expect("ready")
            .call(keyed_request(RequestId::Number(2), "203.0.113.7"))
            .await
            .expect("response");
        assert!(
            quiet.inner.is_ok(),
            "a second client is served while the first is being refused"
        );
    }

    /// Boxed rather than `impl Service` so the future is nameably `Send`,
    /// which `tokio::spawn` needs to run the burst genuinely in parallel.
    fn waiting_service(
        max_concurrent: u32,
        max_wait: Duration,
        work: Duration,
    ) -> ClientThrottle<BoxCloneService<RouterRequest, RouterResponse, Infallible>> {
        ClientThrottleLayer::new(ClientThrottleConfig {
            rate_limit_rps: 0,
            max_concurrent,
            max_wait,
            ..ClientThrottleConfig::default()
        })
        .layer(BoxCloneService::new(service_fn(
            move |req: RouterRequest| async move {
                tokio::time::sleep(work).await;
                Ok::<_, Infallible>(call_tool_response(req.id))
            },
        )))
    }

    /// An MCP client firing several tool calls at once is ordinary, not
    /// abuse, so a brief burst over the cap has to queue rather than fail.
    #[tokio::test]
    async fn a_short_parallel_burst_from_one_client_is_queued_not_refused() {
        let service = waiting_service(2, Duration::from_millis(500), Duration::from_millis(50));

        let mut tasks = Vec::new();
        for id in 0..4 {
            let mut service = service.clone();
            tasks.push(tokio::spawn(async move {
                service
                    .ready()
                    .await
                    .expect("ready")
                    .call(keyed_request(RequestId::Number(id), "198.51.100.1"))
                    .await
                    .expect("response")
            }));
        }

        for task in tasks {
            let response = task.await.expect("join");
            assert!(
                response.inner.is_ok(),
                "a four-call burst at a cap of two must queue, not fail"
            );
        }
    }

    /// Waiting is bounded: a client holding a slot longer than the wait does
    /// not get the next request queued forever.
    #[tokio::test]
    async fn a_sustained_excess_is_refused_once_the_wait_runs_out() {
        let max_wait = Duration::from_millis(100);
        let service = waiting_service(1, max_wait, Duration::from_secs(30));
        let client = "198.51.100.1";

        let mut holder = service.clone();
        let held = tokio::spawn(async move {
            holder
                .ready()
                .await
                .expect("ready")
                .call(keyed_request(RequestId::Number(1), client))
                .await
        });
        // Let the first request take the only slot.
        tokio::time::sleep(Duration::from_millis(50)).await;

        let started = Instant::now();
        let mut service = service.clone();
        let refused = service
            .ready()
            .await
            .expect("ready")
            .call(keyed_request(RequestId::Number(2), client))
            .await
            .expect("response");
        let waited = started.elapsed();

        held.abort();

        let error = refused
            .inner
            .expect_err("the slot never frees, so it is refused");
        assert_eq!(error.code, CLIENT_THROTTLED);
        assert_eq!(refused.id, RequestId::Number(2));
        assert!(
            waited >= max_wait,
            "it must have waited the full budget before refusing, waited {waited:?}"
        );
        assert!(
            waited < Duration::from_secs(5),
            "and it must not have waited for the held request, waited {waited:?}"
        );
    }

    /// A zero wait is the old behaviour, kept so an operator can turn
    /// queueing off.
    #[tokio::test]
    async fn a_zero_wait_refuses_at_once() {
        let service = waiting_service(1, Duration::ZERO, Duration::from_secs(30));
        let client = "198.51.100.1";

        let mut holder = service.clone();
        let held = tokio::spawn(async move {
            holder
                .ready()
                .await
                .expect("ready")
                .call(keyed_request(RequestId::Number(1), client))
                .await
        });
        tokio::time::sleep(Duration::from_millis(50)).await;

        let started = Instant::now();
        let mut service = service.clone();
        let refused = service
            .ready()
            .await
            .expect("ready")
            .call(keyed_request(RequestId::Number(2), client))
            .await
            .expect("response");
        let waited = started.elapsed();

        held.abort();

        assert!(refused.inner.is_err());
        assert!(
            waited < Duration::from_millis(50),
            "a zero wait must not queue, waited {waited:?}"
        );
    }

    /// Mutex poisoning is permanent. A release path that gave up on a
    /// poisoned lock would leak every in-flight slot, so each client would
    /// get `max_concurrent` more requests and then be refused for the life
    /// of the process, and those buckets could never be evicted.
    #[tokio::test]
    async fn slots_are_still_returned_after_the_lock_is_poisoned() {
        let layer = ClientThrottleLayer::new(config(0, 1));
        let buckets = Arc::clone(&layer.buckets);

        let hook = std::panic::take_hook();
        std::panic::set_hook(Box::new(|_| {}));
        let poisoner = Arc::clone(&buckets);
        let _ = std::thread::spawn(move || {
            let _held = poisoner.lock().expect("lock");
            panic!("poison the buckets mutex");
        })
        .join();
        std::panic::set_hook(hook);

        assert!(buckets.is_poisoned(), "the test must actually poison it");

        let mut service = layer.layer(service_fn(|req: RouterRequest| async move {
            Ok::<_, Infallible>(call_tool_response(req.id))
        }));

        for id in 0..5 {
            let response = service
                .ready()
                .await
                .expect("ready")
                .call(keyed_request(RequestId::Number(id), "198.51.100.1"))
                .await
                .expect("response");
            assert!(
                response.inner.is_ok(),
                "request {id} was refused, so the slot was never returned"
            );
        }
    }

    /// The in-flight count has to come back however the request ends, so the
    /// guard is dropped on the response path rather than on success only.
    #[tokio::test]
    async fn finishing_a_request_returns_its_in_flight_slot() {
        let mut service = throttle_service(config(0, 1));
        for id in 0..5 {
            let response = service
                .ready()
                .await
                .expect("ready")
                .call(keyed_request(RequestId::Number(id), "198.51.100.1"))
                .await
                .expect("response");
            assert!(
                response.inner.is_ok(),
                "sequential requests never overlap, so a cap of 1 never trips"
            );
        }
    }
}
