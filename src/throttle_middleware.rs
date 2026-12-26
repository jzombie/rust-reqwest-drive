use crate::{
    DriveCache,
    cache_middleware::{CacheBust, CacheBypass},
};
use async_trait::async_trait;
use http::{Extensions, HeaderMap, StatusCode};
use rand::RngExt;
use reqwest::{Request, Response};
use reqwest_middleware::{Error, Middleware, Next};
use std::sync::Arc;
use std::time::SystemTime;
use tokio::sync::Semaphore;
use tokio::time::{Duration, sleep};

/// Context passed to a [`RetryPredicate`] for a single failed attempt.
///
/// The predicate is only consulted for **failed** attempts: a response with a
/// non-2xx status, or a transport error. Successful (2xx) responses are
/// returned immediately and are never passed to a predicate.
#[derive(Debug)]
pub struct RetryContext<'a> {
    /// The request that was just attempted. Inspect its method (e.g.
    /// `request.method().is_idempotent()`) or headers such as
    /// `Idempotency-Key` before deciding that a retry is safe.
    pub request: &'a Request,
    /// Zero-based index of the attempt that just completed (`0` for the
    /// initial request, `1` for the first retry, and so on).
    pub attempt: usize,
    /// The configured maximum number of retries (`ThrottlePolicy::max_retries`).
    pub max_retries: usize,
    /// Outcome of the attempt: either a response (which may carry a
    /// non-success status code) or an error. `Err` carries a
    /// `reqwest_middleware::Error`: either a `reqwest` transport error
    /// (`Error::Reqwest`) or a downstream middleware failure
    /// (`Error::Middleware`).
    pub result: &'a Result<Response, Error>,
}

/// Decides whether a failed attempt should be retried.
///
/// Implementations are installed on a [`ThrottlePolicy`] with
/// [`RetryOn::custom`] (for a predicate type) or [`RetryOn::custom_fn`] (for
/// a closure). [`RetryFn`] adapts a closure into a `RetryPredicate`.
pub trait RetryPredicate: Send + Sync + std::fmt::Debug {
    /// Returns `true` if the failed attempt described by `ctx` should be
    /// retried. Never called for 2xx responses.
    fn should_retry(&self, ctx: &RetryContext<'_>) -> bool;
}

/// A [`RetryPredicate`] backed by a closure.
#[derive(Clone)]
pub struct RetryFn(Arc<dyn Fn(&RetryContext<'_>) -> bool + Send + Sync>);

impl RetryFn {
    /// Creates a new predicate from a closure.
    pub fn new(f: impl Fn(&RetryContext<'_>) -> bool + Send + Sync + 'static) -> Self {
        Self(Arc::new(f))
    }
}

impl std::fmt::Debug for RetryFn {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_tuple("RetryFn").finish_non_exhaustive()
    }
}

impl RetryPredicate for RetryFn {
    fn should_retry(&self, ctx: &RetryContext<'_>) -> bool {
        (self.0)(ctx)
    }
}

/// Controls which failed attempts are retried by [`DriveThrottleBackoff`].
#[derive(Clone, Default)]
pub enum RetryOn {
    /// Retry every non-success response and every transport error.
    #[default]
    AnyFailure,
    /// Retry only idempotent requests that fail transiently: transport
    /// errors, or responses with status `408`, `429`, `502`, `503`, or `504`.
    Transient,
    /// Retry only the attempts accepted by a custom [`RetryPredicate`].
    /// Prefer the [`RetryOn::custom`] / [`RetryOn::custom_fn`] constructors.
    Custom(Arc<dyn RetryPredicate>),
}

impl std::fmt::Debug for RetryOn {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::AnyFailure => f.write_str("AnyFailure"),
            Self::Transient => f.write_str("Transient"),
            Self::Custom(predicate) => f.debug_tuple("Custom").field(predicate).finish(),
        }
    }
}

impl RetryOn {
    /// Installs a custom [`RetryPredicate`] implementation.
    pub fn custom(predicate: impl RetryPredicate + 'static) -> Self {
        Self::Custom(Arc::new(predicate))
    }

