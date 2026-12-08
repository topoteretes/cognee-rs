use super::config::FetcherConfig;
use super::error::UrlFetcherError;
use reqwest::Client;
use std::collections::{HashMap, HashSet};
use std::future::Future;
use std::net::{IpAddr, SocketAddr};
use std::pin::Pin;
use std::sync::Arc;
use std::time::{Duration, Instant};
use texting_robots::Robot;
use tokio::net::lookup_host;
use tokio::sync::Mutex;
use url::{Host, Url};

/// Result of fetching a URL, carrying raw bytes and metadata.
#[derive(Debug, Clone)]
pub struct FetchResult {
    /// Raw response body bytes.
    pub bytes: Vec<u8>,
    /// Content-Type header value (e.g. `"text/html; charset=utf-8"`).
    pub content_type: String,
    /// Final URL after any redirects.
    pub url: String,
}

/// TTL for cached robots.txt entries (1 hour, matching Python).
const ROBOTS_CACHE_TTL: Duration = Duration::from_secs(3600);

/// Timeout for fetching robots.txt (5s, matching Python).
const ROBOTS_FETCH_TIMEOUT: Duration = Duration::from_secs(5);

/// Cached robots.txt entry for a single domain.
struct RobotsCacheEntry {
    robot: Robot,
    /// Per-domain crawl delay from robots.txt (if any), already capped.
    crawl_delay: Option<Duration>,
    fetched_at: Instant,
}

/// Name resolution used by the SSRF vet: host and port in, every address the
/// host resolves to out. Always [`system_lookup`] outside the crate's unit
/// tests, which swap in a fixed table so their DNS answers are deterministic.
/// Not configurable from outside the crate — a public knob here would be a
/// way around the SSRF check.
type HostLookup = Arc<
    dyn Fn(String, u16) -> Pin<Box<dyn Future<Output = std::io::Result<Vec<SocketAddr>>> + Send>>
        + Send
        + Sync,
>;

/// The system resolver (`getaddrinfo` via tokio), as Python's
/// `_resolve_host_ips` uses.
fn system_lookup() -> HostLookup {
    Arc::new(|host: String, port: u16| {
        Box::pin(async move { Ok(lookup_host((host.as_str(), port)).await?.collect()) })
    })
}

/// A proxy from [`env_proxies`], plus the hostname reqwest resolves through
/// [`GuardedResolver`] to reach it (`None` when the proxy is an IP literal).
struct ProxyEntry {
    proxy: reqwest::Proxy,
    host: Option<String>,
}

/// HTTP fetcher for downloading web content
pub struct UrlFetcher {
    /// One client for every request: it carries the [`GuardedResolver`] and
    /// keeps its connection pool across requests and redirect hops.
    client: Client,
    config: FetcherConfig,
    /// Whether any proxy is configured. A proxied request's target is resolved
    /// by the proxy, never by [`GuardedResolver`], so `send_with_redirects`
    /// vets every domain target itself before sending (see [`vet_host`]).
    proxied: bool,
    /// Resolver for the proxied pre-flight vet (same one `GuardedResolver` uses).
    lookup: HostLookup,
    /// Per-domain robots.txt cache. Key is the domain origin (e.g. `"https://example.com"`).
    robots_cache: Arc<Mutex<HashMap<String, RobotsCacheEntry>>>,
    /// Per-domain last-fetch timestamp for rate limiting.
    last_fetch: Arc<Mutex<HashMap<String, Instant>>>,
}

impl UrlFetcher {
    /// Create new fetcher with default config
    pub fn new() -> Result<Self, UrlFetcherError> {
        Self::with_config(FetcherConfig::default())
    }

    /// Create new fetcher with custom config
    pub fn with_config(config: FetcherConfig) -> Result<Self, UrlFetcherError> {
        Self::with_parts(config, env_proxies(), system_lookup())
    }

    /// Build a fetcher from an explicit proxy list and resolver. Only
    /// [`Self::with_config`] and the crate's unit tests call this, so the
    /// resolver cannot be replaced from outside.
    fn with_parts(
        config: FetcherConfig,
        proxies: Vec<ProxyEntry>,
        lookup: HostLookup,
    ) -> Result<Self, UrlFetcherError> {
        #[cfg(test)]
        let allow_private = config.allow_private_hosts_for_tests;
        #[cfg(not(test))]
        let allow_private = false;

        // Redirects are followed by hand in `send_with_redirects` so that every
        // hop is re-checked against the SSRF guard.
        let mut builder = Client::builder()
            .timeout(config.timeout)
            .user_agent(&config.user_agent)
            .redirect(reqwest::redirect::Policy::none())
            .dns_resolver(Arc::new(GuardedResolver {
                allow_private,
                lookup: lookup.clone(),
                proxy_hosts: proxies.iter().filter_map(|p| p.host.clone()).collect(),
            }))
            // System proxies are re-added explicitly by `env_proxies`.
            .no_proxy();
        // `NO_PROXY` is ignored here: a host it routes direct is vetted again
        // by `GuardedResolver`, so the only cost is one extra lookup.
        let proxied = !proxies.is_empty();
        for entry in proxies {
            builder = builder.proxy(entry.proxy);
        }
        let client = builder
            .build()
            .map_err(|e| UrlFetcherError::HttpError(e.to_string()))?;

        Ok(Self {
            client,
            config,
            proxied,
            lookup,
            robots_cache: Arc::new(Mutex::new(HashMap::new())),
            last_fetch: Arc::new(Mutex::new(HashMap::new())),
        })
    }

