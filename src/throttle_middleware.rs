use crate::{
    DriveCache,
    cache_middleware::{CacheBust, CacheBypass},
};
use async_trait::async_trait;
use http::{Extensions, HeaderMap};
use rand::RngExt;
use reqwest::{Request, Response};
use reqwest_middleware::{Error, Middleware, Next};
use std::sync::Arc;
use tokio::sync::Semaphore;
use tokio::time::{Duration, sleep};

/// Decides whether a failed attempt should be retried.
///
/// Implementations are installed on a [`ThrottlePolicy`] through
/// [`RetryOn::Custom`]. It is automatically implemented for [`RetryFn`], so a
/// plain closure can be used as well.
pub trait RetryPredicate: Send + Sync + std::fmt::Debug {
    /// Returns `true` if the attempt described by `result` should be retried.
    ///
    /// `result` is the outcome of the attempt: either a response (which may
    /// carry a non-success status code) or a transport error.
    fn should_retry(&self, result: &Result<Response, Error>) -> bool;
}

/// A [`RetryPredicate`] backed by a closure.
#[derive(Clone)]
pub struct RetryFn(Arc<dyn Fn(&Result<Response, Error>) -> bool + Send + Sync>);

impl RetryFn {
    /// Creates a new predicate from a closure.
    pub fn new(f: impl Fn(&Result<Response, Error>) -> bool + Send + Sync + 'static) -> Self {
        Self(Arc::new(f))
    }
}

impl std::fmt::Debug for RetryFn {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_tuple("RetryFn").finish_non_exhaustive()
    }
}

impl RetryPredicate for RetryFn {
    fn should_retry(&self, result: &Result<Response, Error>) -> bool {
        (self.0)(result)
    }
}

/// Controls which failed attempts are retried by [`DriveThrottleBackoff`].
#[derive(Clone, Debug, Default)]
pub enum RetryOn {
    /// Retry every non-success response and every transport error.
    #[default]
    AnyFailure,
    /// Retry only the attempts accepted by a custom [`RetryPredicate`].
    Custom(RetryFn),
}

impl RetryOn {
    fn should_retry(&self, result: &Result<Response, Error>) -> bool {
        match self {
            Self::AnyFailure => match result {
                Ok(response) => !response.status().is_success(),
                Err(_) => true,
            },
            Self::Custom(predicate) => predicate.should_retry(result),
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
    /// before retrying a response that carries the header.
    pub respect_retry_after: bool,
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
            base_delay_ms: 500,      // 500ms base delay between requests
            adaptive_jitter_ms: 250, // Add up to 250ms random jitter
            max_concurrent: 5,       // Allow up to 5 concurrent requests
            max_retries: 3,          // Retry failed requests up to 3 times
            retry_on: RetryOn::default(), // Retry any failure
            retry_backoff_ms: None,  // Back off using `base_delay_ms`
            respect_retry_after: true, // Honor `Retry-After` headers
        }
    }
}

impl ThrottlePolicy {
    /// Returns whether the failed attempt should be retried.
    fn should_retry(&self, result: &Result<Response, Error>) -> bool {
        self.retry_on.should_retry(result)
    }

    /// Computes the delay before the next retry.
    ///
    /// The exponential backoff starts at one backoff base (see
    /// [`Self::retry_backoff_ms`]) and doubles with every attempt, with up to
    /// [`Self::adaptive_jitter_ms`] of random jitter on top. A `retry_after`
    /// delay requested by the server extends the backoff to at least that long.
    fn backoff_duration(&self, attempt: u32, retry_after: Option<Duration>) -> Duration {
        let base = self.retry_backoff_ms.unwrap_or(self.base_delay_ms);
        let exponent = attempt.saturating_sub(1);
        let backoff = base.saturating_mul(2u64.saturating_pow(exponent));

        let mut rng = rand::rng();
        let jitter = rng.random_range(0..=self.adaptive_jitter_ms);
        let mut delay = Duration::from_millis(backoff.saturating_add(jitter));

        if let Some(retry_after) = retry_after {
            // `Retry-After` is a lower bound; keep jittering on top of it so
            // clients that were rate limited together do not retry in lockstep.
            delay = delay.max(retry_after.saturating_add(Duration::from_millis(jitter)));
        }

        delay
    }
}

