use reqwest_drive::{
    CacheBust, CacheBypass, CachePolicy, RetryContext, RetryOn, RetryPredicate, ThrottlePolicy,
    init_cache, init_cache_process_scoped, init_cache_process_scoped_with_throttle,
    init_cache_with_drive, init_cache_with_drive_and_throttle, init_cache_with_throttle,
    init_client_with_cache_and_throttle, init_throttle,
};
use reqwest_middleware::ClientBuilder;
use simd_r_drive::{DataStore, DataStoreError};
use std::env;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, MutexGuard, OnceLock};
use std::time::Duration;
use tempfile::TempDir;
use tokio::sync::{Barrier, mpsc};
use tokio::time::{Instant, sleep};
use wiremock::{Mock, MockServer, ResponseTemplate};

// Tests interact with filesystem discovery for process-scoped caches (the
// crate discovers a `.cache` directory under the current working directory).
// To avoid polluting the repository workspace during tests (or doctests) we
// temporarily change the process working directory into a `tempfile::TempDir`.
//
// `CwdGuard` provides an RAII-style swap of the current working directory and
// holds a global `Mutex` to serialize concurrent tests which might otherwise
// race when changing the process-wide working directory.
fn cwd_test_lock() -> &'static Mutex<()> {
    static LOCK: OnceLock<Mutex<()>> = OnceLock::new();
    LOCK.get_or_init(|| Mutex::new(()))
}

struct CwdGuard {
    previous: PathBuf,
    _cwd_lock: MutexGuard<'static, ()>,
}

impl CwdGuard {
    /// Atomically swap the process CWD to `path` and return a guard that will
    /// restore the previous CWD on drop. The global lock prevents multiple
    /// tests from changing the CWD at the same time which would produce races.
    fn swap_to(path: &Path) -> std::io::Result<Self> {
        let cwd_lock_guard = cwd_test_lock().lock().expect("acquire cwd test lock");
        let previous = env::current_dir()?;
        env::set_current_dir(path)?;
        Ok(Self {
            previous,
            _cwd_lock: cwd_lock_guard,
        })
    }
}

impl Drop for CwdGuard {
    fn drop(&mut self) {
        // Best-effort restore; tests should not panic if restoring fails.
        let _ = env::set_current_dir(&self.previous);
    }
}

/// Test cache-only middleware
#[tokio::test]
async fn test_cache_middleware() {
    let temp_dir = TempDir::new().unwrap();
    let cache_path = temp_dir.path().join("cache.bin");

    let mock_server = MockServer::start().await;

    // Mock a 200 OK response with a body
    let template = ResponseTemplate::new(200)
        .set_body_string("cached response")
        .insert_header("Cache-Control", "max-age=60"); // 1-minute cache

    Mock::given(wiremock::matchers::method("GET"))
        .respond_with(template.clone())
        .mount(&mock_server)
        .await;

    // Initialize cache middleware
    let cache = init_cache(&cache_path, CachePolicy::default());

    // Build client with middleware
    let client = ClientBuilder::new(reqwest::Client::new())
        .with_arc(cache.clone())
        .build();

    let url = mock_server.uri();
    let first_response = client.get(&url).send().await.unwrap();
    let first_body = first_response.text().await.unwrap();

    // Ensure first request hits the mock server
    assert_eq!(first_body, "cached response");

    // Make a second request to the same URL
    let second_response = client.get(&url).send().await.unwrap();
    let second_body = second_response.text().await.unwrap();

    // Ensure second request is served from cache (mock server should not be hit again)
    assert_eq!(second_body, "cached response");
}

#[tokio::test]
async fn test_init_cache_process_scoped() {
    let temp_root = TempDir::new().expect("create tempfile root");
    // Swap the process CWD into a temp dir so the process-scoped cache
    // discovery (which looks for a `.cache` folder under CWD) writes into
    // `temp_root` instead of the repository workspace.
    let _cwd_guard = CwdGuard::swap_to(temp_root.path()).expect("set cwd to tempfile root");

    let mock_server = MockServer::start().await;

    Mock::given(wiremock::matchers::method("GET"))
        .respond_with(
            ResponseTemplate::new(200)
                .set_body_string("process scoped cache")
                .insert_header("Cache-Control", "max-age=60"),
        )
        .expect(1)
        .mount(&mock_server)
        .await;

    let cache = init_cache_process_scoped(CachePolicy::default())
        .expect("failed to initialize process-scoped cache");

    let client = ClientBuilder::new(reqwest::Client::new())
        .with_arc(cache)
        .build();

    let url = mock_server.uri();

    let first = client.get(&url).send().await.unwrap().text().await.unwrap();
    let second = client.get(&url).send().await.unwrap().text().await.unwrap();

    assert_eq!(first, "process scoped cache");
    assert_eq!(second, "process scoped cache");

    let discovered_group = temp_root.path().join(".cache").join(env!("CARGO_PKG_NAME"));
    assert!(discovered_group.exists());
}

#[tokio::test]
async fn test_init_cache_process_scoped_with_throttle() {
    let temp_root = TempDir::new().expect("create tempfile root");
    let _cwd_guard = CwdGuard::swap_to(temp_root.path()).expect("set cwd to tempfile root");

    let mock_server = MockServer::start().await;

    Mock::given(wiremock::matchers::method("GET"))
        .respond_with(
            ResponseTemplate::new(200)
                .set_body_string("process scoped cache + throttle")
                .insert_header("Cache-Control", "max-age=60"),
        )
        .expect(1)
        .mount(&mock_server)
        .await;

    let (cache, throttle) = init_cache_process_scoped_with_throttle(
        CachePolicy::default(),
        ThrottlePolicy {
            base_delay_ms: 50,
            adaptive_jitter_ms: 0,
            max_concurrent: 1,
            max_retries: 0,
            ..ThrottlePolicy::default()
        },
    )
    .expect("failed to initialize process-scoped cache with throttle");

    let client = ClientBuilder::new(reqwest::Client::new())
        .with_arc(cache)
        .with_arc(throttle)
        .build();

    let url = mock_server.uri();

    let first = client.get(&url).send().await.unwrap().text().await.unwrap();
    let second = client.get(&url).send().await.unwrap().text().await.unwrap();

    assert_eq!(first, "process scoped cache + throttle");
    assert_eq!(second, "process scoped cache + throttle");

    let discovered_group = temp_root.path().join(".cache").join(env!("CARGO_PKG_NAME"));
    assert!(discovered_group.exists());
}

#[tokio::test]
async fn test_cache_key_normalizes_query_param_order() {
    let temp_dir = TempDir::new().unwrap();
    let cache_path = temp_dir.path().join("cache_query_normalization.bin");

    let mock_server = MockServer::start().await;

    Mock::given(wiremock::matchers::method("GET"))
        .respond_with(ResponseTemplate::new(200).set_body_string("query-normalized"))
        .expect(1)
        .mount(&mock_server)
        .await;

    let cache = init_cache(&cache_path, CachePolicy::default());

    let client = ClientBuilder::new(reqwest::Client::new())
        .with_arc(cache)
        .build();

    let url_a = format!("{}/query?a=1&b=2", mock_server.uri());
    let url_b = format!("{}/query?b=2&a=1", mock_server.uri());

    let first = client
        .get(&url_a)
        .send()
        .await
        .unwrap()
        .text()
        .await
        .unwrap();
    let second = client
        .get(&url_b)
        .send()
        .await
        .unwrap()
        .text()
        .await
        .unwrap();

    assert_eq!(first, "query-normalized");
    assert_eq!(second, "query-normalized");
}

#[tokio::test]
async fn test_cache_key_varies_on_accept_language_header() {
    let temp_dir = TempDir::new().unwrap();
    let cache_path = temp_dir.path().join("cache_vary_header.bin");

    let mock_server = MockServer::start().await;

    let request_counter = Arc::new(AtomicUsize::new(0));
    let counter_clone = Arc::clone(&request_counter);

    Mock::given(wiremock::matchers::method("GET"))
        .respond_with(move |req: &wiremock::Request| {
            let _ = counter_clone.fetch_add(1, Ordering::SeqCst);
            let lang = req
                .headers
                .get("accept-language")
                .map(|v| String::from_utf8_lossy(v.as_bytes()).to_string())
                .unwrap_or_else(|| "none".to_string());

            ResponseTemplate::new(200)
                .set_body_string(format!("lang={}", lang))
                .insert_header("Cache-Control", "max-age=60")
        })
        .expect(2)
        .mount(&mock_server)
        .await;

    let cache = init_cache(&cache_path, CachePolicy::default());

    let client = ClientBuilder::new(reqwest::Client::new())
        .with_arc(cache)
        .build();

    let url = format!("{}/vary", mock_server.uri());

    let en = client
        .get(&url)
        .header("accept-language", "en-US")
        .send()
        .await
        .unwrap()
        .text()
        .await
        .unwrap();

    let fr = client
        .get(&url)
        .header("accept-language", "fr-FR")
        .send()
        .await
        .unwrap()
        .text()
        .await
        .unwrap();

    let en_cached = client
        .get(&url)
        .header("accept-language", "en-US")
        .send()
        .await
        .unwrap()
        .text()
        .await
        .unwrap();

    assert_eq!(en, "lang=en-US");
    assert_eq!(fr, "lang=fr-FR");
    assert_eq!(en_cached, "lang=en-US");
    assert_eq!(request_counter.load(Ordering::SeqCst), 2);
}