    /// Fetch URL and return raw bytes along with content-type and final URL.
    ///
    /// Applies robots.txt check (outside retry loop), then retries the HTTP
    /// request with exponential backoff on transient errors (5xx, 429, timeout,
    /// connection errors). Non-retryable errors (4xx except 429) abort immediately.
    pub async fn fetch_with_metadata(&self, url: &str) -> Result<FetchResult, UrlFetcherError> {
        let parsed_url = Url::parse(url)?;

        check_target_url(&parsed_url, self.allow_private_hosts())?;

        if self.config.respect_robots_txt {
            self.check_robots_txt(&parsed_url).await?;
        }

        let retry_config = cognee_utils::RetryConfig {
            max_retries: 2,
            initial_delay_ms: 500,
            max_delay_ms: 10_000,
            backoff_multiplier: 2.0,
            jitter_factor: None,
        };

        let url_owned = url.to_string();
        let parsed_for_rate = parsed_url.clone();
        let fetcher = self;

        cognee_utils::retry_with_backoff(
            retry_config,
            || {
                let url = url_owned.clone();
                let parsed = parsed_for_rate.clone();
                async move {
                    let (response, final_url) = fetcher
                        .send_with_redirects(reqwest::Method::GET, parsed, &url, true)
                        .await?;

                    let content_type = response
                        .headers()
                        .get(reqwest::header::CONTENT_TYPE)
                        .and_then(|v| v.to_str().ok())
                        .unwrap_or("")
                        .to_string();

                    let bytes = response
                        .bytes()
                        .await
                        .map_err(|e| UrlFetcherError::HttpError(e.to_string()))?
                        .to_vec();

                    Ok(FetchResult {
                        bytes,
                        content_type,
                        url: final_url,
                    })
                }
            },
            should_retry,
        )
        .await
    }

    /// Fetch URL and return HTML content as string (convenience wrapper).
    pub async fn fetch(&self, url: &str) -> Result<String, UrlFetcherError> {
        let result = self.fetch_with_metadata(url).await?;
        String::from_utf8(result.bytes)
            .map_err(|e| UrlFetcherError::ParseError(format!("Invalid UTF-8 response: {e}")))
    }

    /// Fetch URL and stream content via callback (for large pages)
    pub async fn fetch_streaming<F, Fut, E>(
        &self,
        url: &str,
        mut callback: F,
    ) -> Result<(), UrlFetcherError>
    where
        F: FnMut(&[u8]) -> Fut,
        Fut: std::future::Future<Output = Result<(), E>>,
        E: From<UrlFetcherError> + From<std::io::Error>,
    {
        use futures_util::StreamExt;

        let parsed_url = Url::parse(url)?;

        check_target_url(&parsed_url, self.allow_private_hosts())?;

        if self.config.respect_robots_txt {
            self.check_robots_txt(&parsed_url).await?;
        }

        let (response, _final_url) = self
            .send_with_redirects(reqwest::Method::GET, parsed_url, url, true)
            .await?;

        let mut stream = response.bytes_stream();
        while let Some(chunk_result) = stream.next().await {
            let chunk = chunk_result
                .map_err(|e: reqwest::Error| UrlFetcherError::HttpError(e.to_string()))?;
            callback(&chunk)
                .await
                .map_err(|_e| UrlFetcherError::from(std::io::Error::other("Callback error")))?;
        }

        Ok(())
    }

    /// Check robots.txt rules for the given URL.
    ///
    /// Fetches and caches `/robots.txt` per domain. On fetch failure the URL
    /// is allowed (matching Python behaviour). Returns
    /// `Err(UrlFetcherError::RobotsDisallowed)` when the URL is blocked.
    async fn check_robots_txt(&self, url: &Url) -> Result<(), UrlFetcherError> {
        let origin = url.origin().unicode_serialization();

        // Check cache (fetch if missing or expired).
        let robot_allowed = {
            let mut cache = self.robots_cache.lock().await;

            // Remove expired entry so we re-fetch below.
            if let Some(entry) = cache.get(&origin)
                && entry.fetched_at.elapsed() >= ROBOTS_CACHE_TTL
            {
                cache.remove(&origin);
            }

            if let Some(entry) = cache.get(&origin) {
                entry.robot.allowed(url.as_str())
            } else {
                // Fetch robots.txt — drop the lock while doing I/O.
                drop(cache);
                let (robot, crawl_delay) = self.fetch_robots_txt(&origin).await;
                let allowed = robot.allowed(url.as_str());

                let mut cache = self.robots_cache.lock().await;
                // Another task may have populated it while we were fetching;
                // insert only if still absent.
                cache.entry(origin).or_insert(RobotsCacheEntry {
                    robot,
                    crawl_delay,
                    fetched_at: Instant::now(),
                });

                allowed
            }
        };

        if robot_allowed {
            Ok(())
        } else {
            Err(UrlFetcherError::RobotsDisallowed(url.to_string()))
        }
    }

