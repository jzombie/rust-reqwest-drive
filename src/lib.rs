#![doc = include_str!("../README.md")]

use std::io;
use std::path::Path;

pub use reqwest;
pub use reqwest_middleware::{ClientBuilder, ClientWithMiddleware};

mod cache_middleware;
pub use cache_middleware::{CacheBust, CacheBypass, CachePolicy, DriveCache};

mod throttle_middleware;
pub use throttle_middleware::{
    DriveThrottleBackoff, RetryContext, RetryFn, RetryOn, RetryPredicate, ThrottlePolicy,
};

use simd_r_drive::DataStore;
use std::sync::Arc;

/// Initializes only the cache middleware with a file-based data store.
///
/// This function creates a new `DriveCache` instance backed by a `DataStore` file.
///
/// ## Concurrency
///
/// Thread-safe within a single process when sharing one handle. The
/// underlying `simd-r-drive` store (since 0.18.0-alpha) holds an exclusive,
/// non-blocking sidecar file lock (`<cache>.lock`) for its lifetime, so a
/// second open of the same file (in this or another process) fails
/// immediately with `DataStoreError::Locked` instead of corrupting the
/// cache; `DriveCache::new` panics on that error. To implement retry
/// or fallback instead of panicking, open the store with
/// `simd_r_drive::DataStore::open()` and pass the resulting
/// `Arc<DataStore>` to `init_cache_with_drive()`. Use separate or
/// process-scoped files for concurrently running processes.
///
/// # Arguments
///
/// * `cache_storage_file` - Path to the file where cached responses are stored.
/// * `policy` - The cache expiration policy.
///
/// # Returns
///
/// An `Arc<DriveCache>` instance managing the cache.
pub fn init_cache(cache_storage_file: &Path, policy: CachePolicy) -> Arc<DriveCache> {
    Arc::new(DriveCache::new(cache_storage_file, policy))
}

/// Initializes only the cache middleware using a discovered process-scoped cache location.
///
/// This uses a cache group derived from this crate's package name and creates a
/// process/thread-scoped cache storage file automatically, so callers do not need
/// to manually provide a cache path.
///
/// The underlying cache root is discovered via `CacheRoot::from_discovery()`.
///
/// # Errors
///
/// Returns an error if cache root discovery, process-scoped directory creation,
/// or store initialization fails.
pub fn init_cache_process_scoped(policy: CachePolicy) -> io::Result<Arc<DriveCache>> {
    Ok(Arc::new(DriveCache::new_process_scoped(policy)?))
}

/// Initializes both cache and throttle middleware with a file-based data store.
///
/// This function creates:
/// - A `DriveCache` instance for response caching.
/// - A `DriveThrottleBackoff` instance for rate-limiting and retrying failed requests.
///
/// ## Concurrency
///
/// The cache component is thread-safe within a process when sharing one
/// handle. The underlying `simd-r-drive` store (since 0.18.0-alpha) holds an
/// exclusive, non-blocking sidecar lock (`<cache>.lock`) for its lifetime:
/// a second open of the same file, in this or another process, fails
/// immediately with `DataStoreError::Locked` (and `DriveCache::new`
/// panics on it). Use separate or process-scoped files per process.
///
/// # Arguments
///
/// * `cache_storage_file` - Path to the file where cached responses are stored.
/// * `cache_policy` - The cache expiration policy.
/// * `throttle_policy` - The throttling and backoff policy.
///
/// # Returns
///
/// A tuple containing:
/// - `Arc<DriveCache>` for caching.
/// - `Arc<DriveThrottleBackoff>` for throttling.
pub fn init_cache_with_throttle(
    cache_storage_file: &Path,
    cache_policy: CachePolicy,
    throttle_policy: ThrottlePolicy,
) -> (Arc<DriveCache>, Arc<DriveThrottleBackoff>) {
    let cache = Arc::new(DriveCache::new(cache_storage_file, cache_policy));
    let throttle = Arc::new(DriveThrottleBackoff::new(
        throttle_policy,
        Arc::clone(&cache),
    ));
    (cache, throttle)
}

/// Initializes cache and throttle middleware using a discovered process-scoped cache location.
///
/// This uses a cache group derived from this crate's package name and creates a
/// process/thread-scoped cache storage file automatically, so callers do not need
/// to manually provide a cache path.
///
/// # Errors
///
/// Returns an error if cache root discovery, process-scoped directory creation,
/// or store initialization fails.
pub fn init_cache_process_scoped_with_throttle(
    cache_policy: CachePolicy,
    throttle_policy: ThrottlePolicy,
) -> io::Result<(Arc<DriveCache>, Arc<DriveThrottleBackoff>)> {
    let cache = Arc::new(DriveCache::new_process_scoped(cache_policy)?);
    let throttle = Arc::new(DriveThrottleBackoff::new(
        throttle_policy,
        Arc::clone(&cache),
    ));
    Ok((cache, throttle))
}

/// Initializes only the cache middleware using an **existing** `Arc<DataStore>`.
///
/// This function is useful if a shared `DataStore` instance already exists
/// and should be reused instead of creating a new one.
///
/// ## Concurrency
///
/// Thread-safe within a process when sharing the supplied `Arc<DataStore>`.
/// That store already holds `simd-r-drive`'s exclusive, non-blocking
/// sidecar lock (`<cache>.lock`, since 0.18.0-alpha) for its lifetime, so opening
/// the same file again elsewhere fails immediately with
/// `DataStoreError::Locked`; concurrent processes need separate or
/// process-scoped files.
///
/// # Arguments
///
/// * `store` - A shared `Arc<DataStore>` instance.
/// * `policy` - The cache expiration policy.
///
/// # Returns
///
/// An `Arc<DriveCache>` instance managing the cache.
pub fn init_cache_with_drive(store: Arc<DataStore>, policy: CachePolicy) -> Arc<DriveCache> {
    Arc::new(DriveCache::with_drive_arc(store, policy))
}