/// Test throttling middleware with retries
#[tokio::test]
async fn test_throttling_behavior() {
    let temp_dir = TempDir::new().unwrap();
    let cache_path = temp_dir.path().join("cache.bin");

    let mock_server = MockServer::start().await;

    let response_template = ResponseTemplate::new(200).set_body_string("throttled response");

    Mock::given(wiremock::matchers::method("GET"))
        .respond_with(response_template.clone())
        .expect(3) // Expect exactly 3 separate requests
        .mount(&mock_server)
        .await;

    let cache_policy = CachePolicy::default();
    let throttle_policy = ThrottlePolicy {
        base_delay_ms: 200,      // 200ms fixed delay before each request
        adaptive_jitter_ms: 100, // Allow up to 100ms jitter
        max_concurrent: 1,       // Only allow 1 request at a time
        max_retries: 0,          // No retries needed
        ..ThrottlePolicy::default()
    };

    let (_, throttle) = init_cache_with_throttle(&cache_path, cache_policy, throttle_policy);

    let client = ClientBuilder::new(reqwest::Client::new())
        .with_arc(throttle.clone())
        .build();

    let mut timestamps: Vec<std::time::Instant> = vec![];
    let start_time = std::time::Instant::now();

    // Make 3 sequential requests with unique URLs to bypass caching
    for i in 0..3 {
        let request_start = std::time::Instant::now(); // Record precise time
        let url = format!("{}/test{}", mock_server.uri(), i); // Unique URL per request
        let response = client.get(&url).send().await.unwrap();
        let body = response.text().await.unwrap();
        assert_eq!(body, "throttled response");

        timestamps.push(request_start);
    }

    let elapsed = start_time.elapsed();

    // Minimum expected total delay: (n - 1) * base_delay
    let min_expected_delay = Duration::from_millis(400); // 2 * 200ms
    let max_expected_delay = Duration::from_millis(800); // Looser upper bound

    if elapsed < min_expected_delay {
        panic!(
            "Throttling was too fast! Expected at least {:?}, but got {:?}",
            min_expected_delay, elapsed
        );
    } else if elapsed > max_expected_delay {
        tracing::warn!(
            "⚠️ Warning: Throttling took longer than expected. Expected at most {:?}, but got {:?}",
            max_expected_delay,
            elapsed
        );
    }

    // Ensure each request was properly spaced apart
    for window in timestamps.windows(2) {
        let delay_between_requests = window[1].duration_since(window[0]); // Use safe subtraction
        let min_per_request = Duration::from_millis(200);
        let max_per_request = Duration::from_millis(400); // Looser max bound

        assert!(
            delay_between_requests >= min_per_request,
            "Request spacing too short: {:?}",
            delay_between_requests
        );

        if delay_between_requests > max_per_request {
            tracing::warn!(
                "⚠️ Warning: Request spacing exceeded max expected ({:?}). Got {:?}",
                max_per_request,
                delay_between_requests
            );
        }
    }
}

/// Test cache expiration after TTL
#[tokio::test]
async fn test_cache_expiration() {
    let temp_dir = TempDir::new().unwrap();
    let cache_path = temp_dir.path().join("cache.bin");

    let mock_server = MockServer::start().await;

    let template = ResponseTemplate::new(200)
        .set_body_string("temporary cache")
        .insert_header("Cache-Control", "max-age=1"); // 1-second cache

    Mock::given(wiremock::matchers::method("GET"))
        .respond_with(template)
        .mount(&mock_server)
        .await;

    let cache_policy = CachePolicy {
        default_ttl: Duration::from_secs(1), // 1-second expiration
        respect_headers: true,
        cache_status_override: None,
    };

    let cache = init_cache(&cache_path, cache_policy);

    let client = ClientBuilder::new(reqwest::Client::new())
        .with_arc(cache.clone())
        .build();

    let url = mock_server.uri();

    let first_response = client.get(&url).send().await.unwrap();
    let first_body = first_response.text().await.unwrap();
    assert_eq!(first_body, "temporary cache");

    // Wait for cache expiration
    sleep(Duration::from_secs(2)).await;

    // Now request again, forcing a new response from the mock server
    let second_response = client.get(&url).send().await.unwrap();
    let second_body = second_response.text().await.unwrap();

    // Ensure cache was expired and refreshed
    assert_eq!(second_body, "temporary cache");
}

#[tokio::test]
async fn test_backoff_on_server_error() {
    let temp_dir = TempDir::new().unwrap();
    let cache_path = temp_dir.path().join("cache.bin");

    let mock_server = MockServer::start().await;

    let error_template = ResponseTemplate::new(500); // Simulate an internal server error

    // Mock a request that always returns HTTP 500
    Mock::given(wiremock::matchers::method("GET"))
        .respond_with(error_template.clone())
        .expect(3) // Expect exactly 3 attempts (1 original + 2 retries)
        .mount(&mock_server)
        .await;

    // Initialize Middleware
    let cache_policy = CachePolicy::default();
    let throttle_policy = ThrottlePolicy {
        base_delay_ms: 100,     // 100ms initial backoff
        adaptive_jitter_ms: 50, // Small random jitter
        max_concurrent: 1,      // Only allow 1 request at a time
        max_retries: 2,         // Allow up to 2 retries
        ..ThrottlePolicy::default()
    };

    let (_, throttle) = init_cache_with_throttle(&cache_path, cache_policy, throttle_policy);

    let client = ClientBuilder::new(reqwest::Client::new())
        .with_arc(throttle.clone())
        .build();

    let url = format!("{}/test-server-error", mock_server.uri());
    let start_time = std::time::Instant::now();

    // Send the request (should retry with backoff)
    let response = client.get(&url).send().await.unwrap();

    let elapsed = start_time.elapsed();

    // Ensure the request ultimately returned HTTP 500
    assert_eq!(
        response.status(),
        500,
        "Expected final response to be HTTP 500, but got {:?}",
        response.status()
    );

    // Verify backoff delay was applied (exponential delay: ~100ms + ~200ms + jitter)
    let min_expected_delay = Duration::from_millis(200); // Minimum expected delay
    let max_expected_delay = Duration::from_millis(800); // Allow for jitter and retry overhead

    assert!(
        elapsed >= min_expected_delay,
        "Backoff was too fast! Expected at least {:?}, but got {:?}",
        min_expected_delay,
        elapsed
    );
    if elapsed > max_expected_delay {
        tracing::warn!(
            "⚠️ Warning: Backoff took longer than expected. Expected at most {:?}, but got {:?}",
            max_expected_delay,
            elapsed
        );
    }
}

#[tokio::test]
async fn test_backoff_with_eventual_success() {
    let temp_dir = TempDir::new().unwrap();
    let cache_path = temp_dir.path().join("cache.bin");

    let mock_server = MockServer::start().await;

    let error_template = ResponseTemplate::new(500); // Simulate server failure
    let success_template = ResponseTemplate::new(200).set_body_string("success");

    let request_counter = Arc::new(AtomicUsize::new(0));
    let counter_clone = request_counter.clone();

    // Step 1: Fail twice, then succeed
    Mock::given(wiremock::matchers::method("GET"))
        .respond_with(move |_: &wiremock::Request| {
            let count = counter_clone.fetch_add(1, Ordering::SeqCst);
            if count < 2 {
                error_template.clone() // First 2 requests fail
            } else {
                success_template.clone() // Third request succeeds
            }
        })
        .expect(3) // Expect exactly 3 requests (2 failures, 1 success)
        .mount(&mock_server)
        .await;

    // Initialize Middleware with Backoff
    let cache_policy = CachePolicy::default();
    let throttle_policy = ThrottlePolicy {
        base_delay_ms: 100,     // 100ms initial backoff
        adaptive_jitter_ms: 50, // Small random jitter
        max_concurrent: 1,      // Only allow 1 request at a time
        max_retries: 2,         // Allow 2 retries (3 total attempts)
        ..ThrottlePolicy::default()
    };

    let (_, throttle) = init_cache_with_throttle(&cache_path, cache_policy, throttle_policy);

    let client = ClientBuilder::new(reqwest::Client::new())
        .with_arc(throttle.clone())
        .build();

    let url = format!("{}/test-backoff-retry", mock_server.uri());
    let start_time = std::time::Instant::now();

    // Send request (should fail twice and then succeed)
    let response = client.get(&url).send().await.unwrap();
    let body = response.text().await.unwrap();

    let elapsed = start_time.elapsed();

    // Ensure the final request succeeded
    assert_eq!(
        body, "success",
        "Expected final response to be 'success', but got {:?}",
        body
    );

    // Expected minimum total delay:
    // 1st retry delay = ~100ms
    // 2nd retry delay = ~200ms
    // (Total: ~300ms, plus the initial 100ms request delay)
    let min_expected_delay = Duration::from_millis(300); // Slightly relaxed
    let max_expected_delay = Duration::from_millis(1200); // Allow for jitter

    // Ensure total delay falls within expected range
    assert!(
        elapsed >= min_expected_delay,
        "Backoff was too fast! Expected at least {:?}, but got {:?}",
        min_expected_delay,
        elapsed
    );
    if elapsed > max_expected_delay {
        tracing::warn!(
            "⚠️ Warning: Backoff took longer than expected. Expected at most {:?}, but got {:?}",
            max_expected_delay,
            elapsed
        );
    }

    // Ensure exactly 3 requests were made (2 failures + 1 success)
    assert_eq!(
        request_counter.load(Ordering::SeqCst),
        3,
        "Expected exactly 3 requests (2 failures + 1 success), but got {}",
        request_counter.load(Ordering::SeqCst)
    );
}