    /// Fetch and parse `/robots.txt` for the given origin.
    ///
    /// On any failure (network error, non-200 status, parse error) returns a
    /// permissive `Robot` that allows all URLs — matching Python behaviour.
    /// Also returns the (capped) crawl delay if one is present.
    async fn fetch_robots_txt(&self, origin: &str) -> (Robot, Option<Duration>) {
        let body = if let Ok(origin_url) = Url::parse(origin) {
            if let Ok(robots_url) = origin_url.join("/robots.txt") {
                match tokio::time::timeout(
                    ROBOTS_FETCH_TIMEOUT,
                    self.send_with_redirects(reqwest::Method::GET, robots_url, origin, false),
                )
                .await
                {
                    Ok(Ok((resp, _final_url))) if resp.status().is_success() => {
                        resp.bytes().await.map(|b| b.to_vec()).unwrap_or_default()
                    }
                    _ => Vec::new(),
                }
            } else {
                Vec::new()
            }
        } else {
            Vec::new()
        };

        // `Robot::new` can fail on malformed input; treat as permissive.
        let robot = Robot::new(&self.config.user_agent, &body).unwrap_or_else(|_| {
            #[allow(clippy::expect_used, reason = "invariant is upheld by construction")]
            Robot::new(&self.config.user_agent, b"").expect("empty robots.txt should always parse")
        });

        // Extract crawl delay from robots.txt, capped at max_crawl_delay.
        let crawl_delay = robot.delay.map(|secs| {
            let d = Duration::from_secs_f32(secs);
            d.min(self.config.max_crawl_delay)
        });

        (robot, crawl_delay)
    }

    /// Enforce per-domain rate limiting before making an HTTP request.
    ///
    /// Uses the robots.txt `Crawl-Delay` for the domain if available,
    /// otherwise falls back to `config.crawl_delay`. Sleeps until the
    /// minimum inter-request interval has elapsed.
    async fn respect_rate_limit(&self, url: &Url) {
        let origin = url.origin().unicode_serialization();

        // Determine effective delay: robots.txt crawl_delay > config default.
        let robots_delay = {
            let cache = self.robots_cache.lock().await;
            cache.get(&origin).and_then(|entry| entry.crawl_delay)
        };
        let effective_delay = robots_delay.unwrap_or(self.config.crawl_delay);

        let mut last = self.last_fetch.lock().await;
        if let Some(prev) = last.get(&origin) {
            let elapsed = prev.elapsed();
            if elapsed < effective_delay {
                let wait = effective_delay - elapsed;
                // Release the lock while sleeping so other domains are not blocked.
                drop(last);
                tokio::time::sleep(wait).await;
                last = self.last_fetch.lock().await;
            }
        }
        last.insert(origin, Instant::now());
    }

    /// Get MIME type from URL (helper for metadata extraction)
    pub async fn get_content_type(&self, url: &str) -> Result<String, UrlFetcherError> {
        let parsed_url = Url::parse(url)?;
        check_target_url(&parsed_url, self.allow_private_hosts())?;

        let (response, _) = self
            .send_with_redirects(reqwest::Method::HEAD, parsed_url, url, true)
            .await?;

        Ok(response
            .headers()
            .get(reqwest::header::CONTENT_TYPE)
            .and_then(|v| v.to_str().ok())
            .unwrap_or("text/html")
            .to_string())
    }
}

impl UrlFetcher {
    /// Whether private / loopback / link-local targets are allowed. Only the
    /// crate's own unit tests can turn this on (their HTTP fixtures listen on
    /// 127.0.0.1); every other build blocks them unconditionally.
    fn allow_private_hosts(&self) -> bool {
        #[cfg(test)]
        {
            self.config.allow_private_hosts_for_tests
        }
        #[cfg(not(test))]
        {
            false
        }
    }

    /// Send one request and manually follow redirects, checking each hop.
    ///
    /// Domain hosts are checked when reqwest resolves them, by
    /// [`GuardedResolver`] — so the addresses that were vetted are the ones
    /// actually connected to (no DNS-rebinding window). IP-literal
    /// hosts never reach a resolver, so [`check_target_url`] vets them here.
    ///
    /// With a proxy configured the proxy resolves the target, so reqwest never
    /// calls `GuardedResolver` for it: each hop's domain is then resolved here
    /// and rejected if any address is blocked, before the request is handed to
    /// the proxy. This covers the page, the robots.txt probe and every
    /// redirect hop, as Python's `validate_outbound_url` does for every URL
    /// (topoteretes/cognee@351fc3274
    /// cognee/tasks/web_scraper/ssrf_protection.py:161-208). A proxy with a
    /// different DNS view, or DNS rebinding between this lookup and the
    /// proxy's, is not covered — Python has the same gap; an egress proxy that
    /// enforces the policy itself closes it.
    ///
    /// `rate_limited` is `false` only for the robots.txt probe, which must not
    /// make the page request that follows it wait out the crawl delay.
    async fn send_with_redirects(
        &self,
        method: reqwest::Method,
        start_url: Url,
        original_url: &str,
        rate_limited: bool,
    ) -> Result<(reqwest::Response, String), UrlFetcherError> {
        let mut current_url = start_url;
        let mut redirects_followed = 0usize;

        loop {
            check_target_url(&current_url, self.allow_private_hosts())?;
            if self.proxied
                && !self.allow_private_hosts()
                && let Some(Host::Domain(host)) = current_url.host()
            {
                let port = current_url.port_or_known_default().unwrap_or(80);
                // The lookup timeout is a Rust-only bound (Python's getaddrinfo
                // has none); a lookup that never answers is refused either way.
                let vetted = tokio::time::timeout(
                    self.config.timeout,
                    vet_host(&self.lookup, host, port, false),
                )
                .await
                .unwrap_or_else(|_| {
                    Err(BlockedHostError(format!(
                        "Could not resolve URL host '{host}' (lookup timed out)."
                    )))
                });
                vetted.map_err(|e| UrlFetcherError::InvalidUrl(e.to_string()))?;
            }
            if rate_limited {
                self.respect_rate_limit(&current_url).await;
            }

            let response = self
                .client
                .request(method.clone(), current_url.as_str())
                .send()
                .await
                .map_err(map_request_error)?;

            let status = response.status();
            if status.is_redirection() {
                if !self.config.follow_redirects {
                    return Err(UrlFetcherError::HttpStatus(
                        status.as_u16(),
                        format!("Failed to fetch URL: {original_url}"),
                    ));
                }

                if redirects_followed >= self.config.max_redirects {
                    return Err(UrlFetcherError::HttpStatus(
                        status.as_u16(),
                        format!("Too many redirects while fetching URL: {original_url}"),
                    ));
                }

                let Some(location) = response.headers().get(reqwest::header::LOCATION) else {
                    return Err(UrlFetcherError::HttpStatus(
                        status.as_u16(),
                        format!(
                            "Redirect response missing Location header for URL: {original_url}"
                        ),
                    ));
                };

                let location = location.to_str().map_err(|e| {
                    UrlFetcherError::InvalidUrl(format!("invalid redirect Location header: {e}"))
                })?;
                current_url = current_url.join(location).map_err(|e| {
                    UrlFetcherError::InvalidUrl(format!(
                        "invalid redirect target {location:?}: {e}"
                    ))
                })?;
                redirects_followed += 1;
                continue;
            }

            if !status.is_success() {
                return Err(UrlFetcherError::HttpStatus(
                    status.as_u16(),
                    format!("Failed to fetch URL: {original_url}"),
                ));
            }

            return Ok((response, current_url.to_string()));
        }
    }
}