    /// Installs a custom predicate from a closure.
    pub fn custom_fn(f: impl Fn(&RetryContext<'_>) -> bool + Send + Sync + 'static) -> Self {
        Self::Custom(Arc::new(RetryFn::new(f)))
    }

    fn should_retry(&self, ctx: &RetryContext<'_>) -> bool {
        // Documented contract: predicates (and the built-ins) only ever
        // decide about *failed* attempts. A 2xx response is returned as-is,
        // so a negative-filter predicate can never retry a success.
        if let Ok(response) = ctx.result
            && response.status().is_success()
        {
            return false;
        }

        match self {
            Self::AnyFailure => true,
            Self::Transient => {
                if !ctx.request.method().is_idempotent() {
                    return false;
                }
                match ctx.result {
                    // Local middleware failures are deterministic, not
                    // transient transport failures; do not retry them.
                    Err(Error::Middleware(_)) => false,
                    Err(Error::Reqwest(err)) => {
                        !(err.is_builder()
                            || err.is_redirect()
                            || err.is_status()
                            || err.is_decode())
                    }
                    Ok(response) => matches!(
                        response.status(),
                        StatusCode::REQUEST_TIMEOUT
                            | StatusCode::TOO_MANY_REQUESTS
                            | StatusCode::BAD_GATEWAY
                            | StatusCode::SERVICE_UNAVAILABLE
                            | StatusCode::GATEWAY_TIMEOUT
                    ),
                }
            }
            Self::Custom(predicate) => predicate.should_retry(ctx),
        }
    }
}

/// Defines the throttling and backoff behavior for handling HTTP requests.
///
/// This policy determines the **rate limiting strategy** used for outgoing requests,
/// including fixed delays, adaptive backoff, and retry settings.
#[derive(Clone, Debug)]
pub struct ThrottlePolicy {
    /// The base delay (in milliseconds) applied before making a request.
    ///
    /// This ensures a **minimum delay** between consecutive requests.
    pub base_delay_ms: u64,

    /// The maximum random jitter (in milliseconds) added to the backoff delay.
    ///
    /// This prevents synchronization issues when multiple clients are making requests,
    /// reducing the likelihood of rate-limit collisions. It is added to the
    /// exponential backoff and on top of any `Retry-After` delay.
    pub adaptive_jitter_ms: u64,

    /// The maximum number of concurrent requests allowed at any given time.
    ///
    /// This controls **parallel request execution**, ensuring that no more than
    /// `max_concurrent` requests are in-flight simultaneously.
    pub max_concurrent: usize,

    /// The maximum number of retries allowed in case of failed requests.
    ///
    /// If a request fails (e.g., due to a **server error or rate limiting**),
    /// it will be retried up to `max_retries` times with exponential backoff.
    pub max_retries: usize,

    /// Which failed attempts are eligible for a retry.
    ///
    /// Defaults to [`RetryOn::AnyFailure`], which retries every non-success
    /// response and every transport error. Use [`RetryOn::Custom`] to install
    /// a [`RetryPredicate`] that matches your client's error semantics.
    pub retry_on: RetryOn,

    /// The base delay (in milliseconds) for the exponential backoff between retries.
    ///
    /// The delay before the first retry is `retry_backoff_ms`, doubling for
    /// every subsequent retry. When `None`, [`Self::base_delay_ms`] is used.
    pub retry_backoff_ms: Option<u64>,

    /// Whether a `Retry-After` response header extends the backoff delay.
    ///
    /// When enabled (the default), the middleware waits at least as long as
    /// the server asked for (either a number of seconds or an HTTP date)
    /// before retrying. `Retry-After` is only honoured on `429` and `503`
    /// responses, and the delay is clamped to [`Self::max_retry_after_ms`].
    pub respect_retry_after: bool,

    /// Ceiling (in milliseconds) applied to the computed exponential
    /// backoff only. It does not cap a server-provided `Retry-After` delay
    /// (see [`Self::max_retry_after_ms`]), and jitter is added on top of
    /// the capped values.
    ///
    /// Defaults to `Some(60_000)`. An exponential backoff exceeding the
    /// ceiling is **clamped** to it, not treated as fatal. Set to `None` to
    /// disable the ceiling.
    pub max_backoff_ms: Option<u64>,

    /// Ceiling (in milliseconds) applied independently to a
    /// server-provided `Retry-After` delay. Jitter is added on top of the
    /// resulting delay.
    ///
    /// Defaults to `Some(60_000)`; delays above the ceiling are clamped to
    /// it. Set to `None` to honour `Retry-After` unbounded (regardless of
    /// [`Self::max_backoff_ms`], which caps only the exponential backoff).
    pub max_retry_after_ms: Option<u64>,
}

impl Default for ThrottlePolicy {
    /// Provides a sensible default throttling policy.
    ///
    /// This default configuration is suitable for most API use cases and includes:
    /// - A **base delay** of 500ms between requests.
    /// - A **random jitter** of up to 250ms to avoid synchronization issues.
    /// - A **maximum of 5 concurrent requests** to prevent excessive load.
    /// - A **maximum of 3 retries** for failed requests.
    ///
    /// # Returns
    ///
    /// A `ThrottlePolicy` instance with preconfigured defaults.
    fn default() -> Self {
        Self {
            base_delay_ms: 500,               // 500ms base delay between requests
            adaptive_jitter_ms: 250,          // Add up to 250ms random jitter
            max_concurrent: 5,                // Allow up to 5 concurrent requests
            max_retries: 3,                   // Retry failed requests up to 3 times
            retry_on: RetryOn::default(),     // Retry any failure
            retry_backoff_ms: None,           // Back off using `base_delay_ms`
            respect_retry_after: true,        // Honor `Retry-After` headers
            max_backoff_ms: Some(60_000),     // Clamp exponential backoff to 60s
            max_retry_after_ms: Some(60_000), // Clamp `Retry-After` to 60s
        }
    }
}

impl ThrottlePolicy {
    /// Creates a policy with the default values (see [`Self::default`]).
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// Sets [`Self::base_delay_ms`].
    #[must_use]
    pub fn with_base_delay_ms(mut self, base_delay_ms: u64) -> Self {
        self.base_delay_ms = base_delay_ms;
        self
    }