/// Initializes both cache and throttle middleware using an **existing** `Arc<DataStore>`.
///
/// This function is useful if a shared `DataStore` instance already exists
/// and should be reused instead of creating a new one.
///
/// ## Concurrency
///
/// The cache component is thread-safe within a process when sharing the
/// supplied `Arc<DataStore>`, which holds `simd-r-drive`'s exclusive,
/// non-blocking sidecar lock (`<cache>.lock`, since 0.18.0-alpha) for its
/// lifetime. Opening the same file again elsewhere fails immediately
/// with `DataStoreError::Locked`; concurrent processes need separate
/// or process-scoped files.
///
/// # Arguments
///
/// * `store` - A shared `Arc<DataStore>` instance.
/// * `cache_policy` - The cache expiration policy.
/// * `throttle_policy` - The throttling and backoff policy.
///
/// # Returns
///
/// A tuple containing:
/// - `Arc<DriveCache>` for caching.
/// - `Arc<DriveThrottleBackoff>` for throttling.
pub fn init_cache_with_drive_and_throttle(
    store: Arc<DataStore>,
    cache_policy: CachePolicy,
    throttle_policy: ThrottlePolicy,
) -> (Arc<DriveCache>, Arc<DriveThrottleBackoff>) {
    let cache = Arc::new(DriveCache::with_drive_arc(store, cache_policy));
    let throttle = Arc::new(DriveThrottleBackoff::new(
        throttle_policy,
        Arc::clone(&cache),
    ));
    (cache, throttle)
}

/// Initializes only the throttle middleware without any cache or data store.
///
/// This mode applies request throttling and retry/backoff logic only.
/// No persistent storage is required.
///
/// # Arguments
///
/// * `throttle_policy` - The throttling and backoff policy.
///
/// # Returns
///
/// An `Arc<DriveThrottleBackoff>` instance for throttling requests.
///
/// # Example
///
/// ```no_run
/// use reqwest_drive::{init_throttle, ThrottlePolicy};
/// use reqwest_middleware::ClientBuilder;
///
/// #[tokio::main]
/// async fn main() {
///     let throttle = init_throttle(ThrottlePolicy {
///         base_delay_ms: 200,
///         adaptive_jitter_ms: 100,
///         max_concurrent: 2,
///         max_retries: 2,
///         ..ThrottlePolicy::default()
///     });
///
///     let client = ClientBuilder::new(reqwest::Client::new())
///         .with_arc(throttle)
///         .build();
///
///     let response = client.get("https://httpbin.org/get").send().await.unwrap();
///     assert!(response.status().is_success());
/// }
/// ```
pub fn init_throttle(throttle_policy: ThrottlePolicy) -> Arc<DriveThrottleBackoff> {
    Arc::new(DriveThrottleBackoff::without_cache(throttle_policy))
}

/// Initializes a `reqwest` client with both cache and throttle middleware.
///
/// This function constructs a `ClientWithMiddleware` by attaching:
/// - A `DriveCache` instance for caching HTTP responses.
/// - A `DriveThrottleBackoff` instance for request throttling and backoff handling.
///
/// ## Arguments
///
/// * `cache` - A shared `Arc<DriveCache>` instance for caching responses.
/// * `throttle` - A shared `Arc<DriveThrottleBackoff>` instance for throttling requests.
///
/// ## Returns
///
/// A `ClientWithMiddleware` instance that includes both caching and throttling.
///
/// ## Example
///
/// ```rust
/// use reqwest_drive::{init_cache_with_throttle, init_client_with_cache_and_throttle, CachePolicy, ThrottlePolicy};
/// use reqwest_middleware::ClientWithMiddleware;
/// use std::time::Duration;
/// use tempfile::tempdir;
///
/// #[tokio::main]
/// async fn main() {
///     let temp_dir = tempdir().unwrap();
///     let cache_path = temp_dir.path().join("cache_storage.bin");
///
///     let cache_policy = CachePolicy {
///         default_ttl: Duration::from_secs(60),
///         respect_headers: true,
///         cache_status_override: None,
///     };
///
///     let throttle_policy = ThrottlePolicy {
///         base_delay_ms: 200,
///         adaptive_jitter_ms: 100,
///         max_concurrent: 2,
///         max_retries: 2,
///         ..ThrottlePolicy::default()
///     };
///
///     let (cache, throttle) = init_cache_with_throttle(&cache_path, cache_policy, throttle_policy);
///
///     let client: ClientWithMiddleware = init_client_with_cache_and_throttle(cache, throttle);
///
///     let response = client.get("https://httpbin.org/get").send().await.unwrap();
///
///     assert!(response.status().is_success());
/// }
/// ```
pub fn init_client_with_cache_and_throttle(
    cache: Arc<DriveCache>,
    throttle: Arc<DriveThrottleBackoff>,
) -> ClientWithMiddleware {
    ClientBuilder::new(reqwest::Client::new())
        .with_arc(cache)
        .with_arc(throttle)
        .build()
}
