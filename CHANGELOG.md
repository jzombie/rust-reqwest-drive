# Changelog

All notable changes to this project will be documented in this file.

The format is based on [Keep a Changelog](https://keepachangelog.com/) and this project adheres to
 (or is loosely based on) Semantic Versioning.

## [0.13.5-alpha.4] - 2026-12-26

### Added

- `ThrottlePolicy::retry_on` with the new `RetryOn` / `RetryPredicate` / `RetryContext` types: decide exactly which failed attempts are retried. The default (`RetryOn::AnyFailure`) keeps retrying every non-success response and transport error; `RetryOn::custom(...)` installs any `RetryPredicate` struct, `RetryOn::custom_fn(...)` takes a closure, and `RetryOn::Transient` retries only idempotent methods on transient failures (`408`/`429`/`502`/`503`/`504` and transport errors). Predicates receive the original request (for idempotency/header checks), the attempt index, and the attempt result, and are only consulted for failed attempts, never for 2xx responses.
- `ThrottlePolicy::retry_backoff_ms`: configure the exponential backoff base independently of the pre-request `base_delay_ms`.
- `ThrottlePolicy::respect_retry_after` (default `true`): a `Retry-After` response header (strict ASCII `delay-seconds`, or an RFC 9110 HTTP date in IMF-fixdate / RFC 850 / `asctime` format) extends the backoff before the next retry; the configured jitter is added on top so clients do not retry in lockstep. Only `429` and `503` responses honour it.
- `ThrottlePolicy::max_retry_after_ms` and `ThrottlePolicy::max_backoff_ms` (both default `Some(60_000)`): independent ceilings on the server-provided `Retry-After` delay and on the exponential backoff respectively, instead of stalling a request indefinitely; the retry waits for the larger capped value plus jitter, and either ceiling can be disabled with `None`.
- Builder methods on `ThrottlePolicy` (`ThrottlePolicy::new()`, `.with_base_delay_ms(...)`, `.with_retry_on(...)`, `.with_max_retries(...)`, etc.) and `DriveThrottleBackoff::policy()`, so per-request overrides can clone the client's active policy and change single fields instead of silently resetting the rest via `..ThrottlePolicy::default()`.

### Changed

- [Breaking] The retry backoff now starts at one backoff base for the first retry and doubles afterwards (previously the first retry waited two bases).
- Concurrency permits are released across retry backoff and `Retry-After` sleeps, so sleeping retries no longer starve the shared `max_concurrent` pool.
- Requests with non-cloneable (streaming) bodies, and the final attempt of any request, are dispatched without cloning; streaming bodies run exactly once instead of panicking.
- [Breaking] `ThrottlePolicy` gained the fields `retry_on`, `retry_backoff_ms`, `respect_retry_after`, `max_retry_after_ms`, and `max_backoff_ms`. Existing exhaustive struct literals must add `..ThrottlePolicy::default()` or use the new builders.

### Contributors

- Thanks to [@thedrow](https://github.com/thedrow) for collaborating on the configurable retry policy work in #65.

## [0.13.5-alpha.3] - 2026-12-24

### Added

- Single-writer file locking for cache files, via `simd-r-drive` 0.18.0-alpha: opening a cache now takes an exclusive, non-blocking lock on a `<cache>.lock` sidecar file (such as `cache_storage.bin.lock`) and holds it while the cache is open, so another process (or a second handle in the same process) opening the same file fails immediately instead of risking cache corruption. `DriveCache::new` and `init_cache` panic on that contention, so use separate or process-scoped cache files when multiple processes need to run at the same time.

### Changed

- Bump `simd-r-drive` (and `simd-r-drive-entry-handle`) to 0.18.0-alpha and refresh other dependencies.
- No public API changes.

## [0.13.5-alpha.2] - 2026-11-30

### Changed

- Bump `simd-r-drive` (and `simd-r-drive-entry-handle`) from 0.17.3-alpha to 0.17.7-alpha.
- Bump crate version from 0.13.5-alpha.1 to 0.13.5-alpha.2.
- Replace `chrono` with `jiff` (`chrono` is unmaintained, RUSTSEC-2026-0543).
- Refresh compatible dependencies in `Cargo.lock` (`Cargo.toml` floor changes: `simd-r-drive`, `chrono` -> `jiff`):
  - `tokio` 1.53.1 -> 1.54.1 (#51)
  - `rustls` 0.23.45 -> 0.23.46 (indirect, #53)
  - `bytes` 1.12.1 -> 1.12.2 (#54)
  - `rand` 0.10.3 -> 0.10.4 (#55)
  - Drop transitive `dashmap` / `crossbeam-utils` / `lock_api` / `parking_lot_core` / `redox_syscall` / `scopeguard` / `hashbrown` 0.14.5 via `simd-r-drive` update.
  - Security refresh (`cargo deny` / `cargo audit`): `rustls-webpki` 0.103.15 -> 0.103.17 (RUSTSEC-2026-0382), `webpki-root-certs` 1.0.6 -> 1.0.12 (RUSTSEC-2026-0383), `url` 2.5.4 -> 2.5.9 (RUSTSEC-2026-0592), `quinn-udp` 0.5.14 -> 0.5.16 (RUSTSEC-2026-0538), `pin-utils` 0.1.0 -> 0.1.1 (RUSTSEC-2026-0441, transitive via `futures-util`, tolerated).
- CI coverage: single test run with `--no-report` + report-only passes (#56).
- Add `Expires` header edge-case tests (past / invalid dates) to cover regression.

## [0.13.5-alpha.1] - 2026-10-13

### Changed

- Bump `cache-manager` from 0.4.1 to 0.6.0 (#47).
- Bump `simd-r-drive` (and `simd-r-drive-entry-handle`) from 0.17.1-alpha to 0.17.3-alpha.
- Bump crate version from 0.13.5-alpha to 0.13.5-alpha.1.
- Refresh compatible dependencies in `Cargo.lock` (no `Cargo.toml` floor changes):
  - `http` 1.4.2 -> 1.5.0 (#43)
  - `async-trait` 0.1.91 -> 0.1.92 (#44)
  - `tokio` 1.53.0 -> 1.53.1 (#45)
  - `rand` 0.10.2 -> 0.10.3 (#46)
  - `xxhash-rust` 0.8.15 -> 0.8.19 (indirect, #48)
  - `windows-sys` 0.52.0 / 0.59.0 -> 0.61.2 (transitive)
  - `rustls` 0.23.28 -> 0.23.45 (fixes RUSTSEC-2026-0285, `cargo deny check`)
  - `rustls-webpki` 0.103.13 -> 0.103.15 (`cargo deny check`)
  - `aws-lc-rs` 1.16.2 -> 1.18.2 / `aws-lc-sys` 0.39.0 -> 0.46.0 (`cargo deny check`)
  - `quinn-proto` 0.11.16 -> 0.11.19 (fixes RUSTSEC-2026-0338, RUSTSEC-2026-0339, RUSTSEC-2026-0340, RUSTSEC-2026-0341, RUSTSEC-2026-0342, `cargo audit`)
  - `quinn` 0.11.9 -> 0.11.12 (`cargo audit`)
  - `anyhow` 1.0.97 -> 1.0.104 (fixes RUSTSEC-2026-0190, `cargo audit`)
  - `memmap2` 0.9.10 -> 0.9.11 (fixes RUSTSEC-2026-0186, `cargo audit`)

## [0.13.5-alpha] - 2026-09-09

### Changed

- Bump `reqwest` from 0.13.4 to 0.13.5.
- Bump `simd-r-drive` (and `simd-r-drive-entry-handle`) from 0.16.3-alpha to 0.17.1-alpha.
- Bump crate version from 0.13.4-alpha to 0.13.5-alpha to track upstream `reqwest`.
- Refresh compatible dependencies in `Cargo.lock` (no `Cargo.toml` floor changes):
  - `async-trait` 0.1.89 -> 0.1.91 (#37)
  - `tokio` 1.52.3 -> 1.53.0 (#38)
  - `bytes` 1.11.1 -> 1.12.1 (#39)
  - `rand` 0.10.1 -> 0.10.2 (#40)
  - `http` 1.4.1 -> 1.4.2 (#41)
  - `chacha20` 0.10.0 -> 0.10.2 (`cargo deny check`)
  - `h2` 0.4.8 -> 0.4.19 (fixes RUSTSEC-2026-0258, `cargo deny check`)