    /// Sets [`Self::adaptive_jitter_ms`].
    #[must_use]
    pub fn with_adaptive_jitter_ms(mut self, adaptive_jitter_ms: u64) -> Self {
        self.adaptive_jitter_ms = adaptive_jitter_ms;
        self
    }

    /// Sets [`Self::max_concurrent`].
    ///
    /// Note this only takes effect when the policy is used to construct a
    /// [`DriveThrottleBackoff`]; per-request overrides share the client's
    /// semaphore, whose size was fixed at construction.
    #[must_use]
    pub fn with_max_concurrent(mut self, max_concurrent: usize) -> Self {
        self.max_concurrent = max_concurrent;
        self
    }

    /// Sets [`Self::max_retries`].
    #[must_use]
    pub fn with_max_retries(mut self, max_retries: usize) -> Self {
        self.max_retries = max_retries;
        self
    }

    /// Sets [`Self::retry_on`].
    #[must_use]
    pub fn with_retry_on(mut self, retry_on: RetryOn) -> Self {
        self.retry_on = retry_on;
        self
    }

    /// Sets [`Self::retry_backoff_ms`]. Pass `None` to fall back to
    /// [`Self::base_delay_ms`].
    #[must_use]
    pub fn with_retry_backoff_ms(mut self, retry_backoff_ms: Option<u64>) -> Self {
        self.retry_backoff_ms = retry_backoff_ms;
        self
    }

    /// Sets [`Self::respect_retry_after`].
    #[must_use]
    pub fn with_respect_retry_after(mut self, respect_retry_after: bool) -> Self {
        self.respect_retry_after = respect_retry_after;
        self
    }

    /// Sets [`Self::max_backoff_ms`].
    #[must_use]
    pub fn with_max_backoff_ms(mut self, max_backoff_ms: Option<u64>) -> Self {
        self.max_backoff_ms = max_backoff_ms;
        self
    }

    /// Sets [`Self::max_retry_after_ms`].
    #[must_use]
    pub fn with_max_retry_after_ms(mut self, max_retry_after_ms: Option<u64>) -> Self {
        self.max_retry_after_ms = max_retry_after_ms;
        self
    }

    /// Returns whether the failed attempt described by `ctx` should be retried.
    fn should_retry(&self, ctx: &RetryContext<'_>) -> bool {
        self.retry_on.should_retry(ctx)
    }