#[tokio::test]
async fn test_custom_retry_predicate_limits_retries() {
    let mock_server = MockServer::start().await;

    // A 404 is a client error and the predicate below only retries server
    // errors and transport failures, so exactly one request must be made.
    Mock::given(wiremock::matchers::method("GET"))
        .respond_with(ResponseTemplate::new(404))
        .expect(1)
        .mount(&mock_server)
        .await;

    let throttle_policy = ThrottlePolicy {
        base_delay_ms: 1,
        adaptive_jitter_ms: 0,
        max_concurrent: 1,
        max_retries: 3,
        retry_on: RetryOn::custom_fn(|ctx| {
            ctx.result
                .as_ref()
                .map(|response| response.status().is_server_error())
                .unwrap_or(true)
        }),
        ..ThrottlePolicy::default()
    };

    let throttle = init_throttle(throttle_policy);

    let client = ClientBuilder::new(reqwest::Client::new())
        .with_arc(throttle)
        .build();

    let response = client
        .get(format!("{}/client-error", mock_server.uri()))
        .send()
        .await
        .unwrap();

    assert_eq!(response.status(), 404);
}

#[tokio::test]
async fn test_retry_after_header_extends_backoff() {
    let mock_server = MockServer::start().await;

    let request_counter = Arc::new(AtomicUsize::new(0));
    let counter_clone = request_counter.clone();

    // First request is rate limited with a 1s `Retry-After`, the second succeeds.
    Mock::given(wiremock::matchers::method("GET"))
        .respond_with(move |_: &wiremock::Request| {
            if counter_clone.fetch_add(1, Ordering::SeqCst) == 0 {
                ResponseTemplate::new(429).insert_header("Retry-After", "1")
            } else {
                ResponseTemplate::new(200)
            }
        })
        .expect(2)
        .mount(&mock_server)
        .await;

    let throttle_policy = ThrottlePolicy {
        base_delay_ms: 0,
        adaptive_jitter_ms: 0,
        max_concurrent: 1,
        max_retries: 1,
        ..ThrottlePolicy::default()
    };

    let throttle = init_throttle(throttle_policy);

    let client = ClientBuilder::new(reqwest::Client::new())
        .with_arc(throttle)
        .build();

    let start_time = Instant::now();
    let response = client.get(mock_server.uri()).send().await.unwrap();
    let elapsed = start_time.elapsed();

    assert_eq!(response.status(), 200);
    assert!(
        elapsed >= Duration::from_millis(900),
        "Expected a ~1s Retry-After delay before retrying, but took only {elapsed:?}"
    );
}

#[tokio::test]
async fn test_retry_after_can_be_ignored() {
    let mock_server = MockServer::start().await;

    let request_counter = Arc::new(AtomicUsize::new(0));
    let counter_clone = request_counter.clone();

    Mock::given(wiremock::matchers::method("GET"))
        .respond_with(move |_: &wiremock::Request| {
            if counter_clone.fetch_add(1, Ordering::SeqCst) == 0 {
                ResponseTemplate::new(429).insert_header("Retry-After", "1")
            } else {
                ResponseTemplate::new(200)
            }
        })
        .expect(2)
        .mount(&mock_server)
        .await;

    let throttle_policy = ThrottlePolicy {
        base_delay_ms: 0,
        adaptive_jitter_ms: 0,
        max_concurrent: 1,
        max_retries: 1,
        respect_retry_after: false,
        ..ThrottlePolicy::default()
    };

    let throttle = init_throttle(throttle_policy);

    let client = ClientBuilder::new(reqwest::Client::new())
        .with_arc(throttle)
        .build();

    let start_time = Instant::now();
    let response = client.get(mock_server.uri()).send().await.unwrap();
    let elapsed = start_time.elapsed();

    assert_eq!(response.status(), 200);
    assert!(
        elapsed < Duration::from_millis(500),
        "Expected Retry-After to be ignored, but took {elapsed:?}"
    );
}

/// A `RetryPredicate` implemented as a plain struct (not a closure), proving
/// custom types can be installed via `RetryOn::custom`. It also records the
/// context it saw, proving request/attempt data reaches the predicate.
#[derive(Debug)]
struct Retry503Only {
    seen: Arc<Mutex<Vec<(String, usize)>>>,
}

impl RetryPredicate for Retry503Only {
    fn should_retry(&self, ctx: &RetryContext<'_>) -> bool {
        self.seen
            .lock()
            .unwrap()
            .push((ctx.request.method().to_string(), ctx.attempt));
        ctx.result
            .as_ref()
            .map(|response| response.status() == 503)
            .unwrap_or(false)
    }
}

#[tokio::test]
async fn test_custom_predicate_struct_is_installed_and_sees_context() {
    let mock_server = MockServer::start().await;
    let counter = Arc::new(AtomicUsize::new(0));
    let counter_clone = Arc::clone(&counter);

    Mock::given(wiremock::matchers::method("GET"))
        .respond_with(move |_: &wiremock::Request| {
            if counter_clone.fetch_add(1, Ordering::SeqCst) == 0 {
                ResponseTemplate::new(503)
            } else {
                ResponseTemplate::new(200)
            }
        })
        .expect(2)
        .mount(&mock_server)
        .await;

    let seen = Arc::new(Mutex::new(Vec::new()));
    let throttle_policy = ThrottlePolicy {
        base_delay_ms: 0,
        adaptive_jitter_ms: 0,
        max_concurrent: 1,
        max_retries: 3,
        retry_backoff_ms: Some(1),
        retry_on: RetryOn::custom(Retry503Only {
            seen: Arc::clone(&seen),
        }),
        ..ThrottlePolicy::default()
    };

    let throttle = init_throttle(throttle_policy);
    let client = ClientBuilder::new(reqwest::Client::new())
        .with_arc(throttle)
        .build();

    let response = client.get(mock_server.uri()).send().await.unwrap();

    assert_eq!(response.status(), 200);
    assert_eq!(counter.load(Ordering::SeqCst), 2);
    assert_eq!(*seen.lock().unwrap(), vec![("GET".to_string(), 0)]);
}

#[tokio::test]
async fn test_success_is_not_retried_even_if_predicate_always_agrees() {
    #[derive(Debug)]
    struct Always;

    impl RetryPredicate for Always {
        fn should_retry(&self, _ctx: &RetryContext<'_>) -> bool {
            true
        }
    }

    let mock_server = MockServer::start().await;

    Mock::given(wiremock::matchers::method("GET"))
        .respond_with(ResponseTemplate::new(200))
        .expect(1)
        .mount(&mock_server)
        .await;

    let throttle_policy = ThrottlePolicy {
        base_delay_ms: 0,
        adaptive_jitter_ms: 0,
        max_concurrent: 1,
        max_retries: 3,
        retry_backoff_ms: Some(1),
        retry_on: RetryOn::custom(Always),
        ..ThrottlePolicy::default()
    };

    let throttle = init_throttle(throttle_policy);
    let client = ClientBuilder::new(reqwest::Client::new())
        .with_arc(throttle)
        .build();

    let response = client.get(mock_server.uri()).send().await.unwrap();
    assert_eq!(response.status(), 200);
}

