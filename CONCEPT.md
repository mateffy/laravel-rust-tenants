# `laravel-tenants`: multi-tenancy for Laravel Rust (concept)

This is a prototype of a reusable crate. It provides database-per-tenant multi-tenancy for Laravel Rust apps on PostgreSQL, MySQL, MariaDB, or SQLite, and is modelled on stancl/tenancy v3. Requirements come from immocore, which runs 40+ tenants on Postgres with domain identification.

## 1. The core rule: fail closed, scope instead of swap

stancl swaps global state (default connection, cache manager, disk roots, config) when a tenant starts, then has to remember to swap it back. Most of its known leaks come from that design:

- no `try/finally` in `run()`, `central()` or `runForMultiple`;
- tenancy is never ended after a request;
- static `$currentDomain` and `$onFail`;
- `Cache::memo` bypassing the tags;
- the single-database scope failing *open*.

immocore has hit this class of bug several times:

- jobs written to the tenant `jobs` table (df0e47dea);
- `central()` killing open transactions (7feafc25a);
- central migrations running in tenant databases (922d49cad);
- wrong hosts in jobs (e0c3e3879).

This crate replaces swapping with **scoping**:

| stancl | here |
|---|---|
| `tenancy()->initialize()` mutates globals | `tenancy::run(&tenant, fut)` puts an immutable `Arc<TenantContext>` in a Tokio task-local **and** scopes Laravel's default DB connection (`db::using_connection`) for exactly that future |
| `end()` / revert, or forgotten | When the future completes, errors, panics or is dropped, the scope is gone. There's nothing to revert. |
| default connection = central when no tenant (fail-open) | The default connection is a name that is never registered (`tenancy::NO_TENANT`), so **any** query without a tenant scope errors. Central is only reachable by name (`central` connection, or `tenancy::central(fut)`). |
| `central(fn)` purges the tenant connection | `central(fut)` is a nested scope. The outer tenant connection and its transaction are untouched. |
| tag-wrapped cache (`__call` magic) | Explicit `tenancy::cache` functions that prefix keys with the tenant. Without a tenant they return `Err(NoTenant)`. Global cache stays the plain `laravel::cache`. |
| queue payload hook + worker events | Tenant jobs carry a typed `tenant: TenantId` field. The `tenancy::jobs::scoped` job middleware re-enters the scope; a job without it has no tenant and fails (see §8 for why not hidden context). |

## 2. Data model (central database)

- `tenants (id text pk, name text, data jsonb, db_name text null, status text, created_at, updated_at)`
  - `id` is a validated slug (`[a-z0-9][a-z0-9_-]{0,62}`), matching immocore's hand-picked ids (`dev`, `beos`).
  - `db_name` overrides the generated name (immocore: `dev` → `tenant_scholl_prod`).
  - `status` is `pending | ready | failed`, so provisioning is resumable.
- `tenant_domains (domain text pk, tenant_id fk cascade, is_primary bool, created_at)`
  - The domain is lowercased and may include `:port` (`host.docker.internal:8080`).
  - Many domains per tenant; one is primary, and it's used for URLs when there's no request.

## 3. Modules

| Module | Responsibility | stancl equivalent |
|---|---|---|
| `id` | `TenantId`, `Domain` newtypes with validation and normalisation; the only way names reach SQL | — |
| `context` | task-local `TenantContext`; `current()`, `try_current()`, `run()`, `central()`, `spawn()` | `Tenancy`, `TenantRun`, `central()` |
| `registry` | central queries: find by id or domain, list, create, add domain, delete metadata | Tenant/Domain models |
| `resolver` | `host → tenant` with a TTL cache of **ids only** (not whole rows with secrets); explicit invalidation | `DomainTenantResolver` + `CachedTenantResolver` |
| `database` | `Adapter` (Postgres, MySQL/MariaDB, SQLite) picked from the scheme of `TENANCY_DATABASE_SERVER`: name generation, create, copy, drop, ending sessions, and lazy registration of one named connection per tenant | `PostgreSQLDatabaseManager`, `MySQLDatabaseManager`, `SQLiteDatabaseManager`, `DatabaseTenancyBootstrapper` |
| `middleware` | `require_tenant` (404), `optional_tenant`, `central_only` | `InitializeTenancyByDomain`, `PreventAccessFromCentralDomains`, universal routes |
| `jobs` | `scoped` job middleware | `QueueTenancyBootstrapper` |
| `cache` | tenant-prefixed cache functions | `CacheTenancyBootstrapper` |
| `storage` *(planned)* | tenant path prefix and a scoped disk | `FilesystemTenancyBootstrapper` |
| `url` | `url::to` / `url::route` on the tenant's current or primary domain; works in jobs and console | `tenant_route`, `current_tenant_url` helpers, v4 `RootUrlBootstrapper` |
| `migrate` | run the tenant migration set on one, several or all tenants, with per-tenant error isolation and bounded concurrency | `tenants:migrate`, `runForMultiple` |
| `provision` | `create` → create DB → migrate → ready, with compensation (drop DB) on failure; delete | `JobPipeline[CreateDatabase, MigrateDatabase]` |
| `provider` | `TenancyServiceProvider`: config section, services, commands (`tenants:list`, `tenants:migrate`, `tenants:create`), **boot checks** | `TenancyServiceProvider` |

## 4. Boot checks (configuration you can't get wrong)

The provider refuses to boot when:

- the default DB connection is registered (it must be `NO_TENANT`);
- the central connection is missing;
- `QUEUE`, `SESSION` or `CACHE` database stores have no explicit connection. Laravel Rust falls back to the default connection for these, which would put `jobs` into a tenant database: immocore's df0e47dea.

## 5. Things the framework doesn't give us, and how we cover them

- **URL origin in jobs.** `laravel::url` uses the request origin, or `APP_URL` outside a request, and has no scoped override. `tenancy::url` rewrites the origin to the tenant domain. A small upstream PR (a scoped origin override) would make this unnecessary.
- **Global job middleware.** There's no hook to wrap *every* job, so tenant jobs list `tenancy::jobs::scoped` in `middleware()`. Fallback: a test that walks all job types (later: an upstream global job-middleware hook).
- **`tokio::spawn`.** It doesn't inherit the scope. `tenancy::spawn` does, and `clippy.toml` `disallowed-methods` bans `tokio::spawn` in app code.
- **Pool count.** One pool per tenant database. The prototype registers lazily and keeps them. Next step: LRU idle eviction via `remove_connection`, or PgBouncer.

## 6. Defence in depth (planned after the prototype)

1. **One database user per tenant** (Postgres and MySQL) with access only to its own database. Credentials are encrypted in `tenants.data` (APP_KEY), with a CSPRNG password. A bug can then not even *open* another tenant's database.
2. **Connection assertion.** `init_sql` or a debug listener checks that `current_database()` equals the tenant's database, like v4's `$harden`.
3. **Leak test kit.** Helpers that run the same request as tenant A and B and assert there's no cross-visibility, so apps can generate these per endpoint.

## 7. Testing approach

Integration tests run against a real database. `TENANCY_TEST_DRIVER` selects SQLite (default), Postgres, or MySQL, and the same tests run on each. Each test provisions throw-away tenants with unique ids and drops them afterwards. Core guarantees each get their own test:

- isolation between tenants;
- fail-closed outside a scope;
- `central()` nesting keeps the tenant;
- many concurrent interleaved scopes never cross;
- `tokio::spawn` without `tenancy::spawn` loses the tenant, and `tenancy::spawn` keeps it;
- host identification and 404s;
- job re-scoping;
- cache prefixing;
- URLs.

## 8. Prototype status (2026-12-04)

**Built and tested** on SQLite, Postgres 17, MySQL 8.4, and MariaDB 11: 19 tests (3 unit, 16 integration) pass on each in CI, clippy is clean, and a full run leaves no databases behind.

- `scoping.rs`:
  - provisioning;
  - isolation;
  - fail-closed;
  - `central()` inside an open tenant transaction;
  - 40 interleaved concurrent scopes;
  - `spawn` vs `tokio::spawn`;
  - cache;
  - URLs;
  - copying a tenant.
- `identification.rs`:
  - host → tenant;
  - case and port handling;
  - no suffix matches;
  - central/optional/central-only policies;
  - domain removal;
  - jobs run as their tenant;
  - tenant-less jobs fail;
  - the boot check.

**Learned while building:**

- **The boot check is worth its keep.** The *default* framework config already put the database cache store, the queue and the failed-jobs table on the default connection. The check caught it on the first run.
- **Scope futures are boxed.** Nested scopes (tenant → transaction → central) overflowed the 2 MB test-thread stack in debug builds.
- **The tenant is never implicit for jobs.** Laravel Rust's hidden context *does* reach jobs, but it's shared by the whole unit of work and can't be forked per scope. Using it would race when one request fans out over several tenants (immocore's `CentralLogin` does this). So jobs carry a typed `tenant` field and use `jobs::scoped`.
- **Central migrations run with `migrate --database=central`,** because the default connection is intentionally unusable.
- **Database-agnostic by default.** The registry uses the query builder, and the central tables use the schema builder, so only `database.rs` knows the database. Its `Adapter` is a closed enum, not a trait: three built-in adapters cover Laravel Rust's drivers. A trait can come when an app needs its own adapter.
- **Adapters differ only in DDL.** Postgres copies with `TEMPLATE`. MySQL copies table by table in one session with foreign key checks off. SQLite uses `VACUUM INTO`. Ending sessions before a drop is `pg_terminate_backend` or `KILL`.
- **Driver-specific SQL in tests broke MySQL first.** Tests now use the query builder too, so they show what apps must do: no raw `$1` placeholders.

**Upstream asks for Laravel Rust:**

1. Re-export `Migrator`. The crate depends on the internal `laravel-rust-database` crate, pinned to `=0.1.4`.
2. A scoped URL-origin override.
3. A global job-middleware hook.
4. A way to fork the context for a scope.

**Next, in order:**

1. A database user for each tenant (Postgres and MySQL), with encrypted credentials.
2. A `current_database()` assertion.
3. Tenant storage disks: local plus S3 prefix.
4. Pool eviction.
5. Signed tenant URLs and the central-domain OAuth handoff (`GlobalOauthAttempt`).
6. `tenants:run` and per-tenant scheduling.
7. A test kit: per-worker test tenant, transaction per test, and leak assertions.
8. A cleanup guard for tenants created by tests that panic. Aborted runs during development left databases behind.
9. Wiring it into the app (`src/app.rs`). The app uses SQLite, which the crate now supports.
10. Optional: a Postgres "schema per tenant" adapter for many small tenants.

## 9. Out of scope (immocore doesn't need it)

Resource syncing, subdomain/path/header identification, single-database mode, Redis prefixing. Single-database mode with Postgres RLS can come later behind the same `context` API.