    /// Computes the delay before the next retry.
    ///
    /// The exponential backoff starts at one backoff base (see
    /// [`Self::retry_backoff_ms`]) and doubles with every attempt. It is
    /// capped independently by [`Self::max_backoff_ms`], while a
    /// server-requested `retry_after` delay is capped independently by
    /// [`Self::max_retry_after_ms`]. The delay is the larger of the two
    /// capped values (the floor), plus up to [`Self::adaptive_jitter_ms`]
    /// of random jitter on top, so jitter is never stripped by a ceiling
    /// and clients do not retry in lockstep on a boundary.
    fn backoff_duration(&self, attempt: u32, retry_after: Option<Duration>) -> Duration {
        let base = self.retry_backoff_ms.unwrap_or(self.base_delay_ms);
        let exponent = attempt.saturating_sub(1);
        let raw_backoff = base.saturating_mul(2u64.saturating_pow(exponent));
        let capped_backoff = match self.max_backoff_ms {
            Some(cap) => raw_backoff.min(cap),
            None => raw_backoff,
        };

        let mut floor = Duration::from_millis(capped_backoff);
        if let Some(retry_after) = retry_after {
            let capped_retry_after = match self.max_retry_after_ms {
                Some(cap) => retry_after.min(Duration::from_millis(cap)),
                None => retry_after,
            };
            floor = floor.max(capped_retry_after);
        }

        let jitter = if self.adaptive_jitter_ms == 0 {
            0
        } else {
            rand::rng().random_range(0..=self.adaptive_jitter_ms)
        };

        floor.saturating_add(Duration::from_millis(jitter))
    }
}

/// Parses the delay requested by a `Retry-After` header.
///
/// Both forms defined by RFC 9110 are supported: a number of seconds
/// (`Retry-After: 120`) and an HTTP date (`Retry-After: Wed, 21 Oct 2015 07:28:00 GMT`).
/// Dates in the past yield a zero delay.
fn retry_after_delay(headers: &HeaderMap) -> Option<Duration> {
    retry_after_delay_at(headers, SystemTime::now())
}

/// [`retry_after_delay`] with an injectable `now`, for deterministic tests.
fn retry_after_delay_at(headers: &HeaderMap, now: SystemTime) -> Option<Duration> {
    let value = headers
        .get(http::header::RETRY_AFTER)?
        .to_str()
        .ok()?
        .trim();

    // RFC 9110 `delay-seconds = 1*DIGIT`: ASCII digits only. (`u64::from_str`
    // would also accept a leading `+`, which HTTP does not permit here.)
    if !value.is_empty() && value.bytes().all(|byte| byte.is_ascii_digit()) {
        let mut seconds: u64 = 0;
        for byte in value.bytes() {
            seconds = seconds
                .saturating_mul(10)
                .saturating_add(u64::from(byte - b'0'));
        }
        return Some(Duration::from_secs(seconds));
    }

    // HTTP-date (RFC 9110 §5.6.7): IMF-fixdate, RFC 850, and ANSI C
    // `asctime` formats, all in GMT. `httpdate` rejects non-GMT offsets.
    let date = httpdate::parse_http_date(value).ok()?;
    Some(date.duration_since(now).unwrap_or_default())
}

/// Implements a throttling and exponential backoff middleware for HTTP requests.
///
/// This middleware **limits request concurrency** and applies **adaptive delays**
/// between retries, helping to prevent rate-limiting issues when interacting
/// with APIs that enforce request quotas.
///
/// It can run in two modes:
/// - **Cache-aware mode** via [`DriveThrottleBackoff::new`], where cached requests can bypass throttling.
/// - **Throttle-only mode** via [`DriveThrottleBackoff::without_cache`], where all requests are throttled.
///
/// Requests are throttled using a **semaphore-based** approach, ensuring that
/// the maximum number of concurrent requests does not exceed `max_concurrent`.
///
/// If a request fails, it enters a **retry loop** where each retry is delayed
/// according to an **exponential backoff strategy**.
pub struct DriveThrottleBackoff {
    /// Semaphore controlling the maximum number of concurrent requests.
    semaphore: Arc<Semaphore>,

    /// Defines the backoff and throttling behavior.
    policy: ThrottlePolicy,

    /// Optional cache layer for detecting previously cached responses.
    cache: Option<Arc<DriveCache>>,
}

impl DriveThrottleBackoff {
    /// Creates a new `DriveThrottleBackoff` middleware with the specified throttling policy.
    ///
    /// # Arguments
    ///
    /// * `policy` - The throttling configuration defining concurrency limits, delays, and retry behavior.
    /// * `cache` - The shared cache instance used for **detecting previously cached requests**.
    ///
    /// # Returns
    ///
    /// A new instance of `DriveThrottleBackoff`.
    pub fn new(policy: ThrottlePolicy, cache: Arc<DriveCache>) -> Self {
        Self {
            semaphore: Arc::new(Semaphore::new(policy.max_concurrent)),
            policy,
            cache: Some(cache),
        }
    }

    /// Creates a new `DriveThrottleBackoff` middleware without any cache integration.
    ///
    /// In this mode, every request is throttled based on the configured policy,
    /// and no cache checks are performed.
    pub fn without_cache(policy: ThrottlePolicy) -> Self {
        Self {
            semaphore: Arc::new(Semaphore::new(policy.max_concurrent)),
            policy,
            cache: None,
        }
    }

    pub fn available_permits(&self) -> usize {
        self.semaphore.available_permits()
    }