/// Synchronous pre-flight check for a request target: the scheme must be
/// http(s), a host must be present, and an IP-literal host must not be a
/// blocked address. Domain hosts pass here and are vetted by [`vet_host`] —
/// at resolution time by [`GuardedResolver`] on a direct request, or by
/// `send_with_redirects` before the request when a proxy is configured.
fn check_target_url(url: &Url, allow_private: bool) -> Result<(), UrlFetcherError> {
    match url.scheme() {
        "http" | "https" => {}
        other => {
            return Err(UrlFetcherError::InvalidUrl(format!(
                "unsupported URL scheme: {other}"
            )));
        }
    }

    let ip = match url.host() {
        Some(Host::Domain(_)) => return Ok(()),
        Some(Host::Ipv4(ip)) => IpAddr::V4(ip),
        Some(Host::Ipv6(ip)) => IpAddr::V6(ip),
        None => {
            return Err(UrlFetcherError::InvalidUrl(format!(
                "URL is missing a host: {url}"
            )));
        }
    };

    if !allow_private && is_blocked_address(normalize_ip(ip)) {
        return Err(UrlFetcherError::InvalidUrl(format!(
            "URL targets a blocked address: {url}"
        )));
    }
    Ok(())
}

/// Vet failure from [`vet_host`]: the host could not be resolved, or one of
/// its addresses is blocked (also raised for a proxy host none of whose
/// addresses is allowed). Raised inside [`GuardedResolver`], it is
/// recovered from the reqwest error chain by [`map_request_error`]; either
/// way it surfaces as a non-retryable `InvalidUrl`, as Python's
/// `SSRFProtectionError` is terminal.
#[derive(Debug)]
struct BlockedHostError(String);

impl std::fmt::Display for BlockedHostError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.0)
    }
}

impl std::error::Error for BlockedHostError {}

/// Resolve `host` and vet every address it resolves to (IPv4-mapped IPv6
/// normalized first): a failed or empty lookup, or ANY blocked address
/// (private, loopback, link-local, …), rejects the host. Mirrors Python's
/// `validate_outbound_url` (topoteretes/cognee@351fc3274
/// cognee/tasks/web_scraper/ssrf_protection.py:196-208), messages included.
/// Returns the (normalized) addresses on success.
async fn vet_host(
    lookup: &HostLookup,
    host: &str,
    port: u16,
    allow_private: bool,
) -> Result<Vec<SocketAddr>, BlockedHostError> {
    let unresolved = || BlockedHostError(format!("Could not resolve URL host '{host}'."));
    let resolved: Vec<SocketAddr> = lookup(host.to_string(), port)
        .await
        .map_err(|_| unresolved())?
        .into_iter()
        .map(|addr| SocketAddr::new(normalize_ip(addr.ip()), addr.port()))
        .collect();
    if resolved.is_empty() {
        return Err(unresolved());
    }
    if !allow_private
        && let Some(blocked) = resolved.iter().find(|addr| is_blocked_address(addr.ip()))
    {
        return Err(BlockedHostError(format!(
            "URL host '{host}' resolves to a non-public address ({}) and is blocked.",
            blocked.ip()
        )));
    }
    Ok(resolved)
}

/// DNS resolver installed on the fetcher's client. reqwest calls it for two
/// kinds of name, told apart by `proxy_hosts`:
///
/// * **Target hosts** (a direct request's URL host): vetted through
///   [`vet_host`], and only the vetted addresses are connected to (no
///   DNS-rebinding window). A host with any blocked address is rejected
///   outright rather than filtered down to its allowed addresses, and a lookup
///   failure is a terminal `InvalidUrl` — both as Python's
///   `validate_outbound_url`. With a proxy in use the target is resolved by
///   the proxy instead and never reaches this resolver; `send_with_redirects`
///   vets it with the same rule before sending.
/// * **Proxy hosts**: [`env_proxies`] turns an `http://` proxy name into an IP
///   literal, which reqwest connects to without resolving, but an `https://`
///   proxy (or an `http://` one whose name did not resolve up front) keeps its
///   name and is resolved here. Python applies no SSRF check to the proxy at
///   all — `validate_outbound_url` vets only the target URL and httpx resolves
///   the `trust_env` proxy itself (topoteretes/cognee@351fc3274
///   cognee/tasks/web_scraper/default_url_crawler.py:98-100,
///   cognee/tasks/web_scraper/ssrf_protection.py:161-208). Proxy names keep
///   this resolver's earlier policy: blocked addresses are dropped and the
///   rest kept (rejected only when none is left), and a lookup failure stays a
///   retryable connection error. A target of the same name is unaffected: a
///   proxy is configured, so `send_with_redirects` has already vetted it.
struct GuardedResolver {
    allow_private: bool,
    lookup: HostLookup,
    /// Names of the configured proxies that reqwest resolves through here.
    proxy_hosts: HashSet<String>,
}