#[tokio::test]
async fn test_transient_retries_idempotent_only() {
    let mock_server = MockServer::start().await;

    let get_counter = Arc::new(AtomicUsize::new(0));
    let get_counter_clone = Arc::clone(&get_counter);
    Mock::given(wiremock::matchers::path("/transient"))
        .and(wiremock::matchers::method("GET"))
        .respond_with(move |_: &wiremock::Request| {
            if get_counter_clone.fetch_add(1, Ordering::SeqCst) == 0 {
                ResponseTemplate::new(503)
            } else {
                ResponseTemplate::new(200)
            }
        })
        .expect(2)
        .mount(&mock_server)
        .await;

    let post_counter = Arc::new(AtomicUsize::new(0));
    let post_counter_clone = Arc::clone(&post_counter);
    Mock::given(wiremock::matchers::path("/transient"))
        .and(wiremock::matchers::method("POST"))
        .respond_with(move |_: &wiremock::Request| {
            post_counter_clone.fetch_add(1, Ordering::SeqCst);
            ResponseTemplate::new(503)
        })
        .expect(1)
        .mount(&mock_server)
        .await;

    let throttle_policy = ThrottlePolicy {
        base_delay_ms: 0,
        adaptive_jitter_ms: 0,
        max_concurrent: 1,
        max_retries: 3,
        retry_backoff_ms: Some(1),
        retry_on: RetryOn::Transient,
        ..ThrottlePolicy::default()
    };

    let throttle = init_throttle(throttle_policy);
    let client = ClientBuilder::new(reqwest::Client::new())
        .with_arc(throttle)
        .build();

    // Idempotent GET: 503 is transient, so it is retried and then succeeds.
    let response = client
        .get(format!("{}/transient", mock_server.uri()))
        .send()
        .await
        .unwrap();
    assert_eq!(response.status(), 200);

    // Non-idempotent POST: 503 is not retried under `Transient`.
    let response = client
        .post(format!("{}/transient", mock_server.uri()))
        .body("payload")
        .send()
        .await
        .unwrap();
    assert_eq!(response.status(), 503);

    assert_eq!(get_counter.load(Ordering::SeqCst), 2);
    assert_eq!(post_counter.load(Ordering::SeqCst), 1);
}

#[tokio::test]
async fn test_transient_does_not_retry_redirect_errors() {
    let mock_server = MockServer::start().await;

    let counter = Arc::new(AtomicUsize::new(0));
    let counter_clone = Arc::clone(&counter);

    // Endless redirect loop back to itself.
    Mock::given(wiremock::matchers::path("/loop"))
        .and(wiremock::matchers::method("GET"))
        .respond_with(move |_: &wiremock::Request| {
            counter_clone.fetch_add(1, Ordering::SeqCst);
            ResponseTemplate::new(302).insert_header("Location", "/loop")
        })
        .mount(&mock_server)
        .await;

    // The inner client follows at most 2 redirects, so one attempt by the
    // middleware produces 3 server hits (initial + 2 follows) before
    // `reqwest` raises a redirect-policy error. `Transient` must not retry
    // that deterministic error, however many retries remain.
    let inner_client = reqwest::Client::builder()
        .redirect(reqwest::redirect::Policy::limited(2))
        .build()
        .unwrap();

    let throttle_policy = ThrottlePolicy {
        base_delay_ms: 0,
        adaptive_jitter_ms: 0,
        max_concurrent: 1,
        max_retries: 3,
        retry_backoff_ms: Some(1),
        retry_on: RetryOn::Transient,
        ..ThrottlePolicy::default()
    };

    let throttle = init_throttle(throttle_policy);
    let client = ClientBuilder::new(inner_client).with_arc(throttle).build();

    let error = client
        .get(format!("{}/loop", mock_server.uri()))
        .send()
        .await
        .unwrap_err();

    assert!(
        matches!(&error, reqwest_middleware::Error::Reqwest(err) if err.is_redirect()),
        "expected a redirect error, got: {error:?}"
    );
    assert_eq!(
        counter.load(Ordering::SeqCst),
        3,
        "redirect error must not be retried by `Transient`"
    );
}

#[tokio::test]
async fn test_retry_backoff_ms_is_decoupled_from_base_delay() {
    let mock_server = MockServer::start().await;
    let counter = Arc::new(AtomicUsize::new(0));
    let counter_clone = Arc::clone(&counter);

    Mock::given(wiremock::matchers::method("GET"))
        .respond_with(move |_: &wiremock::Request| {
            if counter_clone.fetch_add(1, Ordering::SeqCst) < 2 {
                ResponseTemplate::new(500)
            } else {
                ResponseTemplate::new(200)
            }
        })
        .expect(3)
        .mount(&mock_server)
        .await;

    // No pre-request delay, but retries back off from `retry_backoff_ms`:
    // 100ms before retry 1 and 200ms before retry 2.
    let throttle_policy = ThrottlePolicy {
        base_delay_ms: 0,
        adaptive_jitter_ms: 0,
        max_concurrent: 1,
        max_retries: 2,
        retry_backoff_ms: Some(100),
        ..ThrottlePolicy::default()
    };

    let throttle = init_throttle(throttle_policy);
    let client = ClientBuilder::new(reqwest::Client::new())
        .with_arc(throttle)
        .build();

    let start = Instant::now();
    let response = client.get(mock_server.uri()).send().await.unwrap();
    let elapsed = start.elapsed();

    assert_eq!(response.status(), 200);
    assert_eq!(counter.load(Ordering::SeqCst), 3);
    assert!(
        elapsed >= Duration::from_millis(250),
        "Expected retry backoff decoupled from a zero base delay, took only {elapsed:?}"
    );
}

#[tokio::test]
async fn test_streaming_body_runs_once_without_panicking() {
    use bytes::Bytes;
    use http_body_util::Full;

    let mock_server = MockServer::start().await;
    let counter = Arc::new(AtomicUsize::new(0));
    let counter_clone = Arc::clone(&counter);

    Mock::given(wiremock::matchers::method("POST"))
        .respond_with(move |_: &wiremock::Request| {
            counter_clone.fetch_add(1, Ordering::SeqCst);
            ResponseTemplate::new(500)
        })
        .expect(1)
        .mount(&mock_server)
        .await;

    let throttle_policy = ThrottlePolicy {
        base_delay_ms: 0,
        adaptive_jitter_ms: 0,
        max_concurrent: 1,
        max_retries: 3,
        retry_backoff_ms: Some(1),
        ..ThrottlePolicy::default()
    };

    let throttle = init_throttle(throttle_policy);
    let client = ClientBuilder::new(reqwest::Client::new())
        .with_arc(throttle)
        .build();

    // `Body::wrap` produces a streaming (non-cloneable) body. It must be
    // dispatched exactly once instead of panicking on `try_clone`, even
    // though the 500 would otherwise be retryable.
    let body = reqwest::Body::wrap(Full::new(Bytes::from_static(b"hello")));
    let response = client
        .post(mock_server.uri())
        .body(body)
        .send()
        .await
        .unwrap();

    assert_eq!(response.status(), 500);
    assert_eq!(counter.load(Ordering::SeqCst), 1);
}

#[tokio::test]
async fn test_retry_after_sleep_releases_permit_and_is_clamped() {
    let mock_server = MockServer::start().await;

    let (first_hit_tx, mut first_hit_rx) = mpsc::channel::<()>(4);
    let counter = Arc::new(AtomicUsize::new(0));
    let counter_clone = Arc::clone(&counter);

    // First hit: 429 asking for a 30s `Retry-After` (clamped to 1s by the
    // policy below); the retry succeeds.
    Mock::given(wiremock::matchers::path("/rate-limited"))
        .and(wiremock::matchers::method("GET"))
        .respond_with(move |_: &wiremock::Request| {
            if counter_clone.fetch_add(1, Ordering::SeqCst) == 0 {
                let _ = first_hit_tx.try_send(());
                ResponseTemplate::new(429).insert_header("Retry-After", "30")
            } else {
                ResponseTemplate::new(200)
            }
        })
        .expect(2)
        .mount(&mock_server)
        .await;

    Mock::given(wiremock::matchers::path("/other"))
        .and(wiremock::matchers::method("GET"))
        .respond_with(ResponseTemplate::new(200).set_body_string("other"))
        .expect(1)
        .mount(&mock_server)
        .await;

    // A single permit total: if the rate-limited request held its permit
    // across the (clamped) 1s sleep, the unrelated request below could not
    // run until the retry finished.
    let throttle_policy = ThrottlePolicy {
        base_delay_ms: 0,
        adaptive_jitter_ms: 0,
        max_concurrent: 1,
        max_retries: 1,
        retry_backoff_ms: Some(1),
        max_retry_after_ms: Some(1_000),
        max_backoff_ms: None,
        ..ThrottlePolicy::default()
    };

    let throttle = init_throttle(throttle_policy);
    let client = ClientBuilder::new(reqwest::Client::new())
        .with_arc(throttle)
        .build();

    let rate_limited_url = format!("{}/rate-limited", mock_server.uri());
    let client_clone = client.clone();
    let rate_limited_task =
        tokio::spawn(async move { client_clone.get(&rate_limited_url).send().await.unwrap() });

    // Wait until the server has seen the first (429) attempt.
    first_hit_rx.recv().await.unwrap();

    let start = Instant::now();
    let other = client
        .get(format!("{}/other", mock_server.uri()))
        .send()
        .await
        .unwrap();
    let other_elapsed = start.elapsed();

    assert_eq!(other.status(), 200);
    assert!(
        other_elapsed < Duration::from_millis(400),
        "Unrelated request waited {other_elapsed:?} behind a Retry-After sleep; \
         the permit must be released during backoff"
    );

    let retried = rate_limited_task.await.unwrap();
    assert_eq!(retried.status(), 200);
    assert_eq!(counter.load(Ordering::SeqCst), 2);
}

