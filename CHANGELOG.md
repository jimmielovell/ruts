# Changelog

All notable changes to this project will be documented in this file.

The format is based on [Keep a Changelog](https://keepachangelog.com/en/1.0.0/),
and this project adheres to [Semantic Versioning](https://semver.org/spec/v2.0.0.html).

## [0.14.0] - 2026-11-28

### Added

- `LayeredTtl` and tier-placement helpers on `Ttl` (behind `layered-store`):
  `Ttl::with_hot_ttl`, `Ttl::cold_only`, and `Ttl::hot_only`. `hot_only` stores
  a field exclusively in the hot cache without touching the cold store on
  writes, while remaining visible to `get`, `get_all`, `expire_field`, `remove`,
  `rename_session_id`, and `delete`.
- `Id::new()` constructor and `Debug` implementations for `Id`, `Session`,
  `MokaStore`, `MokaStoreBuilder`, `PostgresStore`, `PostgresStoreBuilder`, and
  `ScyllaStore`.

### Breaking

- `Session::set`, `SessionStore::set`, and `SessionStore::set_and_rename` drop
  the trailing `hot_cache_ttl` / `Option<PhantomData<()>>` parameter and take a
  single TTL argument via the new `SessionStore::WriteTtl` associated type
  (`Ttl` for single-tier stores, `LayeredTtl` for `LayeredStore`).
  - Plain `Ttl` continues to work on every store (`LayeredStore` writes to both
    tiers with that TTL).
  - Layered modifiers (`ttl.with_hot_ttl(hot)`, `ttl.cold_only()`,
    `ttl.hot_only()`) are accepted only by `LayeredStore` and rejected at
    compile time on single-tier stores.
- `session::Error::UnInitialized` is renamed to `session::Error::Uninitialized`.
- `PostgresStoreBuilder::build` now returns `Result<PostgresStore, store::Error>`
  (matching `table_name`, `schema_name`, `ScyllaStoreBuilder::build`, and
  `RedisStore::new`) instead of `sqlx::Error`.
- Removed the stray `pub use std::time::Duration` re-export from
  `ruts::store::postgres`.
- `LayeredHotStore` and `LayeredColdStore` now operate on pre-serialized
  `&[u8]` slices via `set_raw` / `set_and_rename_raw` and `set_raw_with_meta` /
  `set_and_rename_raw_with_meta`.
- Upgraded `sqlx` to `0.9` (affects `PostgresStoreBuilder::new(PgPool)` callers)
  and updated `PostgresStore` to use `sqlx::SqlStr` / `AssertSqlSafe` for its
  validated pre-built queries.

### Changed

- `SessionLayer::new(store)` now defaults to `CookieOptions::default()` instead
  of rejecting every request with `500 Missing cookie options` when
  `with_cookie_options` is not called.
- Updated dependencies (`sqlx` `0.9.1`, `scylla` `1.10.0`, `parking_lot` `0.13.0`,
  `tokio` `1.54.1`, `rand` `0.10.4`, `pin-project-lite` `0.2.18`, `serde_json`
  `1.0.154`) and trimmed `Cargo.toml` features: `tokio` is now optional with
  minimal per-feature flags (`macros`, `rt`, `time`) instead of `full`,
  `futures` is replaced by `futures-util`, and unused `parking_lot/serde` is
  dropped.
- `ScyllaStoreBuilder::build` validates datacenter names in
  `NetworkTopologyStrategy` before interpolating them into CQL.
- Standardized `tracing` span names (`session.get`, `session.set`, etc.) and
  dropped redundant trait bounds from public struct definitions.

### Performance

- `PostgresStore` pre-formats all SQL queries once at build time into
  `Arc<Queries>`, runs plain `set` upserts/deletes without an explicit
  `BEGIN`/`COMMIT` transaction (1 round trip instead of 3), and drops the
  redundant `idx_sessions_session_id` index (covered by the primary key).
- `MokaStore` switches from `tokio::sync::RwLock` to `parking_lot::RwLock`,
  keys its cache on stack `[u8; 22]` instead of heap `String`, and uses atomic
  `Cache::remove` on `delete` and `set_and_rename`.
- `ScyllaStore` wraps prepared statements in `Arc`, prepares all statements
  concurrently at startup, and uses `execute_unpaged` for single-row lookups.
- `RedisStore` avoids cloning keys/args on the `evalsha` hot path, stack-allocates
  cluster-tagged `fred::types::Key` values, and skips serialization and Lua
  evaluation for `Ttl::ZERO` writes.
- `LayeredStore` serializes each written value once instead of twice, and
  `ColdOnly`/`HotOnly` writes skip the non-target tier completely.
- `Id` gates `issued_max_age` behind `scylla-store`, shrinking `Id` for all
  other backends.

### Fixed

- `ScyllaStore` rewrote a session's mapping row on every write with
  `CookieOptions::max_age`, including in a request that did not send the cookie.
  So a write that did not call `set_expiration` (an idempotency record, a
  one-time code) cut a session lengthened by an earlier `set_expiration` back to
  the configured lifetime. Once that lapsed, the session stopped resolving with
  its fields still live: logged out while the client still held its cookie. The
  row now follows the cookie's lifetime only when the response sends the cookie
  (a new id, a rename, or `set_expiration`). Any other write, `expire_field`
  included, only extends it, and only as far as the field it wrote.
- `ScyllaStore` failed every read of a session once a field shortened by
  `expire_field` lapsed. The conditional update re-TTLs the field's cells but not
  its row, which then read back with a null value. Such a field now reads as
  lapsed.
- `LayeredStore` now clamps `hot_cache_ttl` by `field_ttl` (including
  `Ttl::ZERO`), succeeds on `rename_session_id` when a session lives in only
  one tier, merges hot-only fields in `get_all`, and preserves hot-cache TTL
  caps and hot-only fields on `expire_field`.
- Re-extracting `Session<T>` multiple times in the same Axum request (e.g.
  middleware + handler) no longer overwrites a created or regenerated session
  id with the original request cookie.
- `Session::set_expiration` now reissues the cookie even on requests that do
  not perform another session mutation; `Session::delete` clears the in-memory
  id so a subsequent `set` starts a fresh session; `prepare_regenerate` keeps
  the staged id if `set_and_rename` fails.
- `PostgresStore` clones now share cleanup-task ownership via `Arc`, preventing
  the background sweeper from being aborted when the original store handle is
  dropped while clones are still in use.
- `PostgresStore::rename_session_id` and `delete` now ignore unswept expired
  rows, matching `remove` and all other backends.
- `set_and_rename` now consistently returns an error on target-session
  collision across `MokaStore`, `RedisStore`, `PostgresStore`, and
  `ScyllaStore`.
- `bincode` encode and decode failures now map to `store::Error::Encode` and
  `store::Error::Decode` instead of `store::Error::Backend`.

## [0.13.0] - 2026-11-01

### Changed

- `RedisStore` keeps a session under `{abcd}efgh…`, its id with the first four
  characters as a hash tag, instead of the bare id.
- `regenerate` and `prepare_regenerate` keep the first four characters of the id
  they replace and draw the other eighteen fresh: 104 random bits instead of 128.

### Fixed

- On a Redis Cluster, `regenerate` and the rename staged by `prepare_regenerate`
  failed with `CROSSSLOT`: the rename is one script over the old and new keys,
  and two unrelated ids hash to different slots. A session's ids now share their
  hash tag, and so their slot.
- `RedisStore` ran its scripts with a bare `EVALSHA`, so a node that had never
  loaded them added after the store was built, or left with an empty script
  cache by a restart or failover failed every session write until
  `reload_scripts` was called. A `NOSCRIPT` now loads the script into every
  primary and retries.

## [0.12.0] - 2026-10-28

### Changed

- The session cookie is now sent only when the client's copy is out of date: a
  new id (a session created in this request, `regenerate`, or the rename staged by
  `prepare_regenerate`), or a lifetime set by `set_expiration`. A `set`, `remove`
  or `expire_field` on a session the client already holds no longer re-sends it.

### Fixed

- A field write re-sent the cookie with `CookieOptions::max_age`, so a write in a
  request that did not call `set_expiration` cut a longer lifetime set earlier
  back to the default.

## [0.11.1] - 2026-09-23

### Fixed

- `ScyllaStore` wrote a session's mapping row once and never again, so an active
  session stopped resolving at the horizon of the write that established it —
  logged out on a schedule, with its fields still live. Every write now slides
  that row forward, and `expire_field` extends it along with the field.
- A `max_age` of `0` gave `ScyllaStore` a mapping row that never expired (`using
  ttl 0` means "no expiry" in CQL), and one above 630720000 seconds — Scylla's
  ceiling — failed the write outright. Mapping-row lifetimes are now held to
  `1..=630720000`. Field TTLs are still passed through as given.
- Deserializing an `Id` accepted any 22 bytes, so a payload that was not an
  encoded id panicked later, when something printed it. `Deserialize` now
  validates what `FromStr` always did and reports a serde error instead. The
  wire form is unchanged.
- Items that only one feature uses are now compiled out with it instead of built
  and warned about: `MappingId` and the mapping cell on `Id` (`scylla-store`),
  `Session::new` and the extractor's fields on `Inner` (`axum`, `signed`),
  `SessionMap::new` (any backend store), and Scylla's all-fields-with-meta
  statement (`layered-store`).
- The `axum` test target declares its `required-features`; it was built in
  configurations without `moka-store`, where it could not compile.

### Performance

- Without `scylla-store`, `Id` no longer carries or allocates an
  `Arc<RwLock<..>>` for the mapping cell.
- Without `layered-store`, `ScyllaStore` no longer prepares a statement at
  startup that nothing can execute.

## [0.11.0] - 2026-09-23

### Added

- `ScyllaStore` and `ScyllaStoreBuilder`, behind the new `scylla-store` feature.
- `MokaStore` and `MokaStoreBuilder`, behind the new `moka-store` feature.
- `LayeredStore` can now pair a hot store with `ScyllaStore` as the cold tier.
- `Ttl::ZERO`: writing a field with it removes the field instead of storing it,
  and never leaves the old value behind. `Ttl::is_zero` tests for it.
- A `hot_cache_ttl` of `Ttl::ZERO` keeps a field out of the hot store entirely,
  persisted and read from the cold store, never cached, including on warming.
- `Session::expire_field`, to extend one field's TTL.
- `Session::cookie_max_age`, to read the cookie lifetime in effect.
- A conformance suite every backend runs, plus integration coverage for
  `LayeredStore`, which had none.

### Breaking

- TTLs are now a validated `Ttl` (`0..=i32::MAX` seconds) instead of `Option<i64>`
  seconds, and there is no "never expires" any more.
- `Session::set` returns `Result<()>`; `SessionStore` methods return `Result<()>`
  or `Result<bool>` rather than the session TTL as `Result<i64>`.
- `SessionStore::remove` returns `Result<bool>`. `Session::remove` still returns
  `Result<bool>`, but it now means "the field was there to remove" rather than
  "the session still exists".
- `Session::expire` is gone: use `expire_field` for a field, `set_expiration` for
  the cookie. `set_expiration` takes a `u64`.
- `Id` is no longer `Copy`. It carries a write-once mapping id behind a shared
  cell so a store can resolve a presented id once; it stays `Clone`, and `&Id`
  call sites are unaffected.
- `Id` is stored as 22 base64 bytes instead of 16 raw bytes, which breaks
  `bincode` round-trips of a serialized `Id`.
- `layered-store` no longer pulls in `redis-store` and `postgres-store`; declare
  the combination you want.
- `MemoryStore` is removed in favour of `MokaStore`.
- `messagepack` takes precedence when both serialization features are enabled.

### Performance

- `Id::as_str` returns a slice without allocating.
- Scylla rotations re-point a single mapping row instead of rewriting every
  field, and batch the accompanying write into the same round trip.

### Fixed

- `LayeredStore::get` and `get_all` no longer panic when the cold store reports a
  field without cache metadata; cold stores now report metadata for every field
  they return, a field in its last second included.
- `ScyllaStore` with a zero TTL made a field permanent.
- `MokaStore::set_and_rename` with a zero TTL left a dead entry behind that kept
  the session alive and made a later rename onto that id fail as a collision.
- `PostgresStore` with a zero TTL wrote an already-expired row instead of
  deleting, and `remove` reported a lapsed row as removed.
- `postgres-store` builds without `layered-store`.

## [0.10.0] - 2026-05-18

### Changed
- **Breaking:** `RedisStore::new` is now `async` and returns `Result<Self, Error>`.
  Lua scripts are pre-loaded at construction instead of cached per-call.
- **Breaking:** `SessionStore::set` and `SessionStore::set_and_rename` no longer
  require `T: 'static`.
- **Breaking:** `PostgresStoreBuilder::new` no longer takes `create_table` as a
    positional argument. Use the `create_table(bool)` builder method instead;
    defaults to `false`.
- **Breaking:** `PostgresStoreBuilder::table_name` and `schema_name` now return
  `Result` and reject identifiers outside `[A-Za-z_][A-Za-z0-9_]{0,62}`.
- `PostgresStore` cleanup task now runs expired-session and expired-field
  deletes in a single statement, and is aborted when the original store is
  dropped.
- `MemoryStore::set_and_rename` now returns an error when the target session
    already exists, matching the redis and postgres stores.
- `MemoryStore::expire` no longer extends field TTLs beyond their original
  expiry; behavior now matches the postgres store.

### Added
- `RedisStore::reload_scripts` for manual re-loading after server-side
  cache loss (restart, failover, `SCRIPT FLUSH`).

### Fixed
- `PostgresStore::set_and_rename` with `field_ttl_secs == 0` no longer leaves
  the store in an inconsistent state on crash; rename and remove now run in
  a single transaction with the correct ordering.
- `PostgresStore::expire(sid, -1)` now correctly persists field expiries
  along with the session, instead of leaving fields with their original TTLs.
- `PostgresStore` table and schema names are now validated to prevent SQL
  injection via embedded quotes.

## [0.9.0] - 2026-03-06

### Added
- Support for cryptographically signed cookies via the new optional `signed` feature.

### Changed
- Removed `derive(Debug)` from the `Id` type to prevent accidental logging of sensitive session IDs.

### Removed
- Removed public re-exports of `fred` and `sqlx` crates.

## [0.8.1] - 2026-01-10
### Changed
- **Layered Store:** `Session::get_all` should always fetch from the cold store as the hot store could be missing some field/value(s).


## [0.8.0] - 2026-01-07

### Breaking Changes
- Updated `SessionStore` trait methods (`set` and `set_and_rename`) to use `i64` for `key_ttl` and `field_ttl` instead of `Option<i64>`.
  - `> 0`: Finite TTL (seconds).
  - `0`: Delete.
  - `-1`: Persistent.
- Updated `LayeredColdStore` trait methods (`set_with_meta` and `set_and_rename_with_meta`) to match the new `i64` signature.

### Changed
- Moved the "Effective TTL" calculation logic (resolving defaults and max(session, field) rules) from individual store backends into the `Session` struct. This ensures consistent expiration behavior across Memory, Redis, and Postgres stores.
- **Redis:** Simplified Lua scripts (`SET`, `SET_AND_RENAME`) by removing internal TTL derivation logic.

## [0.7.3] - 2025-12-29

### Fixed
- **Postgres:** Fixed a race condition in `set_and_rename` where the concurrent execution of the rename (UPDATE) and upsert (INSERT) CTEs caused "duplicate key value" violations.

## [0.7.2] - 2025-12-29

### Breaking Changes
- **API:** Consolidated `insert` and `update` methods into a single `set` method (upsert semantics) in the `SessionStore` trait.
- **API:** Consolidated `insert_with_rename` and `update_with_rename` into `set_and_rename`.
- **Postgres:** Changed schema to a normalized two-table design (`sessions` for lifecycle and `*_kv` for data) to accurately handle per-field expiration.

### Changed
- **Postgres:** Implemented single-round-trip CTEs for all operations to ensure atomicity, handle `ON UPDATE CASCADE` natively, and reduce network overhead.
- **Redis:** Rewrote Lua scripts to enforce strict session fixation protection (abort on rename collision) and consistent TTL extension logic.
- **Core:** Session expiry now strictly relies on the database server's time (Postgres `now()`, Redis `TTL`) rather than application time to eliminate clock skew issues.

## [0.7.0] - 2025-09-23

### Breaking Changes

- Simplified LayeredStore API: The SessionStore trait has been updated to provide a more direct and ergonomic API for the LayeredStore.
- The insert, update, insert_with_rename, and update_with_rename methods now include an optional hot_cache_ttl_secs parameter.

## [0.6.4] - 2025-09-12

### Fixed

- Corrected session TTL handling.

## [0.6.1] - 2025-09-06

### Fixed

- Fixed a bug in `LayeredStore` where warming up the hot cache would ignore the original write strategy.

### Breaking Changes

- `redis-store` is no longer enabled by default. One has to explicitly enable it in `Cargo.toml`.

## [0.6.0] - 2025-09-05

### Added

- `PostgresStore`, a new session store backend for PostgreSQL, available under the postgres-store feature flag.
- `LayeredStore` that layers a fast, ephemeral "hot" cache (like Redis) on top of a slower, persistent "cold" store (like Postgres).

### Changed

- The `get_all` method now returns an `Option<SessionMap>`, a wrapper around a `DashMap<String, Vec<u8>>`. This allows for efficient bulk fetching of all session data with lazy, on-demand deserialization of individual fields, avoiding issues with non-self-describing serialization formats.
- The internal implementation of `MemoryStore` now uses `dashmap::DashMap`.

### Breaking Changes

- `Session` and `SessionService` no longer default to using `RedisStore`. Users must now explicitly specify the store type they are using (e.g., `Session<RedisStore>`, `SessionLayer::new<PostgresStore>(...))`.

## [0.5.9] - 2025-08-11

### Added

- Support for bincode serialization backend

### Changed

- BREAKING: Default serialization backend changed from messagepack to bincode
- redis-store feature no longer automatically enables messagepack
- Improved documentation with serialization feature examples

## [0.5.8] - 2025-07-07

- Optimized update/insert redis lua scripts
- Use Ordering::SeqCst for all cookie max_age operations

## [0.5.6] - 2024-02-16

### Fixed

- Update/insert redis session with rename even if old_key is not found in store

## [0.5.5] - 2024-02-16

### Fixed

- Inconsistent session expiration behavior in Redis UPDATE script
- Race conditions and atomicity issues in Redis UPDATE_WITH_RENAME script

## [0.5.4] - 2024-02-16

### Changed
- `prepare_regenerate()` will rename a session id if it exists, if not, a new session id is set instead.

## [0.5.3] - 2024-02-08

### Added
- New `prepare_regenerate()` method for atomic session ID regeneration with update/insert
- Support for atomic (insert/update with ID regeneration) operations in both Redis and Memory stores

## [0.5.2] - 2024-02-07

### Added
- implement `Clone` for `Session`

## [0.5.1] - 2024-02-06

### Added
- Field-level expiration support using Redis HEXPIRE command
- Support for optional field expiration in hash entries
- Lua scripts for atomic operations to improve performance thereby reducing Redis network calls by 50% for these operations:
  - Combined HSETNX/HSET with EXPIRE and HEXPIRE into a single round-trip
  - Combined RENAMENX with EXPIRE into a single round-trip

### Changed
- Minimum Redis version requirement is now 7.4 due to HEXPIRE command usage

### Notes
- Users with Redis versions < 7.4 will need to handle field expiration differently or upgrade their Redis instance

## [0.5.0] - 2024-01-11

### Breaking Changes
- Migrated to native async traits with the following changes:
  - Removed `#[async_trait]` attribute from `FromRequestParts` implementation to support Axum 0.8+ compatibility
  - Refactored `SessionStore` trait to use explicit `Future` returns instead of `async fn`
  - If you're using Axum < 0.8, please continue using ruts version 0.4.3

### Added
- Support for Axum 0.8+

### Dependencies
- Updated minimum supported Axum version to 0.8.0

### Migration Guide
If you're upgrading to Axum 0.8+ and using ruts:
1. Update your Axum dependency to 0.8.0 or higher
2. Update ruts to the latest version
3. No additional code changes are required for session handling

The session middleware and extractors will continue to work as before:
```rust
// Your code will continue to work unchanged
async fn handler(
    session: Session<RedisStore<Pool>>,
    // ... other parameters
) -> Result<(), Error> {
    // ... your code
}
```

## [0.4.2] - 2024-12-14
### Fixed
- Match Cargo.toml version and install version in the README.md

## [0.4.0] - 2024-12-14
### Added
- New `MemoryStore` implementation for development and testing environments
- Comprehensive test suite for redis and axum session extraction

## [0.4.0] - 2024-12-14
### Added
- New `MemoryStore` implementation for development and testing environments
- Comprehensive test suite for redis and axum session extraction

### Changed
- Improved session state management by combining state flags into a single `AtomicU8`
- Replaced `Mutex<Option<Cookies>>` with `OnceLock<Cookies>` for better performance
- Updated internal session management to use more efficient state handling

# [0.3.0] - 2024-10-26
### Added
- `set_expiration` to enable setting a different expiration from the one set in CookieOptions.

### Fixed
- `session.get_all` now returns a `Deserialize`able type `T` instead of `Hashmap<String, T>`

# [0.2.0] - 2024-10-17

### Changed
- Specify `axum` and `redis-store` as optional features

### Removed
- Removed `insert_multiple`

# [0.1.11] - 2024-10-12
- Initial Release