impl reqwest::dns::Resolve for GuardedResolver {
    fn resolve(&self, name: reqwest::dns::Name) -> reqwest::dns::Resolving {
        let host = name.as_str().to_string();
        let allow_private = self.allow_private;
        let lookup = self.lookup.clone();
        let is_proxy = self.proxy_hosts.contains(&host);
        Box::pin(async move {
            // reqwest overrides the port of whatever we return, so 0 is fine.
            if is_proxy {
                // An `io::Error` here surfaces as a retryable `HttpError`.
                let allowed: Vec<SocketAddr> = lookup(host.clone(), 0)
                    .await?
                    .into_iter()
                    .map(|addr| SocketAddr::new(normalize_ip(addr.ip()), addr.port()))
                    .filter(|addr| allow_private || !is_blocked_address(addr.ip()))
                    .collect();
                if allowed.is_empty() {
                    return Err(Box::new(BlockedHostError(format!(
                        "proxy host '{host}' did not resolve to any allowed address"
                    ))) as Box<_>);
                }
                return Ok(Box::new(allowed.into_iter()) as reqwest::dns::Addrs);
            }
            let allowed = vet_host(&lookup, &host, 0, allow_private)
                .await
                .map_err(|e| Box::new(e) as Box<dyn std::error::Error + Send + Sync>)?;
            Ok(Box::new(allowed.into_iter()) as reqwest::dns::Addrs)
        })
    }
}

/// The `HTTP_PROXY` / `HTTPS_PROXY` / `ALL_PROXY` proxies (either case,
/// honouring `NO_PROXY`), re-created with each proxy's host replaced by an IP
/// literal resolved here, once.
///
/// reqwest connects to a proxy through the client's resolver, so leaving the
/// proxy as a name would force [`GuardedResolver`] to either block a proxy on
/// a private address (the norm for corporate proxies) or exempt the proxy's
/// name — which also exempts a *target* of that name whenever `NO_PROXY`
/// routes it direct (`localhost` proxies with `NO_PROXY=localhost` are
/// common). An IP literal bypasses resolution, so neither compromise is
/// needed. `https://` proxies keep their name (an IP literal would break the
/// proxy's TLS certificate check), so [`GuardedResolver`] resolves them; the
/// returned [`ProxyEntry::host`] tells it which names are proxies.
#[allow(
    clippy::disallowed_methods,
    reason = "env-only by design: the standard HTTP(S)_PROXY / ALL_PROXY / NO_PROXY convention"
)]
fn env_proxies() -> Vec<ProxyEntry> {
    type Ctor = fn(Url) -> reqwest::Result<reqwest::Proxy>;
    let kinds: [(&str, Ctor); 3] = [
        ("http_proxy", reqwest::Proxy::http),
        ("https_proxy", reqwest::Proxy::https),
        ("all_proxy", reqwest::Proxy::all),
    ];
    let mut proxies = Vec::new();
    for (var, ctor) in kinds {
        let Some(value) = std::env::var(var)
            .or_else(|_| std::env::var(var.to_ascii_uppercase()))
            .ok()
            .filter(|v| !v.trim().is_empty())
        else {
            continue;
        };
        // Proxy URLs are often written without a scheme (`proxy:3128`).
        let Some(mut url) = Url::parse(&value)
            .ok()
            .filter(|u| u.has_host())
            .or_else(|| Url::parse(&format!("http://{value}")).ok())
        else {
            tracing::warn!(var, "ignoring unparseable proxy URL");
            continue;
        };
        if url.scheme() == "http"
            && let (Some(Host::Domain(host)), Some(port)) =
                (url.host(), url.port_or_known_default())
        {
            use std::net::ToSocketAddrs;
            match (host, port).to_socket_addrs().map(|mut addrs| addrs.next()) {
                Ok(Some(addr)) => {
                    let _ = url.set_ip_host(addr.ip());
                }
                _ => tracing::warn!(var, host, "could not resolve proxy host"),
            }
        }
        let host = match url.host() {
            Some(Host::Domain(host)) => Some(host.to_string()),
            _ => None,
        };
        match ctor(url) {
            Ok(proxy) => proxies.push(ProxyEntry {
                proxy: proxy.no_proxy(reqwest::NoProxy::from_env()),
                host,
            }),
            Err(e) => tracing::warn!(var, error = %e, "ignoring invalid proxy"),
        }
    }
    proxies
}