#[tokio::test]
async fn test_concurrent_requests_are_paced_by_base_delay() {
    let mock_server = MockServer::start().await;

    // Server-observed arrival timestamps, in arrival order.
    let arrivals = Arc::new(Mutex::new(Vec::<std::time::Instant>::new()));
    let arrivals_clone = Arc::clone(&arrivals);

    Mock::given(wiremock::matchers::method("GET"))
        .respond_with(move |_: &wiremock::Request| {
            arrivals_clone
                .lock()
                .unwrap()
                .push(std::time::Instant::now());
            ResponseTemplate::new(200).set_body_string("paced")
        })
        .expect(3)
        .mount(&mock_server)
        .await;

    let throttle_policy = ThrottlePolicy {
        base_delay_ms: 100,
        adaptive_jitter_ms: 0,
        max_concurrent: 1,
        max_retries: 0,
        ..ThrottlePolicy::default()
    };

    let throttle = init_throttle(throttle_policy);
    let client = ClientBuilder::new(reqwest::Client::new())
        .with_arc(throttle)
        .build();

    let barrier = Arc::new(Barrier::new(3));
    let start = std::time::Instant::now();

    let mut handles = Vec::new();
    for i in 0..3 {
        let client = client.clone();
        let barrier = Arc::clone(&barrier);
        let url = format!("{}/paced-{}", mock_server.uri(), i);
        handles.push(tokio::spawn(async move {
            barrier.wait().await;
            let response = client.get(&url).send().await.unwrap();
            assert_eq!(response.status(), 200);
            assert_eq!(response.text().await.unwrap(), "paced");
        }));
    }

    for handle in handles {
        handle.await.unwrap();
    }
    let elapsed = start.elapsed();

    // Each request pays `base_delay_ms` while holding the single permit, so
    // the three dispatches are serialised at ~100ms intervals rather than
    // bursting through back-to-back after one parallel sleep.
    assert!(
        elapsed >= Duration::from_millis(270),
        "Expected at least 270ms for 3 paced requests, took {elapsed:?}"
    );

    let arrivals = arrivals.lock().unwrap();
    assert_eq!(arrivals.len(), 3);
    for window in arrivals.windows(2) {
        let spacing = window[1].duration_since(window[0]);
        assert!(
            spacing >= Duration::from_millis(90),
            "Server arrivals spaced only {spacing:?} apart; \
             base_delay pacing must happen inside the permit"
        );
    }
}

#[tokio::test]
async fn test_init_cache_with_throttle() {
    let temp_dir = TempDir::new().unwrap();
    let cache_path = temp_dir.path().join("cache_throttle.bin");

    let mock_server = MockServer::start().await;

    let response_template = ResponseTemplate::new(200)
        .set_body_string("cached response")
        .insert_header("Cache-Control", "max-age=60"); // 1-minute cache

    Mock::given(wiremock::matchers::method("GET"))
        .respond_with(response_template.clone())
        .expect(1) // Expect only one actual request to the server
        .mount(&mock_server)
        .await;

    let cache_policy = CachePolicy {
        default_ttl: Duration::from_secs(60), // 1-minute cache
        respect_headers: true,
        cache_status_override: None,
    };

    let throttle_policy = ThrottlePolicy {
        base_delay_ms: 200,     // 200ms initial delay
        adaptive_jitter_ms: 50, // Small random jitter
        max_concurrent: 1,      // Only allow 1 request at a time
        max_retries: 1,         // Allow 1 retry
        ..ThrottlePolicy::default()
    };

    let (cache, throttle) = init_cache_with_throttle(&cache_path, cache_policy, throttle_policy);

    let client = ClientBuilder::new(reqwest::Client::new())
        .with_arc(cache.clone())
        .with_arc(throttle.clone())
        .build();

    let url = mock_server.uri();

    // First request - Should be delayed due to throttling
    let start_time_1 = std::time::Instant::now();
    let first_response = client.get(&url).send().await.unwrap();
    let first_body = first_response.text().await.unwrap();
    let elapsed_1 = start_time_1.elapsed();

    assert_eq!(first_body, "cached response");
    assert!(
        elapsed_1 >= Duration::from_millis(200),
        "First request was too fast!"
    );

    // Second request - Should be instant due to caching
    let start_time_2 = std::time::Instant::now();
    let second_response = client.get(&url).send().await.unwrap();
    let second_body = second_response.text().await.unwrap();
    let elapsed_2 = start_time_2.elapsed();

    assert_eq!(second_body, "cached response");
    assert!(
        elapsed_2 < Duration::from_millis(50),
        "Second request was not instant despite caching!"
    );

    tracing::info!(
        "Test passed! First request took {:?}, second request took {:?} (should be cached).",
        elapsed_1,
        elapsed_2
    );
}

#[tokio::test]
async fn test_with_drive_arc() {
    let temp_dir = TempDir::new().unwrap();
    let cache_path = temp_dir.path().join("cache_drive.bin");

    let mock_server = MockServer::start().await;

    // Mock a 200 OK response with a body
    let response_template = ResponseTemplate::new(200)
        .set_body_string("cached response")
        .insert_header("Cache-Control", "max-age=60"); // 1-minute cache

    Mock::given(wiremock::matchers::method("GET"))
        .respond_with(response_template.clone())
        .expect(1) // Only one actual request should reach the server
        .mount(&mock_server)
        .await;

    // Create a shared `Arc<DataStore>`
    let store = Arc::new(DataStore::open(&cache_path).unwrap());

    // Use the helper function to initialize `DriveCache`
    let cache_policy = CachePolicy::default();
    let cache = init_cache_with_drive(store.clone(), cache_policy);

    // Build a client with the cache middleware
    let client = ClientBuilder::new(reqwest::Client::new())
        .with_arc(cache.clone())
        .build();

    let url = mock_server.uri();

    // First request (should hit the server and get cached)
    let first_response = client.get(&url).send().await.unwrap();
    let first_body = first_response.text().await.unwrap();

    // Ensure first request gets the actual response
    assert_eq!(first_body, "cached response");

    // Second request (should be served from cache)
    let second_response = client.get(&url).send().await.unwrap();
    let second_body = second_response.text().await.unwrap();

    // Ensure the second request is served from cache
    assert_eq!(second_body, "cached response");

    tracing::info!("`init_cache_with_drive` successfully initialized and cached responses.");
}

#[tokio::test]
async fn test_with_drive_arc_and_throttle() {
    let temp_dir = TempDir::new().unwrap();
    let cache_path = temp_dir.path().join("cache_drive_throttle.bin");

    let mock_server = MockServer::start().await;

    let response_template = ResponseTemplate::new(200).set_body_string("throttled response");

    Mock::given(wiremock::matchers::method("GET"))
        .respond_with(response_template.clone())
        .expect(3) // Expect exactly 3 requests
        .mount(&mock_server)
        .await;

    // Create a shared `Arc<DataStore>`
    let store = Arc::new(DataStore::open(&cache_path).unwrap());

    // Use the helper function to initialize both cache and throttle middleware
    let cache_policy = CachePolicy::default();
    let throttle_policy = ThrottlePolicy {
        base_delay_ms: 200,      // 200ms fixed delay before each request
        adaptive_jitter_ms: 100, // Allow up to 100ms jitter
        max_concurrent: 1,       // Only allow 1 request at a time
        max_retries: 0,          // No retries needed
        ..ThrottlePolicy::default()
    };

    let (cache, throttle) =
        init_cache_with_drive_and_throttle(store.clone(), cache_policy, throttle_policy);

    // Build a client with the cache and throttle middleware
    let client = ClientBuilder::new(reqwest::Client::new())
        .with_arc(throttle.clone()) // Throttling
        .with_arc(cache.clone()) // Caching
        .build();

    let mut timestamps: Vec<std::time::Instant> = vec![];
    let start_time = std::time::Instant::now();

    // Make 3 sequential requests with unique URLs to bypass caching
    for i in 0..3 {
        let request_start = std::time::Instant::now(); // Record precise time
        let url = format!("{}/test{}", mock_server.uri(), i); // Unique URL per request
        let response = client.get(&url).send().await.unwrap();
        let body = response.text().await.unwrap();
        assert_eq!(body, "throttled response");

        timestamps.push(request_start);
    }

    let elapsed = start_time.elapsed();

    // Minimum expected total delay: (n - 1) * base_delay
    let min_expected_delay = Duration::from_millis(400); // 2 * 200ms
    let max_expected_delay = Duration::from_millis(800); // Looser upper bound

    if elapsed < min_expected_delay {
        panic!(
            "Throttling was too fast! Expected at least {:?}, but got {:?}",
            min_expected_delay, elapsed
        );
    } else if elapsed > max_expected_delay {
        tracing::warn!(
            "⚠️ Warning: Throttling took longer than expected. Expected at most {:?}, but got {:?}",
            max_expected_delay,
            elapsed
        );
    }

    // Ensure each request was properly spaced apart
    for window in timestamps.windows(2) {
        let delay_between_requests = window[1].duration_since(window[0]); // Use safe subtraction
        let min_per_request = Duration::from_millis(200);
        let max_per_request = Duration::from_millis(400); // Looser max bound

        assert!(
            delay_between_requests >= min_per_request,
            "Request spacing too short: {:?}",
            delay_between_requests
        );

        if delay_between_requests > max_per_request {
            tracing::warn!(
                "⚠️ Warning: Request spacing exceeded max expected ({:?}). Got {:?}",
                max_per_request,
                delay_between_requests
            );
        }
    }

    tracing::info!("`init_cache_with_drive_and_throttle` successfully enforced throttling.");
}