/// Parses the delay requested by a `Retry-After` header.
///
/// Both forms defined by RFC 9110 are supported: a number of seconds
/// (`Retry-After: 120`) and an HTTP date (`Retry-After: Wed, 21 Oct 2015 07:28:00 GMT`).
/// Dates in the past yield a zero delay.
fn retry_after_delay(headers: &HeaderMap) -> Option<Duration> {
    let value = headers.get(http::header::RETRY_AFTER)?.to_str().ok()?.trim();

    if let Ok(seconds) = value.parse::<u64>() {
        return Some(Duration::from_secs(seconds));
    }

    // IMF-fixdate uses `GMT`, which some RFC 2822 parsers reject; normalize it.
    let normalized = value.replace(" GMT", " +0000");
    let date = jiff::fmt::rfc2822::parse(&normalized).ok()?;
    let delay = date.duration_since(&jiff::ZonedDateTime::now());
    Some(Duration::try_from(delay).unwrap_or_default())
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

        // Log if the permit is not immediately available
        if self.semaphore.available_permits() == 0 {
            tracing::debug!("Waiting for permit... ({} in use)", policy.max_concurrent);
        }

        // Acquire the permit and log when granted
        let permit = self
            .semaphore
            .acquire()
            .await
            .map_err(|e| Error::Middleware(e.into()))?;

        tracing::debug!(
            "Permit granted: {} ({} permits left)",
            cache_key,
            self.semaphore.available_permits()
        );

        // Hold the permit until this function completes
        let _permit_guard = permit;

        sleep(Duration::from_millis(policy.base_delay_ms)).await;

        let mut attempt = 0;

        loop {
            let req_clone = req.try_clone().expect("Request cloning failed");
            let result = next.clone().run(req_clone, extensions).await;

            if !policy.should_retry(&result) || attempt >= policy.max_retries {
                return result;
            }

            attempt += 1;

            let retry_after = if policy.respect_retry_after {
                match &result {
                    Ok(response) => retry_after_delay(response.headers()),
                    Err(_) => None,
                }
            } else {
                None
            };
            let backoff_duration = policy.backoff_duration(attempt as u32, retry_after);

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
    fn retry_after_parses_seconds() {
        let mut headers = HeaderMap::new();
        headers.insert(http::header::RETRY_AFTER, "120".parse().unwrap());

        assert_eq!(retry_after_delay(&headers), Some(Duration::from_secs(120)));
    }

    #[test]
    fn retry_after_parses_http_dates() {
        let date = jiff::ZonedDateTime::now() + jiff::SignedDuration::from_secs(120);
        let value = jiff::fmt::rfc2822::to_string(&date).unwrap();

        // RFC 2822 uses a numeric offset; IMF-fixdate (HTTP) uses `GMT`.
        for value in [value.clone(), value.replace("+0000", "GMT")] {
            let mut headers = HeaderMap::new();
            headers.insert(http::header::RETRY_AFTER, value.parse().unwrap());

            let delay = retry_after_delay(&headers).expect("date should parse");
            assert!(
                delay >= Duration::from_secs(110) && delay <= Duration::from_secs(120),
                "unexpected delay: {delay:?}"
            );
        }
    }

    #[test]
    fn retry_after_in_the_past_is_zero() {
        let date = jiff::ZonedDateTime::now() - jiff::SignedDuration::from_secs(120);
        let value = jiff::fmt::rfc2822::to_string(&date).unwrap();

        let mut headers = HeaderMap::new();
        headers.insert(http::header::RETRY_AFTER, value.parse().unwrap());

        assert_eq!(retry_after_delay(&headers), Some(Duration::ZERO));
    }

    #[test]
    fn retry_after_ignores_missing_or_invalid_values() {
        assert_eq!(retry_after_delay(&HeaderMap::new()), None);

        let mut headers = HeaderMap::new();
        headers.insert(http::header::RETRY_AFTER, "soon".parse().unwrap());
        assert_eq!(retry_after_delay(&headers), None);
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