/// Convert a reqwest send error, turning a [`GuardedResolver`] rejection
/// (buried in the error's source chain) into a non-retryable `InvalidUrl`.
fn map_request_error(err: reqwest::Error) -> UrlFetcherError {
    let mut source: Option<&(dyn std::error::Error + 'static)> = std::error::Error::source(&err);
    while let Some(e) = source {
        if let Some(blocked) = e.downcast_ref::<BlockedHostError>() {
            return UrlFetcherError::InvalidUrl(blocked.to_string());
        }
        source = e.source();
    }
    UrlFetcherError::from(err)
}

/// The one SSRF address table, shared with repository clones
/// ([`crate::resolve_repo::is_blocked_ip`], Python `_is_blocked_ip`):
/// private, loopback, link-local, reserved, multicast, unspecified and
/// shared addresses, IPv4-mapped IPv6 decoded.
fn is_blocked_address(ip: IpAddr) -> bool {
    crate::resolve_repo::is_blocked_ip(ip)
}

fn normalize_ip(ip: IpAddr) -> IpAddr {
    match ip {
        IpAddr::V6(v6) => v6
            .to_ipv4_mapped()
            .map(IpAddr::V4)
            .unwrap_or(IpAddr::V6(v6)),
        IpAddr::V4(v4) => IpAddr::V4(v4),
    }
}

impl Default for UrlFetcher {
    fn default() -> Self {
        #[allow(clippy::expect_used, reason = "invariant is upheld by construction")]
        Self::new().expect("Failed to create default UrlFetcher")
    }
}

/// Retry predicate for HTTP fetch errors.
///
/// Retries on: 5xx, 429 (Too Many Requests), timeout, connection errors.
/// Does NOT retry on: other 4xx (client errors are not transient),
/// robots.txt disallowed, parse/URL errors.
fn should_retry(err: &UrlFetcherError) -> cognee_utils::RetryDecision {
    match err {
        UrlFetcherError::HttpStatus(status, _) => {
            if *status == 429 || *status >= 500 {
                cognee_utils::RetryDecision::Retry
            } else {
                cognee_utils::RetryDecision::Abort
            }
        }
        UrlFetcherError::Timeout(_) | UrlFetcherError::HttpError(_) => {
            // Timeouts and connection errors are transient.
            cognee_utils::RetryDecision::Retry
        }
        UrlFetcherError::RobotsDisallowed(_)
        | UrlFetcherError::InvalidUrl(_)
        | UrlFetcherError::ParseError(_)
        | UrlFetcherError::IoError(_) => cognee_utils::RetryDecision::Abort,
    }
}

#[cfg(test)]
#[allow(
    clippy::unwrap_used,
    clippy::expect_used,
    reason = "test code — panics are acceptable failures"
)]
mod tests {
    use super::*;

    fn parse(url: &str) -> Url {
        Url::parse(url).expect("test URL parses")
    }

    #[test]
    fn public_ip_literals_pass_the_target_check() {
        check_target_url(&parse("http://[2606:4700:4700::1111]/"), false)
            .expect("public IPv6 literal is allowed");
        check_target_url(&parse("https://1.1.1.1/"), false)
            .expect("public IPv4 literal is allowed");
    }

    #[test]
    fn blocked_ip_literals_fail_the_target_check() {
        for url in [
            "http://127.0.0.1:1234/",
            "http://10.0.0.1/",
            "http://169.254.169.254/latest/meta-data/",
            "http://100.64.0.1/",
            "http://[::1]/",
            "http://[::ffff:127.0.0.1]/",
            "http://[fd00::1]/",
        ] {
            let err = check_target_url(&parse(url), false).unwrap_err();
            assert!(
                matches!(err, UrlFetcherError::InvalidUrl(_)),
                "{url}: {err:?}"
            );
        }
        check_target_url(&parse("http://127.0.0.1/"), true).expect("allowed when opted in");
    }

    #[test]
    fn domains_and_schemes_in_the_target_check() {
        // Domains are vetted at resolution time, not here — no DNS in this check.
        check_target_url(&parse("http://localhost/"), false).expect("domain passes");
        let err = check_target_url(&parse("file:///etc/passwd"), false).unwrap_err();
        assert!(matches!(err, UrlFetcherError::InvalidUrl(_)));
    }

    /// A domain that resolves only to blocked addresses is rejected at
    /// connect time by `GuardedResolver`, surfaced as a terminal `InvalidUrl`
    /// (not a retried connection error).
    #[tokio::test]
    async fn domain_resolving_to_loopback_is_rejected_without_retry() {
        let fetcher = UrlFetcher::with_config(FetcherConfig {
            respect_robots_txt: false,
            ..FetcherConfig::default()
        })
        .expect("UrlFetcher::with_config");
        let started = Instant::now();
        let err = fetcher
            .fetch_with_metadata("http://localhost:1/")
            .await
            .unwrap_err();
        assert!(matches!(err, UrlFetcherError::InvalidUrl(_)), "{err:?}");
        // The retry schedule would add >= 1.5s of backoff.
        assert!(started.elapsed() < Duration::from_millis(1_000));
    }

    /// Fixed DNS table for the SSRF vet; unknown names fail to resolve.
    fn table_lookup(table: &[(&str, &[&str])]) -> HostLookup {
        let table: HashMap<String, Vec<IpAddr>> = table
            .iter()
            .map(|(name, ips)| {
                let ips = ips.iter().map(|ip| ip.parse().expect("test IP")).collect();
                (name.to_string(), ips)
            })
            .collect();
        let table = Arc::new(table);
        Arc::new(move |host: String, port: u16| {
            let table = table.clone();
            Box::pin(async move {
                table
                    .get(&host)
                    .map(|ips| ips.iter().map(|ip| SocketAddr::new(*ip, port)).collect())
                    .ok_or_else(|| std::io::Error::other(format!("no such host: {host}")))
            })
        })
    }