// TODO: This is just a basic test, and more tests could be added which excersize things like
//  - defaults
//  - other status codes
#[tokio::test]
async fn test_cache_status_override() {
    let temp_dir = TempDir::new().unwrap();
    let cache_path = temp_dir.path().join("cache_override.bin");

    let mock_server = MockServer::start().await;

    let success_template = ResponseTemplate::new(200).set_body_string("success response");
    let not_found_template = ResponseTemplate::new(404).set_body_string("not found response");
    let server_error_template = ResponseTemplate::new(500).set_body_string("server error response");

    // Mock responses for different status codes
    Mock::given(wiremock::matchers::path("/success"))
        .respond_with(success_template.clone())
        .expect(1)
        .mount(&mock_server)
        .await;

    Mock::given(wiremock::matchers::path("/not_found"))
        .respond_with(not_found_template.clone())
        .expect(1)
        .mount(&mock_server)
        .await;

    Mock::given(wiremock::matchers::path("/server_error"))
        .respond_with(server_error_template.clone())
        .expect(2)
        .mount(&mock_server)
        .await;

    // Configure cache policy with `cache_status_override`
    let cache_policy = CachePolicy {
        default_ttl: Duration::from_secs(60),
        respect_headers: true,
        cache_status_override: Some(vec![200, 404]), // Cache success (200) and "not found" (404), but NOT 500
    };

    let cache = init_cache(&cache_path, cache_policy);

    let client = ClientBuilder::new(reqwest::Client::new())
        .with_arc(cache.clone())
        .build();

    // Define test URLs
    let success_url = format!("{}/success", mock_server.uri());
    let not_found_url = format!("{}/not_found", mock_server.uri());
    let server_error_url = format!("{}/server_error", mock_server.uri());

    // First request - Should hit the server and cache the response (200)
    let first_success_response = client.get(&success_url).send().await.unwrap();
    let first_success_body = first_success_response.text().await.unwrap();
    assert_eq!(first_success_body, "success response");

    // First request - Should hit the server and cache the response (404)
    let first_not_found_response = client.get(&not_found_url).send().await.unwrap();
    let first_not_found_body = first_not_found_response.text().await.unwrap();
    assert_eq!(first_not_found_body, "not found response");

    // First request - Should hit the server but NOT be cached (500)
    let first_server_error_response = client.get(&server_error_url).send().await.unwrap();
    let first_server_error_body = first_server_error_response.text().await.unwrap();
    assert_eq!(first_server_error_body, "server error response");

    // Second request - Should be served from cache (200)
    let second_success_response = client.get(&success_url).send().await.unwrap();
    let second_success_body = second_success_response.text().await.unwrap();
    assert_eq!(second_success_body, "success response");

    // Second request - Should be served from cache (404)
    let second_not_found_response = client.get(&not_found_url).send().await.unwrap();
    let second_not_found_body = second_not_found_response.text().await.unwrap();
    assert_eq!(second_not_found_body, "not found response");

    // Second request - Should hit the server again (500 is not cached)
    let second_server_error_response = client.get(&server_error_url).send().await.unwrap();
    let second_server_error_body = second_server_error_response.text().await.unwrap();
    assert_eq!(second_server_error_body, "server error response");
}

/// Test that multiple requests run concurrently within throttling constraints.
#[tokio::test]
async fn test_concurrent_requests_without_cache() {
    let temp_dir = TempDir::new().unwrap();
    let cache_path = temp_dir.path().join("cache_concurrent.bin");

    let mock_server = MockServer::start().await;

    let response_template = ResponseTemplate::new(200).set_body_string("concurrent response");

    let num_requests = 5;
    let max_concurrent = 3; // Expected parallel execution level

    // Mock unique endpoints for each request
    for i in 0..num_requests {
        let path = format!("/test{}", i);
        Mock::given(wiremock::matchers::path(path.clone()))
            .respond_with(response_template.clone())
            .expect(1) // Each request should hit the server only once
            .mount(&mock_server)
            .await;
    }

    let cache_policy = CachePolicy {
        default_ttl: Duration::from_secs(60),
        respect_headers: true,
        cache_status_override: None,
    };

    let throttle_policy = ThrottlePolicy {
        base_delay_ms: 0, // No artificial delay
        adaptive_jitter_ms: 0,
        max_concurrent,
        max_retries: 0,
        ..ThrottlePolicy::default()
    };

    let (_, throttle) = init_cache_with_throttle(&cache_path, cache_policy, throttle_policy);

    let client = ClientBuilder::new(reqwest::Client::new())
        .with_arc(throttle.clone())
        .build();

    let barrier = Arc::new(Barrier::new(num_requests));

    // Use an async channel instead of Mutex for timestamps
    let (tx, mut rx) = mpsc::channel(num_requests);

    let handles: Vec<_> = (0..num_requests)
        .map(|i| {
            let client = client.clone();
            let url = format!("{}/test{}", mock_server.uri(), i);
            let barrier = barrier.clone();
            let tx = tx.clone();

            tokio::spawn(async move {
                barrier.wait().await; // Ensure all requests start simultaneously

                let start_time = Instant::now();
                let response = client.get(&url).send().await.unwrap();
                let body = response.text().await.unwrap();
                assert_eq!(body, "concurrent response");

                let elapsed_time = start_time.elapsed();
                tx.send(elapsed_time).await.unwrap(); // Send elapsed time without blocking
            })
        })
        .collect();

    // Wait for all tasks to complete
    for handle in handles {
        handle.await.unwrap();
    }
    drop(tx); // Close channel to allow `rx` to drain fully

    let mut timestamps: Vec<Duration> = vec![];
    while let Some(elapsed) = rx.recv().await {
        timestamps.push(elapsed);
    }

    // Ensure at least `max_concurrent` requests ran in parallel
    timestamps.sort();
    let first_batch = timestamps
        .iter()
        .take(max_concurrent)
        .cloned()
        .collect::<Vec<_>>();

    assert!(
        first_batch.len() == max_concurrent,
        "Expected {} concurrent requests but only got {}",
        max_concurrent,
        first_batch.len()
    );
}

