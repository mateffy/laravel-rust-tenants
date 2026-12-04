# laravel-tenants

Database-per-tenant multi-tenancy for Laravel Rust, on PostgreSQL, MySQL, MariaDB, or SQLite.

Every tenant gets its own database. The tenant is never global state: it's an immutable value scoped to one piece of async work. Outside that scope, queries **fail** instead of going somewhere else.

```rust
tenancy::run(&tenant, async {
    Invoice::query().get().await       // runs in tenant_acme
}).await?;

Invoice::query().get().await           // Err: no tenant, the default connection doesn't exist
```

> Status: prototype. The design and the reasoning behind it are in [`CONCEPT.md`](CONCEPT.md).

---

## Contents

1. [How it works](#how-it-works)
2. [Setup](#setup)
3. [Databases](#databases)
4. [Identifying tenants in HTTP](#identifying-tenants-in-http)
5. [Tenant and central code](#tenant-and-central-code)
6. [Jobs](#jobs)
7. [Cache](#cache)
8. [URLs](#urls)
9. [Background tasks](#background-tasks)
10. [Migrations](#migrations)
11. [Creating and deleting tenants](#creating-and-deleting-tenants)
12. [Commands](#commands)
13. [Testing your app](#testing-your-app)
14. [Rules of thumb](#rules-of-thumb)
15. [API reference](#api-reference)
16. [Limitations](#limitations)

---

## How it works

```
                    ┌──────────── central DB ────────────┐
request ─► host ──► │ tenant_domains → tenants            │
                    └─────────────────────────────────────┘
                                  │ tenant
                                  ▼
             tenancy::run(&tenant, handler)   ← task-local scope
               ├─ tenancy::current()            = acme
               ├─ default DB connection         = "tenant:acme" → tenant_acme
               ├─ tenancy::cache::*             = keys prefixed "tenant:acme:"
               └─ tenancy::url::*               = https://acme.example.com/...
```

There are three connection names:

| Connection | Points at | Used by |
|---|---|---|
| `tenancy:none` (`tenancy::NO_TENANT`) | nothing; it's never registered | the **default** outside a tenant scope, so stray queries error |
| `central` | the central database | `tenants`, `tenant_domains`, users who log in centrally, sessions, queue, cache |
| `tenant:<id>` | `tenant_<id>` | the default inside `tenancy::run`, registered lazily |

The scope lives in a Tokio task-local, so it can't leak:

- it ends when the future completes, errors, panics or is dropped;
- concurrent requests for different tenants never see each other's scope;
- there's nothing to "end" or "revert".

---

## Setup

### 1. Dependency

```toml
# Cargo.toml
[dependencies]
laravel-tenants = { git = "https://github.com/mateffy/laravel-rust-tenants" }
laravel-rust = { version = "0.1", features = ["database-postgres", /* … */] }
```

The default feature is `postgres`. For a different database, turn off the default features and select the database:

```toml
laravel-tenants = { git = "https://github.com/mateffy/laravel-rust-tenants", default-features = false, features = ["sqlite"] }
```

| Feature | Databases |
|---|---|
| `postgres` | PostgreSQL |
| `mysql` | MySQL and MariaDB |
| `sqlite` | SQLite |

The package is called `laravel-tenants`. Its library is called `tenancy`, so you import it as `tenancy`:

```rust
use tenancy::{Tenant, TenantId};

tenancy::run(&tenant, work()).await?;
```

### 2. Environment

```dotenv
# The central database
DB_CENTRAL_URL=postgres://app:secret@127.0.0.1:5432/immocore

# Where tenant databases live: a server without a database name, or a directory for SQLite.
# The scheme selects the adapter (see "Databases").
TENANCY_DATABASE_SERVER=postgres://app:secret@127.0.0.1:5432
TENANCY_DATABASE_PREFIX=tenant_          # acme → tenant_acme
TENANCY_CENTRAL_DOMAINS=immocore.de,admin.immocore.de
TENANCY_POOL_SIZE=5                      # connections per tenant database
TENANCY_RESOLVER_TTL_SECONDS=60          # host → tenant id cache

# Framework stores that use the database must name the central connection.
# Otherwise they'd follow the tenant scope, and the app refuses to boot.
SESSION_CONNECTION=central
DB_CACHE_CONNECTION=central
DB_CACHE_LOCK_CONNECTION=central
DB_QUEUE_CONNECTION=central
DB_QUEUE_FAILED_CONNECTION=central
```

| Variable | Default | Meaning |
|---|---|---|
| `TENANCY_CENTRAL_CONNECTION` | `central` | the connection holding `tenants` and `tenant_domains` |
| `TENANCY_DATABASE_SERVER` | — | the server for tenant databases (`postgres://…`, `mysql://…`, `mariadb://…`), or a directory for SQLite files (`sqlite://storage/tenants`) |
| `TENANCY_DATABASE_PREFIX` | `tenant_` | prefix for generated database names |
| `TENANCY_POOL_SIZE` | `5` | pool size per tenant database |
| `TENANCY_CENTRAL_DOMAINS` | — | comma-separated hosts that serve the central app |
| `TENANCY_RESOLVER_TTL_SECONDS` | `60` | how long a resolved host stays cached |

### 3. Database config

Set the default connection to `NO_TENANT` and add `central`:

```rust
// src/config/database.rs
use laravel::config::database::{ConnectionConfig, Database};
use laravel::config::{self, Env};

#[config::section]
fn database(env: &Env) -> Database {
    let mut database = Database::from_env(env);
    database.apply_env(env);

    database.default = tenancy::NO_TENANT.to_owned();
    database.add_connection("central", ConnectionConfig::new(env.require::<String>("DB_CENTRAL_URL")));

    database
}
```

### 4. Register the provider

```rust
// src/app.rs
use tenancy::TenancyServiceProvider;

pub fn configure() -> ApplicationBuilder {
    Application::configure()
        // Central migrations: the app's own central tables.
        .with_migrations(laravel::db::migrations!("database/migrations"))
        .with_providers(|providers| {
            // Tenant migrations: what every tenant database gets.
            providers.add(TenancyServiceProvider::new(
                laravel::db::migrations!("database/tenant_migrations"),
            ));
        })
        // … routing, middleware, auth
}
```

The provider:

- adds the `tenants` and `tenant_domains` tables to the central migrations;
- registers the tenant migration set;
- registers the `tenants:*` commands;
- **checks the configuration at boot.** The app won't start if any of these hold:
  - the default connection is a real database;
  - `central` is missing;
  - the session, cache, queue or failed-jobs store uses the database without naming a connection.

  A failed boot looks like this:

```
tenancy is misconfigured:
- the `database` cache store has no explicit database connection; it would follow the tenant scope
- the failed jobs table has no explicit database connection; it would follow the tenant scope
```

### 5. Migrate central, create a tenant

```bash
laravel migrate --database=central     # the default connection is intentionally unusable
laravel tenants:create acme "Acme GmbH" --domain acme.immocore.de --domain acme.localhost:8080
laravel tenants:list
# acme [ready] Acme GmbH (acme.immocore.de, acme.localhost:8080)
```

Directory layout in the app:

```
database/
  migrations/           central tables (users, oauth, …)
  tenant_migrations/    tenant tables (properties, contracts, …)
```

---

## Databases

The scheme of `TENANCY_DATABASE_SERVER` selects the adapter. The adapter creates, copies, and drops tenant databases. All other code is the same for each database.

| Adapter | `TENANCY_DATABASE_SERVER` | A tenant database is |
|---|---|---|
| PostgreSQL | `postgres://user:pass@host:5432` | a database on the server |
| MySQL, MariaDB | `mysql://user:pass@host:3306`, `mariadb://…` | a database (schema) on the server |
| SQLite | `sqlite://storage/tenants` | the file `storage/tenants/<name>.sqlite` |

A relative SQLite directory is relative to the application. Query parameters on a server URL, such as `?sslmode=require`, stay on each tenant URL.

| Operation | PostgreSQL | MySQL, MariaDB | SQLite |
|---|---|---|---|
| Create | `CREATE DATABASE … TEMPLATE template0` | `CREATE DATABASE … utf8mb4` | Creates an empty file |
| Copy (`copy_of`) | `CREATE DATABASE … TEMPLATE <source>` | Creates the database, then copies each table and its rows | `VACUUM INTO` |
| Drop | Ends the sessions, then `DROP DATABASE` | Ends the sessions (`KILL`), then `DROP DATABASE` | Deletes the file and its `-wal`, `-shm`, and `-journal` files |
| Admin connection | The `postgres` database on the server | The server without a database | Not necessary |

The differences between the adapters:

- **Copy on PostgreSQL** disconnects all sessions of the source tenant first. PostgreSQL cannot copy a database that has open connections.
- **Copy on MySQL** copies tables and rows only. It does not copy views, triggers, or stored routines. A large tenant takes more time than on PostgreSQL.
- **One primary domain** for each tenant: a partial unique index enforces this on PostgreSQL and SQLite. MySQL has no partial indexes, so there only the registry enforces it.
- **The central database** can use a different driver from the tenant databases. For example, the central tables can be on PostgreSQL and the tenants on SQLite.

The database user must have permission to create and drop databases. SQLite needs write access to the directory.

---

## Identifying tenants in HTTP

Three route middleware resolve the request's host. Matching is exact: no suffix or wildcard matching. It's case-insensitive, ignores `:80`/`:443`, and keeps any other port.

| Middleware | Tenant host | Central host | Unknown host |
|---|---|---|---|
| `require_tenant` | runs as the tenant | 404 | 404 |
| `optional_tenant` | runs as the tenant | runs without a tenant | runs without a tenant |
| `central_only` | 404 | runs without a tenant | 404 |

A tenant whose status isn't `ready` (still provisioning, or failed) gets a **503**.

```rust
// src/routes/web.rs
use tenancy::middleware::{central_only, optional_tenant, require_tenant};

pub fn routes(route: &mut Router) {
    // The tenant app
    route.middleware(require_tenant).group(|route| {
        route.get("/", dashboard::index);
        route.resource("properties", properties::resource());
    });

    // Central: marketing, signup, the OAuth landing page
    route.middleware(central_only).group(|route| {
        route.get("/signup", signup::create);
        route.post("/signup", signup::store);
    });

    // Both: e.g. health or legal pages that adapt to the tenant
    route.middleware(optional_tenant).group(|route| {
        route.get("/imprint", imprint::show);
    });
}
```

Inside `require_tenant` handlers you write ordinary code. Models and `db::default_connection()` hit the tenant database:

```rust
pub async fn index() -> laravel::Result<Inertia> {
    let properties = Property::query().latest().get().await?;  // tenant_acme
    let tenant = tenancy::current()?;                            // Arc<TenantContext>

    inertia::render("properties/index", json!({
        "tenant": tenant.tenant().name,
        "properties": properties,
    }))
}
```

The middleware also adds `tenant=<id>` to the request's log context.

---

## Tenant and central code

| You want | Use |
|---|---|
| the active tenant, required | `tenancy::current()?` → `Err(NoTenant)` outside a scope |
| the active tenant, maybe | `tenancy::try_current()` → `Option` |
| run code as a tenant | `tenancy::run(&tenant, future).await?` |
| run code with no tenant, from inside one | `tenancy::central(future).await` |
| query central tables | `tenancy::registry::central()?` or `db::connection("central")?` |
| run code for many tenants | `tenancy::migrate::for_each_tenant(...)` |

### Running as a tenant

```rust
let tenant = Tenant::find_or_fail(&TenantId::new("acme")?).await?;

let count = tenancy::run(&tenant, async {
    Property::query().count().await
}).await??;   // outer `?`: entering the tenant (unknown, not ready); inner: your code
```

### Reaching central from tenant code

The case immocore hits most is loading the central user or the OAuth state while serving a tenant request. Name the connection; you don't have to leave the tenant scope:

```rust
let user_id: Option<i64> = db::connection("central")?
    .query("SELECT id FROM users WHERE email = $1")
    .bind(&email)
    .scalar()
    .await?;
```

Use `central(…)` when you call code that relies on "no tenant", e.g. helpers that check `try_current().is_none()`. It's a nested scope: the tenant's connection and **any open transaction stay intact**, and the tenant comes back afterwards. This is unlike stancl, where `central()` purges the connection:

```rust
db::default_connection()?.transaction(async |tx| {
    tx.query("INSERT INTO contracts …").statement().await?;

    tenancy::central(async {
        audit::record_login().await      // no tenant in here
    }).await?;

    tx.query("UPDATE properties …").statement().await?;   // same transaction, still tenant_acme
    Ok(())
}).await?;
```

### Working across tenants

`for_each_tenant` runs each tenant in its own scope, `concurrency` at a time. A failing tenant doesn't stop the others:

```rust
use tenancy::migrate::for_each_tenant;

let results = for_each_tenant(Tenant::all().await?, 4, |_tenant| async {
    Ok(Property::query().count().await?)
}).await;

for (id, result) in results {
    match result {
        Ok(count) => tracing::info!(%id, count),
        Err(error) => tracing::error!(%id, %error, "skipped"),
    }
}
```

This replaces `tenancy()->runForMultiple()` and the `CentralLogin` loop over all tenants.

---

## Jobs

Tenant jobs carry their tenant **as a typed field** and wrap themselves in `jobs::scoped`:

```rust
use laravel::queue::{IntoMiddleware, Queueable, job};
use tenancy::TenantId;

#[derive(Queueable)]
pub struct SyncPortal {
    pub tenant: TenantId,
    pub property_id: i64,
}

#[job]
impl SyncPortal {
    fn middleware(&self) -> impl IntoMiddleware {
        tenancy::jobs::scoped(self.tenant.clone())
    }

    async fn handle(self) -> laravel::Result<()> {
        let property = Property::find_or_fail(self.property_id).await?;   // tenant DB
        portal::push(&property).await
    }
}

// Dispatch from tenant code:
laravel::queue::dispatch(SyncPortal { tenant: tenancy::current()?.id().clone(), property_id: 7 }).await?;
```

Why it's explicit rather than captured automatically:

- **What the job targets is visible in its payload.** Nothing depends on what happened to be active at dispatch.
- **Fan-out is safe.** A request that dispatches for several tenants, like the immocore `CentralLogin` loop, can't race on a shared context.
- **Forgetting it fails safely.** A job without `scoped` has no tenant, so its queries error and the job lands in failed jobs. It can't write to another database.

The queue itself (`jobs`, `failed_jobs`) lives on `central`. The boot check enforces this.

---

## Cache

`tenancy::cache` wraps the default cache store and prefixes keys with `tenant:<id>:`:

```rust
use laravel::time::ToSpan;

tenancy::cache::put("dashboard:stats", &stats, 10.minutes()).await?;
let stats: Option<Stats> = tenancy::cache::get("dashboard:stats").await?;
tenancy::cache::has("dashboard:stats").await?;
tenancy::cache::forget("dashboard:stats").await?;

let key = tenancy::cache::key("custom")?;   // "tenant:acme:custom", for other cache APIs
```

- Outside a tenant scope these return `Err(NoTenant)`.
- For global entries use `laravel::cache` directly.
- The prefix is explicit on purpose. Plain `laravel::cache` is **not** tenant-aware: two tenants calling `laravel::cache::get("stats")` read the same entry. In tenant code, use `tenancy::cache`.

---

## URLs

`laravel::url` builds URLs from the request's origin, or from `APP_URL` in jobs and commands. In a job that gives the wrong host (immocore e0c3e3879). `tenancy::url` uses the tenant's domain:

| Where | Domain used |
|---|---|
| in a request | the host the request came in on |
| in jobs, commands, `run(...)` | the tenant's **primary** domain (its first domain) |

```rust
let link = tenancy::url::to("/contracts/7").await?;
// https://acme.immocore.de/contracts/7

let link = tenancy::url::route(contracts::show, [("contract", 7)]).await?;
```

Typical use is mail sent from a queued job:

```rust
async fn handle(self) -> laravel::Result<()> {
    let url = tenancy::url::route(contracts::show, [("contract", self.contract_id)]).await?;
    send_contract_mail(&self.email, &url).await
}
```

---

## Background tasks

`tokio::spawn` starts a fresh task **without** the tenant. Its queries then fail, which is safe but surprising. Use `tenancy::spawn`, which carries both the tenant and Laravel's context:

```rust
let handle = tenancy::spawn(async {
    Property::query().count().await     // still tenant_acme
});
```

Ban the raw spawn in app code:

```toml
# clippy.toml
disallowed-methods = [
    { path = "tokio::spawn", reason = "loses the tenant scope; use tenancy::spawn" },
]
```

---

## Migrations

| Set | Lives in | Runs with |
|---|---|---|
| central | `database/migrations` (+ the crate's `tenants` tables) | `laravel migrate --database=central` |
| tenant | `database/tenant_migrations` | `laravel tenants:migrate`, and automatically on `tenants:create` |

Tenant migrations are ordinary Laravel Rust migrations:

```rust
// database/tenant_migrations/2026_12_02_000000_create_properties_table.rs
use laravel::db::AnyTransaction;

pub async fn migrate(tx: &mut AnyTransaction<'_>) -> laravel::Result<()> {
    tx.query("CREATE TABLE properties (id bigserial PRIMARY KEY, name text NOT NULL)")
        .statement()
        .await?;
    Ok(())
}
```

```bash
laravel tenants:migrate                                  # every ready tenant, 4 at a time
laravel tenants:migrate --tenant acme --tenant beos      # just these
laravel tenants:migrate --concurrency 16
```

```
acme: 2 migration(s) ran
beos: nothing to migrate
dev: relation "properties" already exists
Error: 1 tenant(s) failed to migrate
```

Each tenant is migrated independently: one broken database doesn't block the rest, and the command exits non-zero if any failed. From code: `tenancy::migrate::migrate(&tenant)` or `migrate_many(&ids, concurrency)`.

Deploy order: `migrate --database=central`, then `tenants:migrate`, then restart the workers.

---

## Creating and deleting tenants

```rust
use tenancy::provision::{self, NewTenant};

let tenant = provision::create(
    NewTenant::new(TenantId::new("acme")?, "Acme GmbH")
        .domain(Domain::parse("acme.immocore.de")?)
        .domain(Domain::parse("acme.localhost:8080")?),
).await?;
```

Provisioning is a small state machine:

```
insert (pending) ─► CREATE DATABASE ─► migrate ─► ready ─► add domains
                          │ failure anywhere
                          ▼
                    DROP DATABASE, status = failed   (calling create again retries)
```

- **It never adopts a database it didn't create.** If `tenant_acme` already exists, provisioning fails.
- **Cloning a tenant** (immocore's `tenant:clone`): set `copy_of`. Each adapter copies the database in its own way. Refer to [Databases](#databases).

  ```rust
  let mut new = NewTenant::new(TenantId::new("acme-staging")?, "Acme (staging)");
  new.copy_of = Some(acme.clone());
  provision::create(new).await?;
  ```
- **Custom database name**: `database_name` on the row overrides `prefix + id`. immocore needs this for `dev → tenant_scholl_prod`. There's no builder for it yet; set it in the row.
- **Domains**: `tenant.add_domain(&domain)` (the first one becomes primary; `Err(DomainTaken)` if another tenant has it), `tenant.remove_domain(&domain)` (takes effect immediately; the resolver cache is cleared).
- **Delete**: `provision::delete(tenant)` drops the database, the domains, and the registry row.

Tenant ids are slugs: `[a-z0-9][a-z0-9_-]`, at most 63 characters. `TenantId` and `Domain` are validated newtypes, and they're the only way a name reaches SQL.

---

## Commands

| Command | Does |
|---|---|
| `tenants:list` | id, status, name and domains of every tenant |
| `tenants:create <id> <name> [--domain …]` | provision a tenant (the first domain is primary) |
| `tenants:migrate [--tenant …] [--concurrency N]` | run tenant migrations |

Your own commands that act on tenants take a `--tenant` argument and call `run`:

```rust
#[command("contracts:remind")]
pub async fn remind(#[arg(long)] tenant: String, console: &mut Console) -> laravel::Result<()> {
    let tenant = Tenant::find_or_fail(&TenantId::new(tenant)?).await?;
    let sent = tenancy::run(&tenant, reminders::send_due()).await??;
    console.success(format!("{sent} reminder(s) sent"));
    Ok(())
}
```

---

## Testing your app

Point the app at a throw-away central database, and use a distinct prefix so test tenants can't collide with real ones. SQLite needs no server, so it is the fastest choice for tests:

```rust
// tests/common/mod.rs
pub fn configure() -> ApplicationBuilder {
    app::configure()
        .for_testing(env!("CARGO_MANIFEST_DIR"))
        .with_envs([
            ("TENANCY_DATABASE_SERVER", format!("sqlite://{}/tenants", env!("CARGO_TARGET_TMPDIR"))),
            ("TENANCY_DATABASE_PREFIX", "test_".to_owned()),
            ("TENANCY_CENTRAL_DOMAINS", "central.test".to_owned()),
            ("TENANCY_RESOLVER_TTL_SECONDS", "0".to_owned()),
            ("DB_CENTRAL_URL", format!("sqlite://{}/central.sqlite?mode=rwc", env!("CARGO_TARGET_TMPDIR"))),
        ])
}

pub async fn tenant(label: &str) -> Tenant {
    let id = TenantId::new(format!("{label}-{}", unique_suffix())).unwrap();
    let domain = Domain::parse(&format!("{id}.test")).unwrap();
    provision::create(NewTenant::new(id, label).domain(domain)).await.unwrap()
}
```

Then test as each tenant, by host or by scope:

```rust
#[laravel::test(app = common::create)]
async fn properties_are_per_tenant(app: Application) {
    let (a, b) = (common::tenant("a").await, common::tenant("b").await);

    tenancy::run(&a, PropertyFactory::new().create()).await.unwrap().unwrap();

    app.get("/properties").header("host", format!("{}.test", a.id)).await
        .assert_ok().assert_json_count_at("data", 1);
    app.get("/properties").header("host", format!("{}.test", b.id)).await
        .assert_ok().assert_json_count_at("data", 0);

    common::cleanup([a, b]).await;
}
```

**Write a leak test for every tenant endpoint:** create data as A, request as B, and assert it's invisible.

`tests/common/mod.rs` in this crate is a full working example:

- it runs the same tests on each database;
- it creates and migrates the central database one time for each test process;
- it generates unique ids;
- it cleans up after itself.

Running this crate's own tests:

```bash
cargo test -p laravel-tenants                                # SQLite, no server necessary
TENANCY_TEST_DRIVER=postgres cargo test -p laravel-tenants   # postgres://postgres@127.0.0.1:5432
TENANCY_TEST_DRIVER=mysql cargo test -p laravel-tenants      # mysql://root:secret@127.0.0.1:33306
```

To use a different server, set `TENANCY_TEST_POSTGRES` or `TENANCY_TEST_MYSQL` to its URL. To start a MySQL server for the tests:

```bash
docker run -d --name laravel-tenants-mysql -e MYSQL_ROOT_PASSWORD=secret -p 127.0.0.1:33306:3306 mysql:8.4
```

For MariaDB, use the `mysql` driver and set `TENANCY_TEST_MYSQL=mariadb://root:secret@127.0.0.1:33306`.

CI (`.github/workflows/rust.yml`) runs the tests on SQLite, PostgreSQL 17, MySQL 8.4, and MariaDB 11. It also runs `cargo fmt`, clippy, and a build for each database feature.

The tests create `tenancy_test_central` and one database for each test tenant. They drop the tenant databases at the end. If a test panics, it can leave `tenancy_test_*` databases. Drop them manually.

---

## Rules of thumb

1. **Tenant code never names a database.** It uses models or `db::default_connection()`. Only central code names `"central"`.
2. **Never fall back.** If you catch `NoTenant`, return an error or a 404. Don't retry against central.
3. **Jobs:** a `tenant: TenantId` field plus `jobs::scoped`, always.
4. **Spawning:** `tenancy::spawn`, never `tokio::spawn`.
5. **Cache:** `tenancy::cache` in tenant code. Plain `laravel::cache` is shared by all tenants.
6. **URLs in jobs and mail:** `tenancy::url`.
7. **Look up central data by connection name**, not by leaving the tenant. Use `central(…)` only for code that must see "no tenant".
8. **Run `tenants:migrate` on every deploy.**

---

## API reference

| Item | Notes |
|---|---|
| `run(&Tenant, F) -> Result<F::Output>` | `Err(UnknownTenant/NotReady)` before `F` runs |
| `central(F) -> F::Output` | nested no-tenant scope |
| `current() -> Result<Arc<TenantContext>>` / `try_current()` | `.tenant()`, `.id()`, `.connection()`, `.domain()` |
| `spawn(F) -> JoinHandle` | keeps the tenant and app context |
| `NO_TENANT` | the default connection name |
| `Tenant` | `find`, `find_or_fail`, `all`, `domains`, `primary_domain`, `add_domain`, `remove_domain`, `database_name`; fields `id`, `name`, `data` (JSON), `status` |
| `TenantStatus` | `Pending`, `Ready`, `Failed` |
| `TenantId`, `Domain` | validated newtypes (`TenantId::new`, `Domain::parse`) |
| `middleware::{require_tenant, optional_tenant, central_only}` | route middleware |
| `jobs::scoped(TenantId)` | job middleware |
| `cache::{get, put, has, forget, key}` | tenant-prefixed cache |
| `url::{to, route}` | URLs on the tenant's domain |
| `migrate::{migrate, migrate_many, for_each_tenant}` | migrations and fan-out |
| `provision::{create, delete, NewTenant}` | lifecycle |
| `database::{exists, create, create_from, drop, disconnect, connection_name}` | low-level DB management |
| `database::Adapter` | `Postgres`, `MySql`, `Sqlite`; `Adapter::current()`, `Adapter::for_url(url)` |
| `registry::central()` | the central connection (`AnyConnection`) |
| `Error` | `NoTenant`, `UnknownTenant`, `NotReady`, `DomainTaken`, `TenantExists`, `Misconfigured`, … |

---

## Limitations

This is a prototype. Not done yet, in planned order (details in [`CONCEPT.md` §8](CONCEPT.md#8-prototype-status-2026-12-02)):

1. **A database user for each tenant** (PostgreSQL and MySQL). All tenants currently share one database user, so isolation rests on the connection scoping. Separate users would make another tenant's database unreachable even after a bug. SQLite has no users, so there only file permissions apply.
2. A `current_database()` assertion on tenant connections.
3. Tenant storage disks (local path and S3 prefix).
4. **Pool eviction.** One pool per tenant is kept open forever: 40 tenants × 5 connections = 200 connections. For now, set `TENANCY_POOL_SIZE` and the `max_connections` of the server to match, or use a connection pooler such as PgBouncer or ProxySQL.
5. Signed tenant URLs and the central-domain OAuth handoff.
6. `tenants:run` and per-tenant scheduling. For now, schedule a central task that calls `for_each_tenant`.
7. A test kit, and cleanup for test tenants when a test panics.

Framework gaps it works around:

- **`Migrator`**: Laravel Rust doesn't export it, so the crate pins the internal `laravel-rust-database = "=0.1.4"`. Upgrading Laravel Rust means bumping that pin too.
- **Jobs**: there's no global job middleware hook, so every tenant job must add `jobs::scoped` itself.
- **URLs**: there's no scoped URL origin, which is why `tenancy::url` exists alongside `laravel::url`.

Not planned: subdomain, path or header identification; single-database mode; resource syncing. A PostgreSQL "schema per tenant" adapter is possible later. It uses fewer connections, but it changes the schema of each connection, so it must be opt-in.
