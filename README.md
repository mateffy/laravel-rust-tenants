<p align="center">
  <a href="https://laravel-tenants.mateffy.org"><img src="docs/assets/banner.png" alt="laravel-tenants: isolated databases for your tenants, one Laravel app" width="100%"></a>
</p>

<h3 align="center">
  <a href="https://laravel-tenants.mateffy.org">Website</a>
  &nbsp;·&nbsp;
  <a href="https://laravel-tenants.mateffy.org/#install">Getting started</a>
  &nbsp;·&nbsp;
  <a href="https://laravel-tenants.mateffy.org/#docs">Documentation</a>
  &nbsp;·&nbsp;
  <a href="https://laravel-tenants.mateffy.org/#build">Features</a>
  &nbsp;·&nbsp;
  <a href="https://laravel-tenants.mateffy.org/#tested">Tests</a>
  &nbsp;·&nbsp;
  <a href="CONCEPT.md">Concept</a>
</h3>

<p align="center">
  <a href="https://github.com/mateffy/laravel-rust-tenants/actions/workflows/rust.yml"><img src="https://img.shields.io/github/actions/workflow/status/mateffy/laravel-rust-tenants/rust.yml?branch=main&style=for-the-badge&label=build&labelColor=000000" alt="Build status"></a>
  <a href="https://github.com/mateffy/laravel-rust-tenants/actions/workflows/rust.yml"><img src="https://img.shields.io/badge/coverage-100%25-8ff0a4?style=for-the-badge&labelColor=000000" alt="Line coverage: 100%"></a>
  <a href="https://crates.io/crates/laravel-tenants"><img src="https://img.shields.io/crates/v/laravel-tenants?style=for-the-badge&labelColor=000000&color=ff8fc8" alt="Version on crates.io"></a>
  <a href="https://github.com/laravel/rust-framework"><img src="https://img.shields.io/badge/laravel%20rust-0.2-ff2d20?style=for-the-badge&labelColor=000000&logo=laravel&logoColor=white" alt="For Laravel Rust 0.2"></a>
</p>

---

**Database-per-tenant multi-tenancy for Laravel Rust, on PostgreSQL, MySQL, MariaDB, or SQLite.**

Every tenant gets its own database, or on PostgreSQL, if you choose, its own schema in one database. The tenant is never global state: it's an immutable value scoped to one piece of async work. Outside that scope, queries **fail** instead of going somewhere else.

```rust
tenancy::run(&tenant, async {
    Invoice::query().get().await       // runs in tenant_acme
}).await?;

Invoice::query().get().await           // Err: no tenant, the default connection doesn't exist
```

> Status: prototype. The design and the reasoning behind it are in [`CONCEPT.md`](CONCEPT.md).