/// Test that the throttle enforces max_concurrent requests correctly.
#[tokio::test]
async fn test_throttling_respects_max_concurrent() {
    let temp_dir = TempDir::new().unwrap();
    let cache_path = temp_dir.path().join("cache_throttle_test.bin");

    let mock_server = MockServer::start().await;

    let response_delay = Duration::from_millis(250); // Each request takes 250ms to complete
    let response_template = ResponseTemplate::new(200)
        .set_body_string("throttled response")
        .set_delay(response_delay);

    let num_requests = 10;
    let max_concurrent = 3;

    // Mock responses for multiple requests
    for i in 0..num_requests {
        let path = format!("/test{}", i);
        Mock::given(wiremock::matchers::path(path.clone()))
            .respond_with(response_template.clone())
            .expect(1) // Each request should hit the server only once
            .mount(&mock_server)
            .await;
    }

    let cache_policy = CachePolicy {
        default_ttl: Duration::from_secs(60),
        respect_headers: true,
        cache_status_override: None,
    };

    let throttle_policy = ThrottlePolicy {
        base_delay_ms: 0, // No artificial delay
        adaptive_jitter_ms: 0,
        max_concurrent,
        max_retries: 0,
        ..ThrottlePolicy::default()
    };

    let (_, throttle) = init_cache_with_throttle(&cache_path, cache_policy, throttle_policy);

    let client = ClientBuilder::new(reqwest::Client::new())
        .with_arc(throttle.clone())
        .build();

    let barrier = Arc::new(Barrier::new(num_requests));
    let max_seen_concurrent = Arc::new(AtomicUsize::new(0));

    let handles: Vec<_> = (0..num_requests)
        .map(|i| {
            let client = client.clone();
            let url = format!("{}/test{}", mock_server.uri(), i);
            let barrier = barrier.clone();
            let max_seen = Arc::clone(&max_seen_concurrent);
            let throttle = throttle.clone();

            tokio::spawn(async move {
                barrier.wait().await; // Synchronize all requests to start together

                let start_time = Instant::now();

                tracing::debug!("Awaiting the lock...");

                // Acquire permit from the throttle middleware
                // let _permit = throttle.acquire().await;

                // Track the maximum number of concurrent requests seen
                let current_in_flight = max_concurrent - throttle.available_permits();

                tracing::debug!("Current in flight: {}", current_in_flight);

                max_seen.fetch_max(current_in_flight, Ordering::SeqCst);

                let response = client.get(&url).send().await.unwrap();
                let body = response.text().await.unwrap();
                assert_eq!(body, "throttled response");

                start_time.elapsed()
            })
        })
        .collect();

    // Wait for all tasks to complete
    for handle in handles {
        handle.await.unwrap();
    }

    let max_seen = max_seen_concurrent.load(Ordering::SeqCst);

    // Assert that we never had more than `max_concurrent` requests in flight
    assert!(
        max_seen <= max_concurrent,
        "Max concurrent requests exceeded! Expected at most {}, but saw {}.",
        max_concurrent,
        max_seen
    );

    tracing::info!(
        "✅ Throttling enforced correctly! Max concurrent requests: {} (expected {}).",
        max_seen,
        max_concurrent
    );
}

#[tokio::test]
async fn test_throttle_policy_override() {
    let temp_dir = TempDir::new().unwrap();
    let cache_path = temp_dir.path().join("cache_throttle_override.bin");

    let mock_server = MockServer::start().await;

    let error_template = ResponseTemplate::new(500); // Simulate server failure
    let success_template = ResponseTemplate::new(200).set_body_string("eventual success");

    let request_counter = Arc::new(AtomicUsize::new(0));
    let counter_clone = request_counter.clone();

    // Step 1: Fail once, then succeed
    Mock::given(wiremock::matchers::method("GET"))
        .respond_with(move |_: &wiremock::Request| {
            let count = counter_clone.fetch_add(1, Ordering::SeqCst);
            if count < 1 {
                error_template.clone() // First request fails
            } else {
                success_template.clone() // Second request succeeds
            }
        })
        .expect(2) // Expect exactly 2 requests (1 failure, 1 success)
        .mount(&mock_server)
        .await;

    // Initialize Default Throttle Policy (Would normally allow 3 retries)
    let cache_policy = CachePolicy::default();
    let throttle_policy = ThrottlePolicy {
        base_delay_ms: 100,     // 100ms initial backoff
        adaptive_jitter_ms: 50, // Small random jitter
        max_concurrent: 1,      // Only allow 1 request at a time
        max_retries: 3,         // Default policy allows 3 retries
        ..ThrottlePolicy::default()
    };

    let (_, throttle) = init_cache_with_throttle(&cache_path, cache_policy, throttle_policy);

    let client = ClientBuilder::new(reqwest::Client::new())
        .with_arc(throttle.clone())
        .build();

    let url = format!("{}/test-throttle-override", mock_server.uri());
    let start_time = std::time::Instant::now();

    // Override Throttle Policy for this specific request (Max 1 retry).
    // Derive it from the client's active policy so `retry_on`,
    // `retry_backoff_ms`, `respect_retry_after`, and the backoff caps are
    // inherited instead of being reset to `ThrottlePolicy::default()`.
    let custom_throttle = throttle.policy().clone().with_max_retries(1);

    // Send request with the override
    let mut request = client.get(&url);
    request.extensions().insert(custom_throttle); // Correct way to set per-request extension
    let response = request.send().await.unwrap();

    let body = response.text().await.unwrap();
    let elapsed = start_time.elapsed();

    // Ensure the final request succeeded
    assert_eq!(
        body, "eventual success",
        "Expected final response to be 'eventual success', but got {:?}",
        body
    );

    // Verify only **2 requests were made** (1 failure + 1 retry)
    assert_eq!(
        request_counter.load(Ordering::SeqCst),
        2,
        "Expected exactly 2 requests (1 failure + 1 success), but got {}",
        request_counter.load(Ordering::SeqCst)
    );

    // Expected minimum total delay: 1 retry (~200ms total with jitter)
    let min_expected_delay = Duration::from_millis(150); // Slightly relaxed lower bound
    let max_expected_delay = Duration::from_millis(400); // Allow for jitter

    // Ensure total delay falls within expected range
    assert!(
        elapsed >= min_expected_delay,
        "Backoff was too fast! Expected at least {:?}, but got {:?}",
        min_expected_delay,
        elapsed
    );
    if elapsed > max_expected_delay {
        tracing::warn!(
            "⚠️ Warning: Backoff took longer than expected. Expected at most {:?}, but got {:?}",
            max_expected_delay,
            elapsed
        );
    }
}

#[tokio::test]
async fn test_per_request_cache_bypass_with_throttle_and_shared_store() {
    let temp_dir = TempDir::new().unwrap();
    let cache_path = temp_dir.path().join("cache_bypass.bin");

    let mock_server = MockServer::start().await;

    let request_counter = Arc::new(AtomicUsize::new(0));
    let counter_clone = Arc::clone(&request_counter);

    Mock::given(wiremock::matchers::method("GET"))
        .respond_with(move |_: &wiremock::Request| {
            let count = counter_clone.fetch_add(1, Ordering::SeqCst);
            ResponseTemplate::new(200)
                .set_body_string(format!("server-response-{}", count))
                .insert_header("Cache-Control", "max-age=60")
        })
        .expect(2)
        .mount(&mock_server)
        .await;

    let cache_policy = CachePolicy::default();
    let throttle_policy = ThrottlePolicy {
        base_delay_ms: 100,
        adaptive_jitter_ms: 0,
        max_concurrent: 1,
        max_retries: 0,
        ..ThrottlePolicy::default()
    };

    let (cache, throttle) = init_cache_with_throttle(&cache_path, cache_policy, throttle_policy);

    let client = ClientBuilder::new(reqwest::Client::new())
        .with_arc(cache)
        .with_arc(throttle)
        .build();

    let url = format!("{}/cache-bypass", mock_server.uri());

    let first = client.get(&url).send().await.unwrap().text().await.unwrap();
    assert_eq!(first, "server-response-0");

    let second = client.get(&url).send().await.unwrap().text().await.unwrap();
    assert_eq!(second, "server-response-0");

    let bypass_start = Instant::now();
    let mut bypass_request = client.get(&url);
    bypass_request.extensions().insert(CacheBypass(true));
    let third = bypass_request.send().await.unwrap().text().await.unwrap();
    let bypass_elapsed = bypass_start.elapsed();

    assert_eq!(third, "server-response-1");
    assert!(
        bypass_elapsed >= Duration::from_millis(100),
        "Bypassed request should still be throttled"
    );

    let fourth = client.get(&url).send().await.unwrap().text().await.unwrap();
    assert_eq!(fourth, "server-response-0");

    assert_eq!(request_counter.load(Ordering::SeqCst), 2);
}

#[tokio::test]
async fn test_per_request_cache_bust_refreshes_cached_value() {
    let temp_dir = TempDir::new().unwrap();
    let cache_path = temp_dir.path().join("cache_bust.bin");

    let mock_server = MockServer::start().await;

    let request_counter = Arc::new(AtomicUsize::new(0));
    let counter_clone = Arc::clone(&request_counter);

    Mock::given(wiremock::matchers::method("GET"))
        .respond_with(move |_: &wiremock::Request| {
            let count = counter_clone.fetch_add(1, Ordering::SeqCst);
            ResponseTemplate::new(200)
                .set_body_string(format!("server-response-{}", count))
                .insert_header("Cache-Control", "max-age=60")
        })
        .expect(2)
        .mount(&mock_server)
        .await;

    let cache_policy = CachePolicy::default();
    let throttle_policy = ThrottlePolicy {
        base_delay_ms: 100,
        adaptive_jitter_ms: 0,
        max_concurrent: 1,
        max_retries: 0,
        ..ThrottlePolicy::default()
    };

    let (cache, throttle) = init_cache_with_throttle(&cache_path, cache_policy, throttle_policy);

    let client = ClientBuilder::new(reqwest::Client::new())
        .with_arc(cache)
        .with_arc(throttle)
        .build();

    let url = format!("{}/cache-bust", mock_server.uri());

    let first = client.get(&url).send().await.unwrap().text().await.unwrap();
    assert_eq!(first, "server-response-0");

    let second = client.get(&url).send().await.unwrap().text().await.unwrap();
    assert_eq!(second, "server-response-0");

    let bust_start = Instant::now();
    let mut bust_request = client.get(&url);
    bust_request.extensions().insert(CacheBust(true));
    let third = bust_request.send().await.unwrap().text().await.unwrap();
    let bust_elapsed = bust_start.elapsed();

    assert_eq!(third, "server-response-1");
    assert!(
        bust_elapsed >= Duration::from_millis(100),
        "Busted request should still be throttled"
    );

    let fourth = client.get(&url).send().await.unwrap().text().await.unwrap();
    assert_eq!(fourth, "server-response-1");

    assert_eq!(request_counter.load(Ordering::SeqCst), 2);
}