    /// Stand-in HTTP proxy on 127.0.0.1: answers every request with
    /// `response` and records each request line it receives.
    async fn fake_proxy(response: &'static str) -> (String, Arc<std::sync::Mutex<Vec<String>>>) {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let seen = Arc::new(std::sync::Mutex::new(Vec::new()));
        let seen_task = seen.clone();
        tokio::spawn(async move {
            while let Ok((mut sock, _)) = listener.accept().await {
                let seen = seen_task.clone();
                tokio::spawn(async move {
                    let mut buf = Vec::new();
                    let mut chunk = [0u8; 1024];
                    while !buf.windows(4).any(|w| w == b"\r\n\r\n") {
                        match sock.read(&mut chunk).await {
                            Ok(0) | Err(_) => return,
                            Ok(n) => buf.extend_from_slice(&chunk[..n]),
                        }
                    }
                    let text = String::from_utf8_lossy(&buf);
                    let line = text.lines().next().unwrap_or_default().to_string();
                    seen.lock().unwrap().push(line); // lock poison is unrecoverable
                    let _ = sock.write_all(response.as_bytes()).await;
                    let _ = sock.shutdown().await;
                });
            }
        });
        (format!("http://{addr}"), seen)
    }

    fn proxied_fetcher(proxy_url: &str, lookup: HostLookup, robots: bool) -> UrlFetcher {
        UrlFetcher::with_parts(
            FetcherConfig {
                respect_robots_txt: robots,
                crawl_delay: Duration::ZERO,
                ..FetcherConfig::default()
            },
            vec![ProxyEntry {
                proxy: reqwest::Proxy::http(proxy_url).expect("proxy URL"),
                host: None,
            }],
            lookup,
        )
        .expect("UrlFetcher::with_parts")
    }

    const OK_RESPONSE: &str = "HTTP/1.1 200 OK\r\nContent-Type: text/plain\r\nContent-Length: 2\r\nConnection: close\r\n\r\nok";

    /// SDK-2009: through a proxy, a domain resolving to a blocked address is
    /// rejected before anything reaches the proxy, terminally (no retries).
    #[tokio::test]
    async fn proxied_domain_resolving_to_private_address_is_rejected_before_the_proxy() {
        let (proxy, seen) = fake_proxy(OK_RESPONSE).await;
        let lookup = table_lookup(&[("internal.test", &["10.0.0.1"])]);
        for robots in [false, true] {
            let fetcher = proxied_fetcher(&proxy, lookup.clone(), robots);
            let started = Instant::now();
            let err = fetcher
                .fetch_with_metadata("http://internal.test/secret")
                .await
                .unwrap_err();
            assert!(
                matches!(&err, UrlFetcherError::InvalidUrl(m) if m.contains("10.0.0.1")),
                "robots={robots}: {err:?}"
            );
            assert!(started.elapsed() < Duration::from_millis(1_000));
        }
        // Neither the page nor the robots.txt probe leaked to the proxy.
        assert!(
            seen.lock().unwrap().is_empty(),
            "{:?}",
            seen.lock().unwrap()
        );
    }

    /// Any blocked address rejects the host, as in Python — even when another
    /// address is public — and an unresolvable name is terminal too.
    #[tokio::test]
    async fn proxied_mixed_or_unresolvable_domains_are_rejected() {
        let (proxy, seen) = fake_proxy(OK_RESPONSE).await;
        let lookup = table_lookup(&[("mixed.test", &["93.184.215.14", "::ffff:127.0.0.1"])]);
        let fetcher = proxied_fetcher(&proxy, lookup, false);
        let err = fetcher
            .fetch_with_metadata("http://mixed.test/")
            .await
            .unwrap_err();
        assert!(
            matches!(&err, UrlFetcherError::InvalidUrl(m) if m.contains("127.0.0.1")),
            "{err:?}"
        );
        let started = Instant::now();
        let err = fetcher
            .fetch_with_metadata("http://nowhere.test/")
            .await
            .unwrap_err();
        assert!(
            matches!(&err, UrlFetcherError::InvalidUrl(m) if m.contains("Could not resolve")),
            "{err:?}"
        );
        assert!(started.elapsed() < Duration::from_millis(1_000));
        assert!(
            seen.lock().unwrap().is_empty(),
            "{:?}",
            seen.lock().unwrap()
        );
    }

    /// Each redirect hop is vetted before it is handed to the proxy.
    #[tokio::test]
    async fn proxied_redirect_to_private_domain_is_rejected() {
        let (proxy, seen) = fake_proxy(
            "HTTP/1.1 302 Found\r\nLocation: http://internal.test/\r\nContent-Length: 0\r\nConnection: close\r\n\r\n",
        )
        .await;
        let lookup = table_lookup(&[
            ("public.test", &["93.184.215.14"]),
            ("internal.test", &["10.0.0.1"]),
        ]);
        let fetcher = proxied_fetcher(&proxy, lookup, false);
        let err = fetcher
            .fetch_with_metadata("http://public.test/")
            .await
            .unwrap_err();
        assert!(
            matches!(&err, UrlFetcherError::InvalidUrl(m) if m.contains("internal.test")),
            "{err:?}"
        );
        let seen = seen.lock().unwrap();
        assert_eq!(seen.len(), 1, "{seen:?}");
        assert!(seen[0].contains("public.test"), "{seen:?}");
    }

    /// A public domain still goes through the proxy.
    #[tokio::test]
    async fn proxied_public_domain_is_fetched_through_the_proxy() {
        let (proxy, seen) = fake_proxy(OK_RESPONSE).await;
        let lookup = table_lookup(&[("public.test", &["93.184.215.14"])]);
        let fetcher = proxied_fetcher(&proxy, lookup, false);
        let result = fetcher
            .fetch_with_metadata("http://public.test/page")
            .await
            .expect("public domain is fetched");
        assert_eq!(result.bytes, b"ok");
        assert_eq!(
            seen.lock().unwrap().as_slice(),
            ["GET http://public.test/page HTTP/1.1"]
        );
    }