    /// Returns the client-wide policy this middleware was constructed with.
    ///
    /// Clone it to build a per-request override that inherits the client's
    /// retry predicate, backoff, and caps, changing only the fields you mean
    /// to override, instead of `..ThrottlePolicy::default()`, which would
    /// silently reset those settings:
    ///
    /// ```ignore
    /// let mut policy = throttle.policy().clone();
    /// policy.max_retries = 1;
    /// request.extensions().insert(policy);
    /// ```
    pub fn policy(&self) -> &ThrottlePolicy {
        &self.policy
    }
}

#[async_trait]
impl Middleware for DriveThrottleBackoff {
    /// Handles throttling and retry logic for HTTP requests.
    ///
    /// This method:
    /// 1. **Optionally checks the cache**: In cache-aware mode, cached requests bypass throttling.
    /// 2. **Enforces concurrency limits**: Ensures no more than `max_concurrent` requests are in flight.
    /// 3. **Applies an initial delay** before sending the request.
    /// 4. **Retries failed requests**: Uses **exponential backoff** with jitter for failed requests.
    ///
    /// # Arguments
    ///
    /// * `req` - The incoming HTTP request.
    /// * `extensions` - A mutable reference to request extensions, used for tracking metadata.
    /// * `next` - The next middleware in the request chain.
    ///
    /// # Returns
    ///
    /// A `Result<Response, Error>` containing either:
    /// - A successfully processed response.
    /// - An error if the request failed after exhausting all retries.
    ///
    /// # Behavior
    ///
    /// - In cache-aware mode, if the request is **already cached**, the middleware immediately forwards it.
    /// - In throttle-only mode, cache checks are skipped.
    /// - If **throttling is required**, it waits according to the configured delay.
    /// - If a request fails, **exponential backoff** is applied before retrying.
    async fn handle(
        &self,
        req: Request,
        extensions: &mut Extensions,
        next: Next<'_>,
    ) -> Result<Response, Error> {
        let url = req.url().to_string();
        let bypass_cache = extensions
            .get::<CacheBypass>()
            .map(|flag| flag.0)
            .unwrap_or(false);
        let bust_cache = extensions
            .get::<CacheBust>()
            .map(|flag| flag.0)
            .unwrap_or(false);

        let cache_key = format!("{} {}", req.method(), url);

        if !bypass_cache
            && !bust_cache
            && let Some(cache) = &self.cache
        {
            if cache.is_cached(&req).await {
                tracing::debug!("Using cache for: {}", &cache_key);

                return next.run(req, extensions).await;
            } else {
                tracing::debug!("No cache found for: {}", &cache_key);
            }
        }

        // Use a custom throttle policy if provided, otherwise default to `self.policy`
        let custom_policy = extensions.get::<ThrottlePolicy>().cloned();
        let policy = custom_policy.unwrap_or_else(|| self.policy.clone()); // Use override if available

        // Permits below are held around dispatching an attempt (including
        // the initial `base_delay_ms` pacing sleep on the first attempt, so
        // concurrent callers cannot pay that delay in parallel and then
        // burst), but never across a backoff sleep, so sleeping retries
        // cannot starve the shared concurrency pool.
        let mut req = Some(req);
        let mut attempt = 0usize;

        loop {
            // Never clone on the terminal attempt, and never panic on a
            // non-cloneable (streaming) body: dispatch the owned request
            // exactly once and return its result without retrying.
            let is_terminal = attempt >= policy.max_retries;
            let (owned_req, consumed_request) = if is_terminal {
                (req.take().expect("request already consumed"), true)
            } else {
                match req.as_ref().expect("request already consumed").try_clone() {
                    Some(cloned) => (cloned, false),
                    None => (req.take().expect("request already consumed"), true),
                }
            };

            if self.semaphore.available_permits() == 0 {
                tracing::debug!(
                    "Waiting for permit... ({} in use)",
                    self.policy.max_concurrent
                );
            }
            let result = {
                let _permit = self
                    .semaphore
                    .acquire()
                    .await
                    .map_err(|e| Error::Middleware(e.into()))?;
                tracing::debug!(
                    "Permit granted: {} ({} permits left)",
                    cache_key,
                    self.semaphore.available_permits()
                );
                if attempt == 0 && policy.base_delay_ms > 0 {
                    sleep(Duration::from_millis(policy.base_delay_ms)).await;
                }
                // Permit is dropped at the end of this block, before any
                // retry predicate evaluation or backoff sleep.
                next.clone().run(owned_req, extensions).await
            };

            if consumed_request {
                return result;
            }

            let ctx = RetryContext {
                request: req.as_ref().expect("request already consumed"),
                attempt,
                max_retries: policy.max_retries,
                result: &result,
            };
            if !policy.should_retry(&ctx) {
                return result;
            }

            attempt += 1;

            // `Retry-After` is only meaningful (and only honoured) for
            // rate-limit / service-unavailable responses; it is clamped in
            // `backoff_duration` via `max_retry_after_ms` / `max_backoff_ms`.
            let retry_after = if policy.respect_retry_after {
                match &result {
                    Ok(response)
                        if matches!(
                            response.status(),
                            StatusCode::TOO_MANY_REQUESTS | StatusCode::SERVICE_UNAVAILABLE
                        ) =>
                    {
                        retry_after_delay(response.headers())
                    }
                    _ => None,
                }
            } else {
                None
            };
            let backoff_duration =
                policy.backoff_duration(u32::try_from(attempt).unwrap_or(u32::MAX), retry_after);

            tracing::debug!(
                "Retry {}/{} for URL {} after {} ms",
                attempt,
                policy.max_retries,
                url,
                backoff_duration.as_millis()
            );

            sleep(backoff_duration).await;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use reqwest_middleware::ClientBuilder;

    #[test]
    fn throttle_policy_default_values_are_stable() {
        let policy = ThrottlePolicy::default();

        assert_eq!(policy.base_delay_ms, 500);
        assert_eq!(policy.adaptive_jitter_ms, 250);
        assert_eq!(policy.max_concurrent, 5);
        assert_eq!(policy.max_retries, 3);
        assert!(matches!(policy.retry_on, RetryOn::AnyFailure));
        assert_eq!(policy.retry_backoff_ms, None);
        assert!(policy.respect_retry_after);
        assert_eq!(policy.max_backoff_ms, Some(60_000));
        assert_eq!(policy.max_retry_after_ms, Some(60_000));
    }

    #[test]
    fn throttle_policy_builders_set_each_field() {
        let policy = ThrottlePolicy::new()
            .with_base_delay_ms(11)
            .with_adaptive_jitter_ms(22)
            .with_max_concurrent(33)
            .with_max_retries(44)
            .with_retry_on(RetryOn::Transient)
            .with_retry_backoff_ms(Some(55))
            .with_respect_retry_after(false)
            .with_max_backoff_ms(Some(66))
            .with_max_retry_after_ms(None);

        assert_eq!(policy.base_delay_ms, 11);
        assert_eq!(policy.adaptive_jitter_ms, 22);
        assert_eq!(policy.max_concurrent, 33);
        assert_eq!(policy.max_retries, 44);
        assert!(matches!(policy.retry_on, RetryOn::Transient));
        assert_eq!(policy.retry_backoff_ms, Some(55));
        assert!(!policy.respect_retry_after);
        assert_eq!(policy.max_backoff_ms, Some(66));
        assert_eq!(policy.max_retry_after_ms, None);

        // `None` backoff base falls back to `base_delay_ms` again.
        let policy = policy.with_retry_backoff_ms(None);
        assert_eq!(policy.retry_backoff_ms, None);
    }

    #[test]
    fn retry_types_debug_formatting() {
        assert_eq!(format!("{:?}", RetryOn::AnyFailure), "AnyFailure");
        assert_eq!(format!("{:?}", RetryOn::Transient), "Transient");
        assert_eq!(format!("{:?}", RetryFn::new(|_| true)), "RetryFn(..)");

        let custom = format!("{:?}", RetryOn::custom_fn(|_| true));
        assert!(custom.contains("Custom"), "unexpected Debug: {custom}");
        assert!(custom.contains("RetryFn"), "unexpected Debug: {custom}");
    }

    #[test]
    fn backoff_starts_at_one_base_and_doubles() {
        let policy = ThrottlePolicy {
            adaptive_jitter_ms: 0,
            retry_backoff_ms: Some(100),
            ..ThrottlePolicy::default()
        };

        assert_eq!(policy.backoff_duration(1, None), Duration::from_millis(100));
        assert_eq!(policy.backoff_duration(2, None), Duration::from_millis(200));
        assert_eq!(policy.backoff_duration(3, None), Duration::from_millis(400));
    }

    #[test]
    fn backoff_defaults_to_base_delay() {
        let policy = ThrottlePolicy {
            base_delay_ms: 50,
            adaptive_jitter_ms: 0,
            ..ThrottlePolicy::default()
        };

        assert_eq!(policy.backoff_duration(1, None), Duration::from_millis(50));
        assert_eq!(policy.backoff_duration(2, None), Duration::from_millis(100));
    }

    #[test]
    fn retry_after_extends_but_never_shortens_backoff() {
        let policy = ThrottlePolicy {
            base_delay_ms: 500,
            adaptive_jitter_ms: 0,
            ..ThrottlePolicy::default()
        };

        assert_eq!(
            policy.backoff_duration(1, Some(Duration::from_secs(3))),
            Duration::from_secs(3)
        );
        assert_eq!(
            policy.backoff_duration(2, Some(Duration::from_millis(1))),
            Duration::from_millis(1000)
        );
    }

    #[test]
    fn retry_after_is_jittered() {
        let policy = ThrottlePolicy {
            adaptive_jitter_ms: 100,
            ..ThrottlePolicy::default()
        };

        let delay = policy.backoff_duration(1, Some(Duration::from_secs(10)));
        assert!(
            delay >= Duration::from_secs(10) && delay <= Duration::from_millis(10_100),
            "unexpected delay: {delay:?}"
        );
    }

    #[test]
    fn backoff_is_capped_by_max_backoff_ms() {
        let policy = ThrottlePolicy {
            base_delay_ms: 1_000,
            adaptive_jitter_ms: 0,
            max_backoff_ms: Some(2_500),
            ..ThrottlePolicy::default()
        };

        // Exponential growth saturates instead of overflowing, then clamps.
        assert_eq!(
            policy.backoff_duration(10, None),
            Duration::from_millis(2_500)
        );
        assert_eq!(
            policy.backoff_duration(u32::MAX, None),
            Duration::from_millis(2_500)
        );
    }

    #[test]
    fn retry_after_is_clamped_to_max_retry_after_ms() {
        let policy = ThrottlePolicy {
            base_delay_ms: 0,
            adaptive_jitter_ms: 0,
            max_backoff_ms: None,
            max_retry_after_ms: Some(1_000),
            ..ThrottlePolicy::default()
        };

        assert_eq!(
            policy.backoff_duration(1, Some(Duration::from_secs(3_600))),
            Duration::from_millis(1_000)
        );
    }

    #[test]
    fn max_backoff_ms_does_not_clobber_unbounded_retry_after() {
        // `max_backoff_ms` caps only the exponential backoff, so with
        // `max_retry_after_ms: None` a 1h `Retry-After` is preserved intact
        // even though `max_backoff_ms` is only 500ms.
        let policy = ThrottlePolicy {
            base_delay_ms: 0,
            adaptive_jitter_ms: 0,
            max_backoff_ms: Some(500),
            max_retry_after_ms: None,
            ..ThrottlePolicy::default()
        };

        assert_eq!(
            policy.backoff_duration(1, Some(Duration::from_secs(3_600))),
            Duration::from_secs(3_600)
        );
    }

    #[test]
    fn jitter_is_added_on_top_of_capped_retry_after_floor() {
        let policy = ThrottlePolicy {
            base_delay_ms: 0,
            adaptive_jitter_ms: 100,
            max_retry_after_ms: Some(1_000),
            ..ThrottlePolicy::default()
        };

        let delay = policy.backoff_duration(1, Some(Duration::from_secs(3_600)));
        assert!(
            delay >= Duration::from_millis(1_000) && delay <= Duration::from_millis(1_100),
            "unexpected delay: {delay:?}"
        );
    }

    #[test]
    fn retry_after_parses_seconds() {
        let mut headers = HeaderMap::new();
        headers.insert(http::header::RETRY_AFTER, "120".parse().unwrap());

        assert_eq!(retry_after_delay(&headers), Some(Duration::from_secs(120)));
    }

    #[test]
    fn retry_after_parses_all_http_date_formats() {
        // 784111777 == Sun, 06 Nov 1994 08:49:37 GMT (the RFC example).
        // `now` is injected, so this is exact rather than wall-clock dependent.
        let target = std::time::UNIX_EPOCH + Duration::from_secs(784_111_777);
        let now = target - Duration::from_secs(120);

        for value in [
            "Sun, 06 Nov 1994 08:49:37 GMT",  // IMF-fixdate
            "Sunday, 06-Nov-94 08:49:37 GMT", // RFC 850 date
            "Sun Nov  6 08:49:37 1994",       // ANSI C asctime date
        ] {
            let mut headers = HeaderMap::new();
            headers.insert(http::header::RETRY_AFTER, value.parse().unwrap());

            assert_eq!(
                retry_after_delay_at(&headers, now),
                Some(Duration::from_secs(120)),
                "value: {value}"
            );
        }
    }

    #[test]
    fn retry_after_in_the_past_is_zero() {
        let now = std::time::UNIX_EPOCH + Duration::from_secs(784_111_777);
        let mut headers = HeaderMap::new();
        headers.insert(
            http::header::RETRY_AFTER,
            "Sun, 06 Nov 1994 08:48:37 GMT".parse().unwrap(),
        );

        assert_eq!(retry_after_delay_at(&headers, now), Some(Duration::ZERO));
    }

    #[test]
    fn retry_after_ignores_missing_or_invalid_values() {
        assert_eq!(retry_after_delay(&HeaderMap::new()), None);

        // "`+120` is not `1*DIGIT`" (RFC 9110 delay-seconds), and a numeric
        // offset is not a valid HTTP-date (GMT only).
        for value in ["soon", "+120", "Sun, 06 Nov 1994 08:49:37 +0000", ""] {
            let mut headers = HeaderMap::new();
            headers.insert(http::header::RETRY_AFTER, value.parse().unwrap());
            assert_eq!(retry_after_delay(&headers), None, "value: {value:?}");
        }

        // A header value that is not visible ASCII fails `to_str()` and is
        // likewise ignored rather than causing an error.
        let mut headers = HeaderMap::new();
        headers.insert(
            http::header::RETRY_AFTER,
            http::HeaderValue::from_bytes(&[0xff]).unwrap(),
        );
        assert_eq!(retry_after_delay(&headers), None);
    }

    #[test]
    fn retry_after_huge_digit_string_saturates() {
        let mut headers = HeaderMap::new();
        headers.insert(
            http::header::RETRY_AFTER,
            "999999999999999999999999999999".parse().unwrap(),
        );

        assert_eq!(
            retry_after_delay(&headers),
            Some(Duration::from_secs(u64::MAX))
        );
    }

    fn response_with_status(status: u16) -> Response {
        Response::from(http::Response::builder().status(status).body("").unwrap())
    }

    fn request_with_method(method: reqwest::Method) -> Request {
        Request::new(
            method,
            "https://example.test/".parse::<reqwest::Url>().unwrap(),
        )
    }

    #[test]
    fn success_is_never_retried_or_passed_to_custom_predicate() {
        #[derive(Debug)]
        struct Always;

        impl RetryPredicate for Always {
            fn should_retry(&self, _ctx: &RetryContext<'_>) -> bool {
                true
            }
        }

        let request = request_with_method(reqwest::Method::GET);
        let result = Ok(response_with_status(200));
        let ctx = RetryContext {
            request: &request,
            attempt: 0,
            max_retries: 3,
            result: &result,
        };

        assert!(!RetryOn::custom(Always).should_retry(&ctx));
        assert!(!RetryOn::AnyFailure.should_retry(&ctx));
        assert!(!RetryOn::Transient.should_retry(&ctx));

        // The same predicate *is* consulted (and obeyed) for a failure.
        let failed = Ok(response_with_status(500));
        let failure_ctx = RetryContext {
            request: &request,
            attempt: 0,
            max_retries: 3,
            result: &failed,
        };
        assert!(RetryOn::custom(Always).should_retry(&failure_ctx));
    }

    #[test]
    fn custom_predicate_receives_request_and_attempt() {
        #[derive(Debug)]
        struct Recorded;

        impl RetryPredicate for Recorded {
            fn should_retry(&self, ctx: &RetryContext<'_>) -> bool {
                assert_eq!(ctx.attempt, 0);
                assert_eq!(ctx.max_retries, 3);
                ctx.request.method() == reqwest::Method::GET
            }
        }

        let request = request_with_method(reqwest::Method::GET);
        let result = Ok(response_with_status(404));
        let ctx = RetryContext {
            request: &request,
            attempt: 0,
            max_retries: 3,
            result: &result,
        };

        assert!(RetryOn::custom(Recorded).should_retry(&ctx));
    }

    #[test]
    fn transient_retries_only_idempotent_transient_failures() {
        for (method, status, expected) in [
            (reqwest::Method::GET, 503, true),
            (reqwest::Method::PUT, 429, true),
            (reqwest::Method::DELETE, 502, true),
            (reqwest::Method::GET, 500, false),
            (reqwest::Method::GET, 404, false),
            (reqwest::Method::POST, 503, false),
            (reqwest::Method::PATCH, 503, false),
        ] {
            let request = request_with_method(method.clone());
            let result = Ok(response_with_status(status));
            let ctx = RetryContext {
                request: &request,
                attempt: 0,
                max_retries: 3,
                result: &result,
            };

            assert_eq!(
                RetryOn::Transient.should_retry(&ctx),
                expected,
                "{method} {status}"
            );
        }
    }

    #[test]
    fn transient_does_not_retry_middleware_errors() {
        let request = request_with_method(reqwest::Method::GET);
        let result = Err(Error::Middleware(
            std::io::Error::other("middleware failure").into(),
        ));
        let ctx = RetryContext {
            request: &request,
            attempt: 0,
            max_retries: 3,
            result: &result,
        };

        assert!(!RetryOn::Transient.should_retry(&ctx));
    }

    #[tokio::test]
    async fn transient_does_not_retry_builder_or_status_errors() {
        let request = request_with_method(reqwest::Method::GET);

        // A request-builder failure (invalid header value) is deterministic.
        let builder_error = reqwest::Client::new()
            .get("https://example.test/")
            .header("x-test", "bad\nvalue")
            .build()
            .unwrap_err();
        assert!(builder_error.is_builder(), "{builder_error:?}");
        let result = Err(Error::Reqwest(builder_error));
        let ctx = RetryContext {
            request: &request,
            attempt: 0,
            max_retries: 3,
            result: &result,
        };
        assert!(!RetryOn::Transient.should_retry(&ctx));

        // A status error (produced by `error_for_status`) is likewise not a
        // transient transport failure.
        let status_error = response_with_status(500).error_for_status().unwrap_err();
        assert!(status_error.is_status(), "{status_error:?}");
        let result = Err(Error::Reqwest(status_error));
        let ctx = RetryContext {
            request: &request,
            attempt: 0,
            max_retries: 3,
            result: &result,
        };
        assert!(!RetryOn::Transient.should_retry(&ctx));
    }

    #[tokio::test]
    async fn closed_semaphore_returns_middleware_error() {
        let throttle = Arc::new(DriveThrottleBackoff::without_cache(ThrottlePolicy {
            base_delay_ms: 1,
            adaptive_jitter_ms: 0,
            max_concurrent: 1,
            max_retries: 0,
            ..ThrottlePolicy::default()
        }));

        // Force semaphore acquire to fail so we cover the map_err path.
        throttle.semaphore.close();

        let client = ClientBuilder::new(reqwest::Client::new())
            .with_arc(throttle)
            .build();

        let error = client
            .get("https://example.test/closed-semaphore")
            .send()
            .await
            .expect_err("closed semaphore should return middleware error");

        assert!(
            matches!(error, reqwest_middleware::Error::Middleware(_)),
            "expected middleware error variant, got: {:?}",
            error
        );
    }
}