> laravel-tenants is an independent project. It is not an official Laravel product. It is not affiliated with or endorsed by Laravel or the Laravel team. "Laravel" is a trademark of Laravel Holdings Inc.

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
9. [Signed URLs](#signed-urls)
10. [Tenant tokens: webhooks, OAuth, and login handoff](#tenant-tokens-webhooks-oauth-and-login-handoff)
11. [Files](#files)
12. [Background tasks](#background-tasks)
13. [Migrations](#migrations)
14. [Creating and deleting tenants](#creating-and-deleting-tenants)
15. [Commands](#commands)
16. [Testing your app](#testing-your-app)
17. [Development](#development)
18. [Rules of thumb](#rules-of-thumb)
19. [API reference](#api-reference)
20. [Tested to break](#tested-to-break)
21. [Limitations](#limitations)
22. [Why one database per tenant](#why-one-database-per-tenant)
23. [Inspiration](#inspiration)
24. [Disclaimer](#disclaimer)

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
laravel-tenants = "0.3"
laravel-rust = { version = "0.2", features = ["database-postgres", /* … */] }
```

The default feature is `postgres`. For a different database, turn off the default features and select the database:

```toml
laravel-tenants = { version = "0.3", default-features = false, features = ["sqlite"] }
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
DB_CENTRAL_URL=postgres://app:secret@127.0.0.1:5432/yourapp

# Where tenant databases live: a server without a database name, or a directory for SQLite.
# The scheme selects the adapter (see "Databases").
TENANCY_DATABASE_SERVER=postgres://app:secret@127.0.0.1:5432
# Or a schema for each tenant, in one PostgreSQL database (see "A schema for each tenant"):
# TENANCY_DATABASE_SERVER=postgres://app:secret@127.0.0.1:5432/yourapp
# TENANCY_POSTGRES_SCHEMAS=true
TENANCY_DATABASE_PREFIX=tenant_          # acme → tenant_acme
TENANCY_CENTRAL_DOMAINS=yourapp.com,admin.yourapp.com
TENANCY_POOL_SIZE=5                      # connections per tenant database
TENANCY_MAX_POOLS=100                    # open tenant pools; unused ones close first
TENANCY_RESOLVER_TTL_SECONDS=60          # host → tenant id cache
# TENANCY_PATH_PREFIX=/@                 # tenant paths: yourapp.com/@acme/...
TENANCY_DATABASE_USERS=false             # true: a database user for each tenant
TENANCY_DISK=local                       # the disk for tenant files

# Framework stores that use the database must name the central connection.
# Otherwise they'd follow the tenant scope, and the app refuses to boot.
SESSION_CONNECTION=central
DB_CACHE_CONNECTION=central
DB_CACHE_LOCK_CONNECTION=central
DB_QUEUE_CONNECTION=central
DB_QUEUE_FAILED_CONNECTION=central
DB_WORKFLOW_CONNECTION=central
```

| Variable | Default | Meaning |
|---|---|---|
| `TENANCY_CENTRAL_CONNECTION` | `central` | the connection holding `tenants` and `tenant_domains` |
| `TENANCY_DATABASE_SERVER` | — | the server for tenant databases (`postgres://…`, `mysql://…`, `mariadb://…`), or a directory for SQLite files (`sqlite://storage/tenants`) |
| `TENANCY_POSTGRES_SCHEMAS` | `false` | `true`: a schema for each tenant in the PostgreSQL database that `TENANCY_DATABASE_SERVER` names. Refer to [A schema for each tenant](#a-schema-for-each-tenant-postgresql) |
| `TENANCY_DATABASE_PREFIX` | `tenant_` | prefix for generated database (or schema) names |
| `TENANCY_POOL_SIZE` | `5` | pool size per tenant database |
| `TENANCY_MAX_POOLS` | `100` | the most tenant pools that stay open; `0` is no limit. Refer to [Connection pools](#connection-pools) |
| `TENANCY_POOL_IDLE_SECONDS` | `300` | how long an unused connection of a tenant pool stays open |
| `TENANCY_DATABASE_USERS` | `false` | a database user for each tenant (PostgreSQL, MySQL). Refer to [A database user for each tenant](#a-database-user-for-each-tenant) |
| `TENANCY_CENTRAL_DOMAINS` | — | comma-separated hosts that serve the central app |
| `TENANCY_RESOLVER_TTL_SECONDS` | `60` | how long a resolved host stays cached |
| `TENANCY_PATH_PREFIX` | empty | the path that starts tenant paths, such as `/@`. Empty means no path identification. Refer to [Identifying tenants by path](#by-path). |
| `TENANCY_DISK` | `local` | the disk that holds the files of each tenant |
| `TENANCY_DISK_PREFIX` | `tenants` | the directory on that disk for the tenant directories |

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

// Central migrations: the app's own central tables.
laravel::db::migrations!(fn migrations = "database/migrations");
// Tenant migrations: what every tenant database gets.
laravel::db::migrations!(fn tenant_migrations = "database/tenant_migrations");

pub fn configure() -> ApplicationBuilder {
    Application::configure()
        .with_migrations(migrations())
        .with_providers(|providers| {
            providers.add(TenancyServiceProvider::new(tenant_migrations()));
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
laravel tenants:create acme "Acme GmbH" --domain acme.yourapp.com --domain acme.localhost:8080
laravel tenants:list
# acme [ready] Acme GmbH (acme.yourapp.com, acme.localhost:8080)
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
| PostgreSQL, schemas | `postgres://user:pass@host:5432/yourapp`, and `TENANCY_POSTGRES_SCHEMAS=true` | a schema in the database `yourapp` |
| MySQL, MariaDB | `mysql://user:pass@host:3306`, `mariadb://…` | a database (schema) on the server |
| SQLite | `sqlite://storage/tenants` | the file `storage/tenants/<name>.sqlite` |

A relative SQLite directory is relative to the application. Query parameters on a server URL, such as `?sslmode=require`, stay on each tenant URL.

| Operation | PostgreSQL | PostgreSQL, schemas | MySQL, MariaDB | SQLite |
|---|---|---|---|---|
| Create | `CREATE DATABASE … TEMPLATE template0` | `CREATE SCHEMA` | `CREATE DATABASE … utf8mb4` | Creates an empty file |
| Copy (`copy_of`) | `CREATE DATABASE … TEMPLATE <source>` | Copies each object, in one transaction | Creates the database, then copies each table and its rows | `VACUUM INTO` |
| Drop | `DROP DATABASE … WITH (FORCE)`, which also ends the sessions (PostgreSQL 13 or later) | Ends the sessions of the schema, then `DROP SCHEMA … CASCADE` | Ends the sessions (`KILL`), then `DROP DATABASE` | Deletes the file and its `-wal`, `-shm`, and `-journal` files |
| Admin connection | The `postgres` database on the server | The database of the schemas | The server without a database | Not necessary |

The differences between the adapters:

- **Copy on PostgreSQL** disconnects all sessions of the source tenant first. PostgreSQL cannot copy a database that has open connections.
- **Copy on PostgreSQL schemas** copies sequences, tables, rows, defaults, constraints, indexes, and foreign keys, with their names. It refuses a source schema that has views, materialized views, routines, types, triggers, rules, row security policies, or partitioned or inherited tables, and then creates no schema.
- **Copy on MySQL** copies tables and rows only. It does not copy views, triggers, stored routines, or foreign keys. A large tenant takes more time than on PostgreSQL. If the copy fails, provisioning drops the new database.
- **Copy from a tenant without a database** fails on all adapters. It does not create an empty tenant.
- **One primary domain** for each tenant: a partial unique index enforces this on PostgreSQL and SQLite. MySQL has no partial indexes, so there only the registry enforces it.
- **The central database** can use a different driver from the tenant databases. For example, the central tables can be on PostgreSQL and the tenants on SQLite.

The database user must have permission to create and drop databases. With PostgreSQL schemas, it must have permission to create schemas in the database (`CREATE` on the database). SQLite needs write access to the directory.

### Database names

A tenant database (or schema) is named with the prefix and the id: `acme-prod` gets `tenant_acme-prod`. The id stays as it is, so two ids never share a database. A name can contain `a-z`, `0-9`, `_`, and `-`, and has a maximum of 63 characters. The crate always quotes the name in SQL. Outside tools must quote it too, because of the `-`.

The registry stores the name when it creates the tenant. If you change `TENANCY_DATABASE_PREFIX` later, current tenants keep their databases.

### The database check on each connection

Each new connection of a tenant pool first makes sure that it is in the tenant's database. If it is in a different database, the connection fails, and no query runs. This stops a wrong server URL, a proxy, or a connection pooler that routes to a different database. PostgreSQL checks `current_database()`, MySQL checks `DATABASE()`, and SQLite checks the file of the connection. With PostgreSQL schemas, the connection first sets its search path to the tenant schema. Then it checks `current_database()` and `current_schema()`.

### A schema for each tenant (PostgreSQL)

With `TENANCY_POSTGRES_SCHEMAS=true`, each tenant gets a schema in one PostgreSQL database instead of a database of its own. `TENANCY_DATABASE_SERVER` names that database. It can be the central database:

```dotenv
DB_CENTRAL_URL=postgres://app:secret@127.0.0.1:5432/yourapp
TENANCY_DATABASE_SERVER=postgres://app:secret@127.0.0.1:5432/yourapp
TENANCY_POSTGRES_SCHEMAS=true
```

The central tables stay in `public`. The tenant `acme` gets the schema `tenant_acme`. All other code is the same: tenant queries, migrations, jobs, copies, and commands.

Use it when:

- Your PostgreSQL host gives you one database, or limits the number of databases.
- You want one database to back up and restore, and one connection pool in a pooler such as PgBouncer.
- You want to run reports across tenants in SQL, with the server user.

How a tenant connection stays in its schema:

- **The search path holds only the tenant schema**, not `public`. An unqualified name, such as `users`, never reaches a central table, also when the tenant schema has no table of that name.
- **The check on each connection** fails if the connection is not in the tenant schema of that database. Refer to [The database check on each connection](#the-database-check-on-each-connection).
- **Each connection has the application name `tenancy:<schema>`.** Thus you see the tenant of each session in `pg_stat_activity`, and `drop` ends the sessions of the schema in all processes, as `DROP DATABASE … WITH (FORCE)` does.

What is different from a database for each tenant:

- **The isolation is weaker without tenant users.** A query that names another schema, such as `SELECT * FROM tenant_globex.invoices`, can read it, because all tenants use the same server user. With `TENANCY_DATABASE_USERS=true`, each tenant user can use only its own schema. Refer to [A database user for each tenant](#a-database-user-for-each-tenant). Turn it on in production.
- **A pooler in transaction mode can mix schemas.** The search path is a setting of the session. PgBouncer in transaction mode gives each transaction a server connection that can come from a different tenant. Use session mode, or turn on `TENANCY_DATABASE_USERS`: PgBouncer then keeps a pool for each user, and each tenant user has its schema as its default search path.
- **The number of connections is the same.** Each tenant still has its own pool. Refer to [Connection pools](#connection-pools).
- **Objects of extensions in `public`**, such as the functions of `pgcrypto`, are not on the search path. Qualify them, such as `public.gen_random_bytes(16)`.
- **Schema names that PostgreSQL reserves**, such as `public` or names that start with `pg_`, are refused. Do not give a database user the name of a tenant schema: the default search path starts with `"$user"`, so that user's central queries would go to the schema.
- **A copy** supports tables and sequences, not views, routines, or types. Refer to the list above.

### A database user for each tenant

With `TENANCY_DATABASE_USERS=true`, provisioning gives each tenant its own database user on PostgreSQL and MySQL. That user can use only the tenant's database. Thus a bug in the application can't reach another tenant's database, because the credentials of one tenant don't open it.

- The user gets a random name and password. The registry keeps the password encrypted with `APP_KEY`.
- The tenant's connections log in as that user. The server user in `TENANCY_DATABASE_SERVER` still creates and drops databases.
- On PostgreSQL the user owns the database and everything in it, and only that user may connect. On MySQL the user gets all privileges on the database only.
- With PostgreSQL schemas, the user owns the schema and everything in it, and has the schema as its default search path in the database. It cannot use other tenant schemas or read the central tables. It connects with the `CONNECT` right of `PUBLIC`. If you revoked that right, grant `CONNECT` to the tenant users. Like every PostgreSQL user, it can see the names of other schemas and tables in the system catalogs, but not their rows.
- A copy (`copy_of`) gets a user of its own. `delete` drops the user with the database.
- `tenants:isolate` gives existing tenants a user. Their data stays.

The server user needs permission to create users or roles. On PostgreSQL, use a superuser, or a role with `CREATEROLE` that can act as the roles it creates. On PostgreSQL every user can connect to a database by default. So also revoke that for the central database, unless it also holds the tenant schemas:

```sql
REVOKE CONNECT ON DATABASE yourapp FROM PUBLIC;
```

SQLite has no users. There, only the file permissions of the tenant files apply.

### Connection pools

Each tenant has its own pool of connections. A pool opens on the first query of the tenant. Unused connections close after `TENANCY_POOL_IDLE_SECONDS`.

When more than `TENANCY_MAX_POOLS` pools are open, the least recently used pools close, but only pools that no scope uses. A scope, and each task that `tenancy::spawn` starts in it, holds its pool open. So a running request never loses its pool. When every pool is in use, the limit waits until a scope ends. The next scope of a closed pool opens it again.

The most connections to the server are thus about `TENANCY_MAX_POOLS × TENANCY_POOL_SIZE`, plus the central connections. Set the `max_connections` of the server to match. A task that `laravel::task::spawn` starts holds no lease. Its pool can close, and then its queries fail.

---

## Identifying tenants in HTTP

Identification finds the tenant of a request. Isolation does not change with it: whichever way you identify the tenant, the request then runs in a tenant scope, and its queries go to the tenant's database only.

There are three ways to identify the tenant:

| Way | Tenant URL | Use it when |
|---|---|---|
| [By host](#by-host) (default) | `acme.yourapp.com/invoices`, `invoices.acme.com` | Each tenant can have its own subdomain or domain. You need a wildcard DNS record and a wildcard TLS certificate for subdomains. |
| [By path](#by-path) | `yourapp.com/@acme/invoices` | All tenants share one domain. For example, your host does not support wildcard domains, or you do not want to manage DNS. |
| [In your own way](#in-your-own-way) | anything | The request names the tenant in a different way: an API key, a header, or a claim in a token. |

You can use more than one way in the same application. For example, tenant paths for the web app, custom domains for some tenants, and API keys for the API.

### The route middleware

Three route middleware decide which routes run as a tenant:

| Middleware | Tenant host or tenant path | Central host | Unknown host |
|---|---|---|---|
| `require_tenant` | runs as the tenant | 404 | 404 |
| `optional_tenant` | runs as the tenant | runs without a tenant | runs without a tenant |
| `central_only` | 404 | runs without a tenant | 404 |

A tenant path with a tenant that is not in the registry gets 404 from all three middleware.

A tenant whose status is not `ready` (still provisioning, or failed) gets a **503**.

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

    // Both: for example, legal pages that show the tenant's name when there is a tenant
    route.middleware(optional_tenant).group(|route| {
        route.get("/imprint", imprint::show);
    });
}
```

Inside `require_tenant` handlers you write ordinary code. Models and `db::default_connection()` use the tenant database:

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

Each middleware also adds `tenant=<id>` to the log context of the request.

### By host

Host identification is the default. It needs no setup. Each domain in the registry belongs to one tenant: add domains with `NewTenant::domain` when you create the tenant, or with `Tenant::add_domain` later. The hosts in `TENANCY_CENTRAL_DOMAINS` are central.

The middleware compares the full host. There is no suffix or wildcard matching: `xacme.yourapp.com` does not match `acme.yourapp.com`. Before it compares, it changes the host to one spelling:

- It changes the host to lowercase.
- It removes one trailing dot.
- It removes the ports 80 and 443. It keeps all other ports, so `acme.localhost:8080` and `acme.localhost:8081` are two different domains.
- It accepts IPv4 addresses, with or without a port. It does not accept IPv6 addresses.

A host that is not a correct domain name gets no tenant. Examples are `user@acme.test`, `a.test,b.test`, and `аcme.test` with a Cyrillic `а`.

The middleware reads only the `Host` header of the request. It ignores `X-Forwarded-Host` and `Forwarded`, unless you trust the proxy. Refer to "Trusting proxies" in the Laravel Rust middleware documentation.

The resolver caches `host → tenant id` for `TENANCY_RESOLVER_TTL_SECONDS`. It never caches tenant rows. `add_domain` and `remove_domain` clear the cache entry on the server that makes the change. Other servers see the change when their entry expires.

`Tenant::add_domain` does not check who owns the domain. If tenants enter their own domains, such as `notes.acme.com`, use [laravel-tenants-domains](https://github.com/mateffy/laravel-rust-tenants/tree/main/domains): a tenant proves that it owns the domain with a DNS TXT record, and only then does the crate add the domain.

### By path

Path identification puts tenants on the central domain, such as `yourapp.com/@acme/invoices`.

#### Set it up

1. Set the prefix of tenant paths:

   ```bash
   TENANCY_PATH_PREFIX=/@
   ```

2. Add the global middleware `identify_by_path`:

   ```rust
   // src/app.rs
   .with_middleware(|middleware, _| {
       middleware.append(tenancy::middleware::identify_by_path);
   })
   ```

3. Register the tenant routes under `PATH_ROUTES`:

   ```rust
   // src/routes/web.rs
   use tenancy::middleware::{PATH_ROUTES, central_only, require_tenant};

   route.prefix(PATH_ROUTES).middleware(require_tenant).group(|route| {
       route.get("/", dashboard::index);              // yourapp.com/@acme
       route.get("/invoices", invoices::index);       // yourapp.com/@acme/invoices
   });
   route.middleware(central_only).group(|route| {
       route.get("/", home::show);                    // yourapp.com
   });
   ```

#### How a request moves

For `GET yourapp.com/@acme/invoices`:

1. `identify_by_path` sees a central host and a path that starts with the prefix.
2. It reads the tenant id `acme`. A tenant id that is not valid, such as `ACME` or `%61cme`, gets 404.
3. It changes the path that the router sees to `/_tenancy/invoices`. `PATH_ROUTES` is `/_tenancy`.
4. The router finds the route `invoices::index` under `PATH_ROUTES`.
5. `require_tenant` finds `acme` in the registry and runs the route as `acme`. A tenant that is not in the registry gets 404.

The request keeps its URL. `request.path()`, `request.url()`, and the Inertia page URL show `/@acme/invoices`. Only the router sees the internal path.

On a central domain, the internal path itself gets 404: `yourapp.com/_tenancy/invoices` is not a second way in.

#### Choose a prefix

The prefix must start with `/`. Its last character must be a character that no tenant id has. A tenant id has only lowercase letters, digits, and `-`. These prefixes are correct:

| Prefix | Tenant URL |
|---|---|
| `/@` | `yourapp.com/@acme/invoices` |
| `/t/` | `yourapp.com/t/acme/invoices` |
| `/workspaces/` | `yourapp.com/workspaces/acme/invoices` |
| `/~` | `yourapp.com/~acme/invoices` |

This rule makes sure that a tenant path can never look like a central path. With the prefix `/t/`, the central page `/terms` stays central. The application does not boot with a prefix that does not obey the rule, such as `/t` or `/`.

There is no prefix `/`, for URLs such as `yourapp.com/acme`. With it, a tenant id could hide a central page: a sign-up with the id `pricing` or `login` would take over `yourapp.com/pricing` or `yourapp.com/login`. With self-service sign-up, any user can choose the id. Thus the crate requires a prefix.

#### URLs and redirects

`tenancy::url` builds URLs under the tenant path. Refer to [URLs](#urls).

Redirects stay in the tenant. In a tenant path, these `Location` values move under the tenant path:

- A relative path, such as `/login` from `Authenticate`. It becomes `/@acme/login`.
- A route under `PATH_ROUTES`, such as `Redirect::route(invoices::index)`. It becomes `https://yourapp.com/@acme/invoices`.

Other redirects do not change. To send the user to a central page, redirect to its full URL, such as `laravel::url::to("/pricing")`.

The middleware cannot change links in your HTML or your frontend. Put the tenant path before each link. For example, give each page the path of `tenancy::url::to("")`, which is `/@acme`, and write links as `${base}/invoices`.

#### Sessions with tenant paths

All tenants share one host, and thus one session cookie. The session check in [Sessions](#sessions) still applies. A user who opens a second tenant gets a fresh session and must sign in again. To keep several tenants signed in at the same time, use host identification.

#### Tenant paths and tenant domains together

The routes under `PATH_ROUTES` also answer on tenant domains, at every path. If `acme` has the domain `acme.com`, then `yourapp.com/@acme/invoices` and `acme.com/invoices` run the same route as the same tenant. On a tenant domain, `tenancy::url` builds URLs on that domain, and the internal path gets 404: `acme.com/_tenancy/invoices` is not a second way in.

Requests to an unknown host do not change.

### In your own way

Some requests name the tenant in a different way. Examples are an API key, a header from a trusted service, or a claim in a signed token. For these requests, write your own middleware. When it knows the tenant, it calls `tenancy::middleware::run_as`:

```rust
pub async fn run_as(tenant: Tenant, request: Request, next: Next) -> laravel::Result<Response>
```

`run_as` does the same steps as `require_tenant` after identification:

- A tenant that is not `ready` gets a 503.
- The session, if the route has one, is bound to the tenant. Refer to [Sessions](#sessions).
- `tenancy::current()`, the tenant database, `tenancy::storage`, and the cache key prefix belong to the tenant until the response is ready.
- `tenancy::url` builds URLs on the host of the request.
- The log context gets `tenant=<id>`.

Your middleware decides who can name which tenant. `run_as` does not check this.

#### Example: an API key

The API key names the tenant, and only the holder of the key knows it. Store a hash of each key in a central table. `ApiKey` is a model of your application, with `hash` and `find_by_hash` functions that you write:

```rust
// src/http/middleware/tenant_from_api_key.rs
use laravel::http::{Next, Request, Response, middleware};
use tenancy::{Tenant, TenantId};

use crate::models::ApiKey; // #[model(connection = "central")]

#[middleware]
pub async fn tenant_from_api_key(request: Request, next: Next) -> laravel::Result<Response> {
    let Some(key) = request.bearer_token() else {
        laravel::abort!(401)
    };
    let Some(api_key) = ApiKey::find_by_hash(&ApiKey::hash(key)).await? else {
        laravel::abort!(401)
    };
    let id = TenantId::new(&api_key.tenant_id)?;
    let Some(tenant) = Tenant::find(&id).await? else {
        laravel::abort!(401)
    };
    tenancy::middleware::run_as(tenant, request, next).await
}
```

```rust
// src/routes/api.rs
route.middleware(tenant_from_api_key).group(|route| {
    route.get("/invoices", api::invoices::index); // runs as the tenant of the key
});
```

#### Example: a header from a trusted service

An internal service names the tenant in a header. A shared secret proves that the request comes from the service, not from a user. The example compares the secret in constant time with the [`constant_time_eq`](https://crates.io/crates/constant_time_eq) crate:

```rust
#[middleware]
pub async fn tenant_from_service(request: Request, next: Next) -> laravel::Result<Response> {
    let secret = laravel::config().section::<ServiceConfig>().secret.clone(); // your config section
    let given = request.header("x-service-secret").unwrap_or_default();
    if !constant_time_eq::constant_time_eq(given.as_bytes(), secret.as_bytes()) {
        laravel::abort!(401)
    }
    let Some(id) = request.header("x-tenant").and_then(|id| TenantId::new(id).ok()) else {
        laravel::abort!(404)
    };
    let Some(tenant) = Tenant::find(&id).await? else {
        laravel::abort!(404)
    };
    tenancy::middleware::run_as(tenant, request, next).await
}
```

Do not trust a tenant header alone. Any client can set a header.

#### Rules for your own middleware

- Check that the caller may use the tenant before you call `run_as`. For a signed-in user, check that the user belongs to the tenant.
- Answer an unknown or invalid tenant with an error, such as 401 or 404. Do not continue without a tenant.
- Load the tenant with `Tenant::find` for each request. Do not keep `Tenant` values between requests: the registry can change.
- Do not call `run_as` for a tenant that a different middleware already identified on the same route.
- If the route has a session, a change of tenant empties the session. Thus a "current workspace" that the user selects and the session stores does not work with `run_as`: the session is emptied when the selection changes. Put the tenant in the URL (by host or by path) instead.

#### Tenant tokens

For webhooks and other URLs on the central domain, `middleware::signed_tenant(purpose)` reads the tenant from a signed token in the URL. Refer to [Tenant tokens](#tenant-tokens-webhooks-oauth-and-login-handoff).

### Sessions

The session table is in the central database. Thus one session ID works on the host of each tenant, and on central hosts. Each middleware binds each session to its owner: the tenant of the host, or the central app.

1. On the first request, the middleware stores the owner in the session, under `tenancy::middleware::SESSION_KEY`. A central session gets `tenancy::middleware::CENTRAL_SESSION`.
2. On each request after that, the middleware compares the stored owner with the owner of the host.
3. If the two are different, the middleware empties the session and gives it a new ID, before the handler runs.

Thus a user of tenant A cannot copy a session cookie to the host of tenant B and sign in there as the user with the same ID. No data goes from one tenant to another, or between a tenant and the central app. This also works when the session cookie is shared across subdomains (`SESSION_DOMAIN=.yourapp.com`): a user who goes from one host to another gets a fresh session. Routes without a session, such as `api` routes, do not do this check.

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

The most frequent case is loading the central user or the OAuth state while serving a tenant request. Name the connection; you don't have to leave the tenant scope:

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
- **Fan-out is safe.** A request that dispatches for several tenants, such as a central login that dispatches for each tenant of a user, can't race on a shared context.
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

`laravel::url` builds URLs from the request's origin, or from `APP_URL` in jobs and commands. In a job, that gives the wrong host. `tenancy::url` uses the tenant's domain, or its tenant path:

| Where | URLs start with |
|---|---|
| in a request on a tenant host | the host the request came in on |
| in a request on a tenant path | the tenant path, such as `https://yourapp.com/@acme` |
| in jobs, commands, `run(...)` | the tenant's **primary** domain (its first domain) |
| in jobs, commands, `run(...)`, for a tenant without a domain | the tenant path on `APP_URL`, if `TENANCY_PATH_PREFIX` is set |

```rust
let link = tenancy::url::to("/contracts/7").await?;
// https://acme.yourapp.com/contracts/7

let link = tenancy::url::route(contracts::show, [("contract", 7)]).await?;
```

For a tenant host, only the host changes. The scheme, port, path, query, and fragment stay as they are. For a tenant path, the tenant path also goes before the path, and the internal `PATH_ROUTES` prefix goes away. A URL on a different host also stays as it is: `tenancy::url::to("https://example.com/x")` returns `https://example.com/x`.

Typical use is mail sent from a queued job:

```rust
async fn handle(self) -> laravel::Result<()> {
    let url = tenancy::url::route(contracts::show, [("contract", self.contract_id)]).await?;
    send_contract_mail(&self.email, &url).await
}
```

---

## Signed URLs

`tenancy::url::signed_route` and `temporary_signed_route` sign a URL for the tenant's domain. The signature covers the host, so the URL fails on every other host, also on the hosts of other tenants. Check the signature with Laravel's `ValidateSignature` middleware on the tenant route:

```rust
// In a job or a mail, as the tenant:
let link = tenancy::url::temporary_signed_route(invoices::download, 7.days(), 42).await?;
// https://acme.yourapp.com/invoices/42/download?expires=…&signature=…

// The tenant route:
route.middleware(require_tenant).group(|route| {
    route.get("/invoices/{invoice}/download", invoices::download).middleware(ValidateSignature);
});
```

---

## Tenant tokens: webhooks, OAuth, and login handoff

Some requests belong to a tenant but arrive on a central URL: a webhook from Stripe, or the OAuth callback after a login, because providers accept only fixed URLs. A tenant token names the tenant in such a URL. It also hands a login from the central domain over to the tenant's domain.

A token is encrypted and authenticated with `APP_KEY`, so nobody can read or change it. It works only for its purpose and its tenant, and only while the tenant is ready.

```rust
use tenancy::tokens;

let token = tokens::issue(&tenant, "webhook:stripe").to_token()?;          // long-lived
let state = tokens::issue(&tenant, "oauth")
    .payload(json!({ "return_to": "/dashboard" }))
    .expires_in(Duration::from_secs(600))
    .to_token()?;                                                           // expires
let login = tokens::issue(&tenant, "login")
    .payload(json!({ "user": user.id }))
    .expires_in(Duration::from_secs(60))
    .once()
    .to_token()?;                                                           // works one time
```

**Webhooks.** Give each tenant its own webhook URL with a token in it. The `signed_tenant` middleware runs the route as the tenant of the token. An invalid token gets 404.

```rust
routing.api(|route| {
    route.post("/webhooks/stripe/{tenant_token}", webhooks::stripe)
        .middleware(tenancy::middleware::signed_tenant("webhook:stripe"));
});
```

**OAuth.** Send the token as the OAuth `state`. The central callback gets the tenant back with `tokens::redeem(&state, "oauth")`.

**Login handoff.** After the central login, redirect to the tenant's domain with a single-use token. The tenant route redeems it with `tokens::redeem_here(&token, "login")`, which also makes sure that the token belongs to the tenant of the host, and then signs the user in. A token shown on a different host is refused, and it stays usable on its own host.

To stop all tokens of a tenant, for example a webhook URL that leaked, call `tenant.revoke_tokens()`. Tokens of a deleted tenant don't work for a later tenant with the same id.

---

## Files

`tenancy::storage::disk()` gives the active tenant a directory of its own on the disk that `TENANCY_DISK` names: `tenants/acme/` on the `local` or the `s3` disk.

```rust
let disk = tenancy::storage::disk()?;
disk.put("invoices/7.pdf", pdf).await?;      // tenants/acme/invoices/7.pdf
let pdf = disk.get("invoices/7.pdf").await?;
let all = disk.all_files().await?;           // relative to the tenant's directory
```

- Each path is relative to the tenant's directory. A path that could leave it, such as `../globex/x` or `/etc/passwd`, gets `Err(InvalidPath)`.
- Without a tenant, `disk()` returns `Err(NoTenant)`. For code outside the scope, use `storage::disk_of(&tenant.id)`.
- `provision::delete` deletes the tenant's files. A copy (`copy_of`) gets the files of its source.

---

## Background tasks

The tenant follows the default database connection. This table shows which spawn keeps the tenant:

| Spawn | Tenant | Laravel context |
|---|---|---|
| `tenancy::spawn` | kept, with the domain of the request | kept |
| `laravel::task::spawn`, `laravel::task::spawn_blocking` | kept, without the domain of the request | kept |
| `tokio::spawn` | lost | lost |

```rust
let handle = tenancy::spawn(async {
    Property::query().count().await     // still tenant_acme
});
```

Laravel copies the default connection into the tasks that it spawns. This crate gives each of these tasks the tenant of that connection. Thus `tenancy::current()` and the database always agree.

A spawned task keeps its tenant after the scope that spawned it ends. For example, a task that a request for `acme` spawns writes to `tenant_acme`, also after the response is sent. When you delete the tenant, its tasks lose the tenant, and their queries fail.

`tokio::spawn` starts a task without the Laravel context. Laravel helpers panic in such a task. Ban it in app code:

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
laravel tenants:migrate --tenant acme --tenant globex      # just these
laravel tenants:migrate --concurrency 16
```

```
acme: 2 migration(s) ran
globex: nothing to migrate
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
        .domain(Domain::parse("acme.yourapp.com")?)
        .domain(Domain::parse("acme.localhost:8080")?),
).await?;
```

Provisioning is a small state machine:

```
insert (pending) ─► CREATE DATABASE ─► database user* ─► copy files* ─► migrate ─► add domains ─► ready
                          │ failure at any step                     * if enabled, or for copies
                          ▼
     remove the new domains, DROP DATABASE and its user, delete the files, status = failed
     (call create again to retry)
```

- **It never adopts or drops a database that it did not create.** Before it creates the database, it makes sure that no database has that name. If `tenant_acme` exists, provisioning fails, and `tenant_acme` stays as it is.
- **Two tenants never share a database.** The ids `a-b` and `a_b` both give the name `tenant_a_b`. The registry stores the database name of each tenant, with a unique index. The second tenant gets `Err(DatabaseTaken)`.
- **The database name** is the prefix plus the id, with `-` changed to `_`. The registry stores it when it creates the tenant. If you change `TENANCY_DATABASE_PREFIX` later, current tenants keep their databases. A name longer than 63 characters gives `Err(Misconfigured)` before the registry changes.
- **Concurrent creates:** when two calls create the same id at the same time, one call wins. The other call gets `Err(TenantExists)`.
- **Cloning a tenant**: set `copy_of`. Each adapter copies the database in its own way. Refer to [Databases](#databases).

  ```rust
  let mut new = NewTenant::new(TenantId::new("acme-staging")?, "Acme (staging)");
  new.copy_of = Some(acme.clone());
  provision::create(new).await?;
  ```
- **Domains**: `tenant.add_domain(&domain)` (the first one becomes primary; `Err(DomainTaken)` if another tenant or `TENANCY_CENTRAL_DOMAINS` has it), `tenant.remove_domain(&domain)` (takes effect immediately; the resolver cache is cleared). A tenant can remove only its own domains.
- **Delete**: `provision::delete(tenant)` drops the database, the domains, and the registry row. A `failed` tenant has no database of its own, so for a failed tenant `delete` removes only the registry row.

Tenant ids are slugs: `[a-z0-9][a-z0-9_-]`, at most 63 characters. `TenantId` and `Domain` are validated newtypes, and they're the only way a name reaches SQL.

---

## Commands

| Command | Does |
|---|---|
| `tenants:list` | id, status, name and domains of every tenant |
| `tenants:create <id> <name> [--domain …]` | provision a tenant (the first domain is primary) |
| `tenants:migrate [--tenant …] [--concurrency N]` | run tenant migrations |
| `tenants:run [--tenant …] <command> [args…]` | run a command once for each ready tenant |
| `tenants:isolate [--tenant …]` | give existing tenants their own database user |

Your own commands that act on tenants take a `--tenant` argument and run their work with `tenancy::console::run_for`:

```rust
#[command("contracts:remind")]
pub async fn remind(#[arg(long)] tenant: String, console: &mut Console) -> laravel::Result<()> {
    let sent = tenancy::console::run_for(&tenant, reminders::send_due()).await??;
    console.success(format!("{sent} reminder(s) sent"));
    Ok(())
}
```

`tenants:run contracts:remind` runs that command once for each ready tenant, in the same process, and adds `--tenant <id>`. A failing tenant doesn't stop the others. To run it on a schedule, use `each_tenant` in your schedule:

```rust
#[schedule::tasks]
fn schedule(schedule: &mut Schedule) {
    tenancy::console::each_tenant(schedule, "contracts:remind").daily_at("08:00");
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
- it creates a new central database, and migrates it, one time for each test process;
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

To measure the coverage, install [`cargo-llvm-cov`](https://github.com/taiki-e/cargo-llvm-cov). Then run the tests on each database and merge the results:

```bash
scripts/coverage.sh --summary-only                     # SQLite, PostgreSQL, and MySQL
TENANCY_TEST_DRIVERS=sqlite scripts/coverage.sh --html # one database, as an HTML report
```

CI (`.github/workflows/rust.yml`) does these jobs:

- It runs the tests on SQLite, PostgreSQL 17, MySQL 8.4, and MariaDB 11.
- It runs the tests with coverage on SQLite, PostgreSQL (with a database and with a schema for each tenant), and MySQL. It fails below 100 % line coverage.
- It runs `cargo fmt`, clippy, and a build for each database feature.

The tests create `tenancy_test_central` and one database for each test tenant. They drop the tenant databases at the end. If a test panics, it can leave `tenancy_test_*` databases. Drop them manually.

---

## Development

The crate uses these tools. CI runs all of them, and `scripts/check.sh` runs them on your computer:

| Tool | Does | Config |
|---|---|---|
| `rustfmt` | Formats the Rust code | `rustfmt.toml` |
| `clippy` | Lints the code: `pedantic`, plus some restriction lints. Warnings fail CI. | `[lints]` in `Cargo.toml`, `clippy.toml` |
| `rustc` lints | Requires docs on public items. Forbids `unsafe`. | `[lints]` in `Cargo.toml` |
| `rustdoc` | Builds the API docs. Broken links fail CI. | none |
| `taplo` | Formats the TOML files | `.taplo.toml` |
| `typos` | Finds spelling errors in code and docs | `_typos.toml` |
| `cargo-machete` | Finds unused dependencies | `[package.metadata.cargo-machete]` in `Cargo.toml` |
| `cargo-deny` | Finds dependencies with known vulnerabilities, yanked versions, or licenses that are not permitted | `deny.toml` |
| `cargo-llvm-cov` | Measures test coverage on each database | `scripts/coverage.sh` |

`rust-toolchain.toml` pins the Rust version for development and CI. `rust-version` in `Cargo.toml` gives the minimum version for users, and CI builds with that version too. `clippy.toml` also forbids `tokio::spawn` in this crate. Refer to [Background tasks](#background-tasks).

To set up your computer:

1. Install Rust with [rustup](https://rustup.rs). rustup reads `rust-toolchain.toml` and installs the correct version.
2. Install the other tools:

   ```bash
   cargo install --locked cargo-deny cargo-machete cargo-llvm-cov taplo-cli typos-cli
   ```

3. Run the checks:

   ```bash
   scripts/check.sh        # formats, lints, docs, spelling, and dependencies
   cargo test              # the tests on SQLite
   scripts/coverage.sh     # the tests on each database, with coverage
   ```

To fix the format, run `cargo fmt` and `taplo fmt`.

---

## Rules of thumb

1. **Tenant code never names a database.** It uses models or `db::default_connection()`. Only central code names `"central"`.
2. **Never fall back.** If you catch `NoTenant`, return an error or a 404. Don't retry against central.
3. **Jobs:** a `tenant: TenantId` field plus `jobs::scoped`, always.
4. **Spawning:** `tenancy::spawn` or `laravel::task::spawn`, never `tokio::spawn`.
5. **Cache:** `tenancy::cache` in tenant code. Plain `laravel::cache` is shared by all tenants.
6. **URLs in jobs and mail:** `tenancy::url`.
7. **Look up central data by connection name**, not by leaving the tenant. Use `central(…)` only for code that must see "no tenant".
8. **Run `tenants:migrate` on every deploy.**
9. **Files:** `tenancy::storage::disk()`, never a disk path that you build yourself.
10. **Central URLs for a tenant** (webhooks, OAuth): a tenant token, never a tenant id in the URL.

---

## API reference

| Item | Notes |
|---|---|
| `run(&Tenant, F) -> Result<F::Output>` | `Err(UnknownTenant/NotReady)` before `F` runs |
| `central(F) -> F::Output` | nested no-tenant scope |
| `current() -> Result<Arc<TenantContext>>` / `try_current()` | `.tenant()`, `.id()`, `.connection()`, `.domain()` |
| `spawn(F) -> JoinHandle` | keeps the tenant, its request domain, and the app context |
| `NO_TENANT` | the default connection name |
| `Tenant` | `find`, `find_or_fail`, `all`, `domains`, `primary_domain`, `add_domain`, `remove_domain`, `database_name`, `revoke_tokens`; fields `id`, `name`, `data` (JSON), `status` |
| `TenantStatus` | `Pending`, `Ready`, `Failed` |
| `TenantId`, `Domain` | validated newtypes (`TenantId::new`, `Domain::parse`) |
| `middleware::{require_tenant, optional_tenant, central_only}` | route middleware |
| `middleware::signed_tenant(purpose)` | runs a route as the tenant of the `{tenant_token}` parameter |
| `middleware::identify_by_path`, `middleware::PATH_ROUTES` | global middleware for tenant paths, and the prefix of the tenant routes |
| `middleware::run_as(tenant, request, next)` | runs a request as a tenant that your own middleware identified |
| `middleware::{SESSION_KEY, CENTRAL_SESSION}` | the session key that binds a session to its owner, and the central owner |
| `jobs::scoped(TenantId)` | job middleware |
| `cache::{get, put, has, forget, key}` | tenant-prefixed cache |
| `url::{to, route, signed_route, temporary_signed_route}` | URLs on the tenant's domain |
| `tokens::{issue, redeem, redeem_here}` | tenant tokens; `TokenBuilder::{payload, expires_in, once, to_token}` |
| `storage::{disk, disk_of}` | tenant files; `TenantDisk::{put, get, exists, size, delete, copy, move_to, all_files, delete_all, path, root}` |
| `console::{run_for, each_tenant}` | tenant commands and schedules |
| `pools::open()` | the number of open tenant pools |
| `migrate::{migrate, migrate_many, for_each_tenant}` | migrations and fan-out |
| `provision::{create, delete, NewTenant}` | lifecycle |
| `database::{exists, create, create_from, drop, disconnect, isolate, connection_name, connection_config}` | low-level DB management |
| `database::Adapter` | `Postgres`, `PostgresSchemas`, `MySql`, `Sqlite`; `Adapter::current()`, `Adapter::for_config(config)`, `Adapter::for_url(url)` |
| `registry::central()` | the central connection (`AnyConnection`) |
| `Error` | `NoTenant`, `InvalidTenantId`, `InvalidDomain`, `UnknownTenant`, `NotReady`, `DomainTaken`, `TenantExists`, `DatabaseTaken`, `InvalidToken`, `InvalidPath`, `Misconfigured`, `Database`, `Io`, `Laravel` |

---

## Tested to break

A tenancy bug does not crash. It shows the data of one customer to a different customer, and nobody sees an error. Code review alone cannot find all of these bugs. Thus each guarantee of this crate has a test that tries to break it.

### The method

1. Write down a guarantee. For example: "A request for tenant A never reads the database of tenant B."
2. Write a test that attacks the guarantee. The test does what a bug, an attacker, or bad luck can do.
3. Run the test on SQLite, PostgreSQL, and MySQL. PostgreSQL runs twice: with a database for each tenant, and with a schema for each tenant.
4. If the test finds a leak, fix the crate. Keep the test, so that the leak cannot come back.

These rules apply to each test:

- The tests use real databases, not mocks. 184 tests run on each database: 27 unit tests and 157 integration tests. CI also runs them on MariaDB.
- Each line of the crate runs in a minimum of one test. CI fails below 100 % line coverage.
- Coverage alone is not the goal. Each test asserts the result: which tenant, which database, and which rows. A line that runs without an assertion is not verified.
- Each test asserts the safe result, not only "no error". A refused request must also leave no rows, no domains, and no databases behind.

### The request lifecycle

The HTTP tests (`tests/identification.rs`) send requests through the full middleware stack:

| Attack | Result that the tests assert |
|---|---|
| The tenant host in other spellings: uppercase, trailing dot, `:80`, `:443` | The same tenant |
| Hosts that resemble a tenant host: `xacme.test`, `www.acme.test`, `acme.test.evil.test`, `acme.test:8080`, `acme_x.test` instead of `acme-x.test` | No tenant |
| Hosts that are not correct: `user@acme.test`, two hosts in one header, an IPv6 address, port 99999 | A 4xx response |
| Domains with a port, and IPv4 addresses with and without a port | Exact match only |
| `X-Forwarded-Host`, `Forwarded`, `X-Original-Host`, or `X-Host` with the host of tenant B | Ignored |
| The session of tenant A on the host of tenant B, or on a central host | A fresh, empty session. Nothing of tenant A carries over. |
| A tenant that is still provisioning, or that failed | 503 |
| A tampered registry row with an unsafe database name | 500, before a connection opens |
| A domain that moves to a different tenant, with a 60-second resolver cache | The next request goes to the new tenant |
| A tenant that is deleted behind the resolver cache | The next request gets 404 |
| A handler that panics | The next request has no tenant |
| 60 concurrent requests for 4 tenants on one thread, and 80 on 8 threads | Each response comes from its own tenant |
| A central request after a tenant request | No tenant in the scope or in the log context |
| A handler that empties the session (`flush`, `invalidate`), or a session with a tampered binding | The session stays bound to its tenant. A tampered binding gets a fresh session. |
| A domain that moves to a different tenant while concurrent lookups run | The resolver never caches the old answer |
| A 403, 404, or 503 response | It does not contain the id or database name of a different tenant |

### Multi-threading and async

The scope tests (`tests/scoping.rs` and `tests/threads.rs`) attack the task-local scope:

| Attack | Result that the tests assert |
|---|---|
| Two tenants on one task with `join!`, which switches between them at each `.await` | The scopes never cross |
| 64 tasks for 4 tenants on 8 worker threads. The test asserts that tasks resume on a different thread. | Each task keeps its tenant on each thread |
| A scope that a timeout or `select!` cancels | Nothing stays behind |
| A panic in a scope, also in a nested scope | The outer scope comes back |
| `run` in `run`, and `central` in `run` | Each scope ends with its future, and the outer scope comes back |
| An `async fn` future that a scope for tenant A creates but does not poll | Outside a scope, it fails. In the scope of tenant B, it reads tenant B. |
| A query or cursor that the query builder creates in the scope of tenant A | It reads tenant A, also when it is polled in a different scope. It never mixes two databases. |
| `laravel::task::spawn` and `spawn_blocking` | They keep the tenant |
| `tokio::spawn` | No tenant |
| A spawned task that runs after its scope ends | It keeps its own tenant |
| A task that holds a connection when its tenant is deleted | No tenant |
| A transaction of tenant A that calls `run` for tenant B, then rolls back | The write of tenant B stays. It is not part of the transaction of tenant A. |
| `central` in an open transaction | The transaction continues after `central` |
| `for_each_tenant`, called from the scope of tenant B | The work for each tenant runs fully in the scope of that tenant |
| 40 concurrent transactions with `TENANCY_POOL_SIZE=1` | No deadlock, and no crossed tenants |

### Provisioning and the registry

The provisioning tests (`tests/provisioning.rs`, `tests/operations.rs`, and `tests/configuration.rs`) attack the life cycle of tenants:

| Attack | Result that the tests assert |
|---|---|
| The ids `a-b` and `a_b`, which map to one database name | `Err(DatabaseTaken)` for the second id |
| The id `central`, which maps to the name of the central database | Refused. The central database stays, also after `delete`. |
| 5 concurrent creates of one id | 1 tenant, 4 `Err(TenantExists)` |
| 6 tenants that claim one domain at the same time | 1 owner |
| A domain that is taken, during `create` | Full rollback: no domains, no database, status `failed` |
| A migration that fails | The new database is dropped. A retry works. |
| A copy of a tenant that has no database | Refused, with no empty tenant |
| A registry write that the database rejects | The error comes back, and nothing stays behind |
| `delete` while a transaction of the tenant is open | The sessions end, and the database is dropped |
| A tenant that is deleted, then created again | An empty database. The old `Tenant` value reaches no database. |
| Cache keys such as `-b:token` from tenant `a`, against tenant `a-b` | No access |
| Concurrent retries of a failed tenant | 1 retry wins. The others cannot roll back its database. |
| `delete` with an old `Tenant` value | The registry decides. A database that a different tenant owns stays. |
| A tenant that is listed two times in `tenants:migrate` | 1 migration run |
| Unicode names and 512 KB of JSON data | Stored and read back exactly |
| Each setting that lets a query follow the tenant scope | The application does not boot |

### Credentials, files, pools, and tokens

The tests in `tests/isolation.rs`, `tests/storage.rs`, `tests/pools.rs`, and `tests/tokens.rs` attack the parts that keep tenants apart below the scope:

| Attack | Result that the tests assert |
|---|---|
| The credentials of tenant A on the database of tenant B, or on the central database | No access |
| A tenant connection that a proxy routes to a different database | The connection fails before a query runs |
| A tenant query for a central table, with the tenant schemas in the central database | Fails: `public` is not on the search path |
| The user of tenant A, with a schema for each tenant: `public.tenants`, or the schema of tenant B | No access |
| `drop` of a tenant schema while a pool in another process is open | The sessions of the schema end, and the schema is dropped |
| A copy of a schema with views or types | Refused. No schema is left, and the tenant is `failed`. |
| A copy of a schema with serial, identity, and generated columns, foreign keys, and named indexes | The same names and rows. Each sequence continues where the source's was, and the source's sequences do not move. |
| A prefix that makes a reserved schema name, such as `pg_` | Refused before the registry is written |
| Paths such as `../b/secret.txt`, `/etc/passwd`, `a\..\b`, or a NUL byte | `InvalidPath` for each read, write, copy, and delete |
| A tenant id that starts with another tenant's id (`a` and `a-b`) | Each sees only its own files |
| Many tenants over `TENANCY_MAX_POOLS`, with transactions and spawned tasks still running | No pool in use closes. The limit waits. No tenants cross. |
| A signed URL on the host of a different tenant, with a changed parameter, or after it expired | 403 |
| A webhook token for a different purpose, tampered, revoked, or of a deleted tenant | 404, with no tenant named |
| A login handoff on the host of a different tenant, a second time, by 10 requests at the same time, or after it expired | Refused. Exactly one of the 10 requests wins. A wrong host does not use the token up. |

---

## Limitations

This is a prototype. These parts are not done yet:

1. A test kit, and cleanup for test tenants when a test panics.
2. Adopting a database that exists, for example a database from before the migration to this crate. Provisioning refuses this on purpose at this time. It needs an explicit API.
3. **Old `Tenant` values in `run`.** `run` trusts the `Tenant` value that you give it. If you delete a tenant and create a new tenant with the same id, an old value of the first tenant reaches the database of the new one. Load tenants again with `Tenant::find` after a delete. `provision::delete` and tenant tokens already check the registry.
4. Tenant storage for S3 is tested with the local disk only. The same code runs on every disk, because the tenant directory is a path prefix.

Framework gaps it works around:

- **`Migrator`, `sign_path`, and `Invoke`**: Laravel Rust doesn't export them, so the crate pins the internal crates `laravel-rust-database`, `laravel-rust-http`, and `laravel-rust-console` to `=0.2.0`. Upgrading Laravel Rust means bumping these pins too.
- **Jobs**: there's no global job middleware hook, so every tenant job must add `jobs::scoped` itself.
- **URLs**: there's no scoped URL origin, which is why `tenancy::url` exists alongside `laravel::url`.

Not planned: a shared table with a tenant column; resource syncing. For identification by other request data, such as a header, use [`run_as`](#in-your-own-way).

---

## Why one database per tenant

This crate supports one model of multi-tenancy: separate tables for each tenant, in a database of its own, or on PostgreSQL in a schema of its own. It does not offer a shared table with a tenant column. There are four reasons.

**The projects that use it.** The projects that this crate is for use one database for each tenant. The crate solves the problems of these projects first.

**It is the best fit for B2B software.** When each customer is a company, a separate database makes many daily tasks simple:

- **Data imports.** You import the data of a new customer into one empty database. No other customer is in the same tables.
- **Compliance.** Many enterprise customers ask for hard isolation of their data. A separate database gives that isolation, and you still run only one application.
- **Fixes by hand.** When the data of one customer is incorrect, you connect to the database of that customer and fix it. A query with an incorrect `WHERE` cannot change the data of a different customer.
- **Exports and backups.** A customer can get a full copy of its own data. You can back up, restore, or delete the data of one customer without changes to the other customers.

**One thing, done well.** Other libraries offer many models of tenancy: a database for each tenant, a schema for each tenant, one shared database with a tenant column, and combinations of these. This crate does only the model where each tenant has its own tables. Thus it can solve the difficult parts of this model fully: provisioning, migrations for many databases, copies, connections, and jobs.

A schema for each tenant is the same model in one PostgreSQL database. It uses the same scope, pools, migrations, and checks. Only the adapter is different: it creates a schema instead of a database, and each connection selects the schema. Most of the reasons above stay true, with a schema instead of a database. The isolation needs a database user for each tenant to be as strong. Refer to [A schema for each tenant](#a-schema-for-each-tenant-postgresql).

**Less code, more safety.** Each additional model adds code paths. Each code path is a new place where data can leak. With one model, the crate stays small. This makes it possible to test every line and to attack every guarantee. Refer to [Tested to break](#tested-to-break). Other models of tenancy are a better fit for other libraries.

---

## Inspiration

This crate is inspired by [stancl/tenancy](https://tenancyforlaravel.com) for Laravel PHP. I used stancl/tenancy for years, and I like its approach: tenants in a central registry, identification by domain, tenant-aware jobs, and commands that migrate all tenants. This crate takes these ideas to Laravel Rust.

The primary difference comes from the language. Laravel PHP libraries such as stancl/tenancy start a tenant by changing global state, and they change it back at the end. Rust has async tasks, and many requests share one thread. Thus this crate uses a scope for each tenant instead of global state. Refer to [How it works](#how-it-works).

## Disclaimer

laravel-tenants is an independent project. It is not an official Laravel product. It is not affiliated with or endorsed by Laravel or the Laravel team. "Laravel" is a trademark of Laravel Holdings Inc.