    /// Direct path: `GuardedResolver` rejects a host when any address is
    /// blocked (Python parity) instead of connecting to the public one.
    #[tokio::test]
    async fn direct_domain_with_any_blocked_address_is_rejected() {
        let lookup = table_lookup(&[("mixed.test", &["93.184.215.14", "10.0.0.1"])]);
        let fetcher = UrlFetcher::with_parts(
            FetcherConfig {
                respect_robots_txt: false,
                timeout: Duration::from_secs(2),
                ..FetcherConfig::default()
            },
            Vec::new(),
            lookup,
        )
        .expect("UrlFetcher::with_parts");
        let err = fetcher
            .get_content_type("http://mixed.test:9/")
            .await
            .unwrap_err();
        assert!(
            matches!(&err, UrlFetcherError::InvalidUrl(m) if m.contains("10.0.0.1")),
            "{err:?}"
        );
        // A lookup failure is terminal, as Python's `SSRFProtectionError`.
        let err = fetcher
            .get_content_type("http://nowhere.test/")
            .await
            .unwrap_err();
        assert!(
            matches!(&err, UrlFetcherError::InvalidUrl(m) if m.contains("Could not resolve")),
            "{err:?}"
        );
    }

    /// An `https://` proxy keeps its hostname, which reqwest resolves through
    /// `GuardedResolver`. A lookup failure for the proxy is a retryable
    /// connection error, not a terminal `InvalidUrl` blaming the URL host:
    /// the target-host policy (Python's `validate_outbound_url`) does not
    /// apply to the proxy, which Python never vets.
    #[tokio::test]
    async fn unresolvable_https_proxy_hostname_is_a_retryable_error() {
        let lookup = table_lookup(&[("public.test", &["93.184.215.14"])]);
        let fetcher = UrlFetcher::with_parts(
            FetcherConfig {
                respect_robots_txt: false,
                timeout: Duration::from_secs(2),
                ..FetcherConfig::default()
            },
            vec![ProxyEntry {
                proxy: reqwest::Proxy::all("https://proxy.test:3128").expect("proxy URL"),
                host: Some("proxy.test".to_string()),
            }],
            lookup,
        )
        .expect("UrlFetcher::with_parts");
        let err = fetcher
            .get_content_type("http://public.test/")
            .await
            .unwrap_err();
        assert!(matches!(err, UrlFetcherError::HttpError(_)), "{err:?}");
        assert!(
            matches!(should_retry(&err), cognee_utils::RetryDecision::Retry),
            "{err:?}"
        );
    }

    /// Proxy names keep the resolver's earlier address policy: blocked
    /// addresses are dropped rather than rejecting the proxy, and a proxy
    /// with no allowed address left is refused (pre-existing behaviour).
    /// Target names get the strict any-blocked rule.
    #[tokio::test]
    async fn guarded_resolver_applies_the_target_policy_only_to_targets() {
        use reqwest::dns::Resolve;
        let resolver = GuardedResolver {
            allow_private: false,
            lookup: table_lookup(&[
                ("proxy.test", &["93.184.215.14", "10.0.0.1"]),
                ("mixed.test", &["93.184.215.14", "10.0.0.1"]),
                ("private-proxy.test", &["10.0.0.2"]),
            ]),
            proxy_hosts: ["proxy.test", "private-proxy.test", "gone-proxy.test"]
                .into_iter()
                .map(String::from)
                .collect(),
        };
        let resolve = |name: &str| resolver.resolve(name.parse().expect("DNS name"));

        let addrs: Vec<IpAddr> = resolve("proxy.test")
            .await
            .expect("mixed proxy host keeps its public address")
            .map(|a| a.ip())
            .collect();
        assert_eq!(addrs, ["93.184.215.14".parse::<IpAddr>().unwrap()]);

        let err = resolve("gone-proxy.test")
            .await
            .err()
            .expect("lookup fails");
        assert!(err.downcast_ref::<BlockedHostError>().is_none(), "{err}");

        let err = resolve("private-proxy.test").await.err().expect("refused");
        assert!(err.downcast_ref::<BlockedHostError>().is_some(), "{err}");

        let err = resolve("mixed.test").await.err().expect("target refused");
        assert!(err.to_string().contains("10.0.0.1"), "{err}");
    }

    /// The robots.txt probe must not consume the per-domain rate-limit slot,
    /// or the first page fetch of every domain waits out the crawl delay.
    #[tokio::test]
    async fn robots_probe_does_not_delay_the_first_fetch() {
        let mut server = mockito::Server::new_async().await;
        let _robots = server
            .mock("GET", "/robots.txt")
            .with_status(404)
            .create_async()
            .await;
        let _page = server
            .mock("GET", "/page")
            .with_body("ok")
            .create_async()
            .await;

        let fetcher = UrlFetcher::with_config(FetcherConfig {
            allow_private_hosts_for_tests: true,
            crawl_delay: Duration::from_secs(5),
            ..FetcherConfig::default()
        })
        .expect("UrlFetcher::with_config");
        let started = Instant::now();
        fetcher
            .fetch_with_metadata(&format!("{}/page", server.url()))
            .await
            .expect("fetch succeeds");
        assert!(started.elapsed() < Duration::from_secs(4));
    }
}