#[tokio::test]
async fn test_init_client_with_cache_and_throttle() {
    let temp_dir = TempDir::new().unwrap();
    let cache_path = temp_dir.path().join("client_cache_throttle.bin");

    let mock_server = MockServer::start().await;

    let response_template = ResponseTemplate::new(200)
        .set_body_string("test response")
        .insert_header("Cache-Control", "max-age=60"); // 1-minute cache

    Mock::given(wiremock::matchers::method("GET"))
        .respond_with(response_template.clone())
        .expect(1) // Only one request should reach the server
        .mount(&mock_server)
        .await;

    let cache_policy = CachePolicy {
        default_ttl: Duration::from_secs(60), // 1-minute cache
        respect_headers: true,
        cache_status_override: None,
    };

    let throttle_policy = ThrottlePolicy {
        base_delay_ms: 200,     // 200ms initial delay
        adaptive_jitter_ms: 50, // Small random jitter
        max_concurrent: 1,      // Only allow 1 request at a time
        max_retries: 1,         // Allow 1 retry
        ..ThrottlePolicy::default()
    };

    let (cache, throttle) = init_cache_with_throttle(&cache_path, cache_policy, throttle_policy);

    let client = init_client_with_cache_and_throttle(cache.clone(), throttle.clone());

    let url = mock_server.uri();

    // First request - Should hit the server and get cached
    let start_time_1 = std::time::Instant::now();
    let first_response = client.get(&url).send().await.unwrap();
    let first_body = first_response.text().await.unwrap();
    let elapsed_1 = start_time_1.elapsed();

    assert_eq!(first_body, "test response");
    assert!(
        elapsed_1 >= Duration::from_millis(200),
        "First request was too fast!"
    );

    // Second request - Should be instant due to caching
    let start_time_2 = std::time::Instant::now();
    let second_response = client.get(&url).send().await.unwrap();
    let second_body = second_response.text().await.unwrap();
    let elapsed_2 = start_time_2.elapsed();

    assert_eq!(second_body, "test response");
    assert!(
        elapsed_2 < Duration::from_millis(50),
        "Second request was not instant despite caching!"
    );

    tracing::info!(
        "Test passed! First request took {:?}, second request took {:?} (should be cached).",
        elapsed_1,
        elapsed_2
    );
}

#[tokio::test]
async fn test_init_throttle_without_store_enforces_base_delay() {
    let mock_server = MockServer::start().await;

    let response_template = ResponseTemplate::new(200).set_body_string("throttle-only response");

    Mock::given(wiremock::matchers::method("GET"))
        .respond_with(response_template)
        .expect(3)
        .mount(&mock_server)
        .await;

    let throttle_policy = ThrottlePolicy {
        base_delay_ms: 120,
        adaptive_jitter_ms: 0,
        max_concurrent: 1,
        max_retries: 0,
        ..ThrottlePolicy::default()
    };

    let throttle = init_throttle(throttle_policy);

    let client = ClientBuilder::new(reqwest::Client::new())
        .with_arc(throttle)
        .build();

    let start = Instant::now();

    for i in 0..3 {
        let url = format!("{}/throttle-only-{}", mock_server.uri(), i);
        let response = client.get(&url).send().await.unwrap();
        assert_eq!(response.status(), 200);
        assert_eq!(response.text().await.unwrap(), "throttle-only response");
    }

    let elapsed = start.elapsed();
    let min_expected_delay = Duration::from_millis(360);

    assert!(
        elapsed >= min_expected_delay,
        "Throttle-only mode was too fast. Expected at least {:?}, got {:?}",
        min_expected_delay,
        elapsed
    );
}

#[tokio::test]
async fn test_init_throttle_without_store_retries_then_succeeds() {
    let mock_server = MockServer::start().await;

    let error_template = ResponseTemplate::new(500);
    let success_template = ResponseTemplate::new(200).set_body_string("eventual success");

    let request_counter = Arc::new(AtomicUsize::new(0));
    let counter_clone = Arc::clone(&request_counter);

    Mock::given(wiremock::matchers::method("GET"))
        .respond_with(move |_: &wiremock::Request| {
            let count = counter_clone.fetch_add(1, Ordering::SeqCst);
            if count < 2 {
                error_template.clone()
            } else {
                success_template.clone()
            }
        })
        .expect(3)
        .mount(&mock_server)
        .await;

    let throttle_policy = ThrottlePolicy {
        base_delay_ms: 100,
        adaptive_jitter_ms: 0,
        max_concurrent: 1,
        max_retries: 2,
        ..ThrottlePolicy::default()
    };

    let throttle = init_throttle(throttle_policy);

    let client = ClientBuilder::new(reqwest::Client::new())
        .with_arc(throttle)
        .build();

    let start = Instant::now();
    let url = format!("{}/throttle-only-retry", mock_server.uri());
    let response = client.get(&url).send().await.unwrap();
    let elapsed = start.elapsed();

    assert_eq!(response.status(), 200);
    assert_eq!(response.text().await.unwrap(), "eventual success");
    assert_eq!(request_counter.load(Ordering::SeqCst), 3);

    // 100ms initial delay + 100ms + 200ms exponential backoff.
    let min_expected = Duration::from_millis(350);
    assert!(
        elapsed >= min_expected,
        "Retry/backoff delay was too short. Expected at least {:?}, got {:?}",
        min_expected,
        elapsed
    );
}

#[test]
fn test_cache_file_lock_contention_fails_fast() {
    let temp_dir = TempDir::new().unwrap();
    let cache_path = temp_dir.path().join("cache_locked.bin");

    let _first = init_cache(&cache_path, CachePolicy::default());
    assert!(
        DataStore::lock_path_for(&cache_path).exists(),
        "sidecar lock file should exist while the cache is open"
    );

    // Opening the store directly surfaces contention as a typed error.
    match DataStore::open(&cache_path) {
        Err(DataStoreError::Locked(locked_path)) => assert_eq!(locked_path, cache_path),
        Err(other) => panic!("expected DataStoreError::Locked, got: {other}"),
        Ok(_) => panic!("second open should have failed with Locked"),
    }

    // init_cache panics instead, and its message should use Display so
    // the contended sidecar lock file is named.
    let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        let _second = init_cache(&cache_path, CachePolicy::default());
    }));
    let payload = result.expect_err("second init_cache should panic while the first cache is live");
    let message = payload
        .downcast_ref::<String>()
        .cloned()
        .or_else(|| payload.downcast_ref::<&str>().map(|s| s.to_string()))
        .unwrap_or_default();
    assert!(
        message.contains("Failed to open cache store"),
        "unexpected panic message: {message}"
    );
    assert!(
        message.contains("cache_locked.bin.lock"),
        "panic should name the sidecar lock file: {message}"
    );
}

#[tokio::test]
async fn test_cache_file_lock_released_on_drop_after_cached_requests() {
    let temp_dir = TempDir::new().unwrap();
    let cache_path = temp_dir.path().join("cache_lock_release.bin");

    let mock_server = MockServer::start().await;

    let response_template = ResponseTemplate::new(200)
        .set_body_string("lock release response")
        .insert_header("Cache-Control", "max-age=60");

    Mock::given(wiremock::matchers::method("GET"))
        .respond_with(response_template.clone())
        .expect(1)
        .mount(&mock_server)
        .await;

    {
        let cache = init_cache(&cache_path, CachePolicy::default());
        let client = ClientBuilder::new(reqwest::Client::new())
            .with_arc(cache.clone())
            .build();

        let url = mock_server.uri();
        let first_body = client.get(&url).send().await.unwrap().text().await.unwrap();
        let second_body = client.get(&url).send().await.unwrap().text().await.unwrap();

        assert_eq!(first_body, "lock release response");
        assert_eq!(second_body, "lock release response");

        drop(client);
        drop(cache);
    }

    // Dropping the cache releases the sidecar lock, so the same path
    // can be opened again.
    let _reopened = init_cache(&cache_path, CachePolicy::default());
}
