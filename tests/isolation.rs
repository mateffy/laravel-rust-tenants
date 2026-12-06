//! A database user for each tenant. Each test tries to use one tenant's credentials on a
//! database that isn't its own, or to leave a user behind.

mod common;

use std::time::Duration;

use common::{TestDriver, bare_tenant, cleanup, driver, insert_note, notes, setup_central, unique_id};
use laravel::config::database::{ConnectionConfig, Source};
use laravel::db::{self, Driver};
use laravel::testing::prelude::*;
use tenancy::provision::{self, NewTenant};
use tenancy::{Tenant, TenantStatus, run};

/// Provisioning gives each tenant its own database user.
fn create() -> Application {
    common::configure().with_env("TENANCY_DATABASE_USERS", "true").create()
}

fn create_with_broken_migrations() -> Application {
    common::configure_with_migrations(common::broken_migrations())
        .with_env("TENANCY_DATABASE_USERS", "true")
        .create()
}

fn servers_only() -> bool {
    driver() != TestDriver::Sqlite
}

/// The user that the default connection logs in as, without the MySQL host part.
async fn current_user() -> String {
    let connection = db::default_connection().unwrap();
    let user: Option<String> = match connection.driver() {
        Driver::Postgres => connection.query("SELECT current_user::text").scalar().await.unwrap(),
        _ => connection.query("SELECT CURRENT_USER()").scalar().await.unwrap(),
    };
    user.unwrap().split('@').next().unwrap().to_owned()
}

fn url(tenant: &Tenant) -> String {
    match tenancy::database::connection_config(tenant).unwrap().source {
        Source::Url(url) => url,
        _ => unreachable!("tenant connections are URLs"),
    }
}

/// Whether a connection with `url` can read `table`, which may name its schema. Each call gets
/// its own pool.
async fn can_read(url: &str, table: &str) -> bool {
    let name = format!("probe:{}", unique_id("probe"));
    let mut connection = ConnectionConfig::new(url);
    connection.acquire_timeout = Duration::from_secs(2).into();
    connection.max_connections = 1;
    db::manager().add_connection(name.clone(), connection);
    let read = db::connection(&name)
        .unwrap()
        .query(db::sqlx::AssertSqlSafe(format!("SELECT COUNT(*) FROM {table}")))
        .select()
        .await
        .is_ok();
    db::manager().remove_connection(&name);
    read
}

/// Whether `tenant`'s credentials can read `table` in the database `target`, or, with a schema
/// for each tenant, in the schema `target`.
async fn can_reach(tenant: &Tenant, target: &str, table: &str) -> bool {
    let url = url(tenant);
    if driver() == TestDriver::PostgresSchemas {
        can_read(&url, &format!("\"{target}\".{table}")).await
    } else {
        can_read(&url.replace(&tenant.database_name(), target), table).await
    }
}

/// Where the central tables are: their database, or the `public` schema of the shared database.
fn central() -> &'static str {
    if driver() == TestDriver::PostgresSchemas {
        "public"
    } else {
        common::CENTRAL_DATABASE
    }
}

async fn user_exists(user: &str) -> bool {
    let maintenance = db::connection("maintenance").unwrap();
    let found: Option<i64> = match driver() {
        TestDriver::Postgres | TestDriver::PostgresSchemas => {
            db::query!(maintenance, "SELECT 1::bigint FROM pg_roles WHERE rolname = {user}")
                .scalar()
                .await
                .unwrap()
        }
        _ => db::query!(maintenance, "SELECT 1 FROM mysql.user WHERE user = {user}")
            .scalar()
            .await
            .unwrap(),
    };
    found.is_some()
}

#[laravel::test(app = create)]
async fn each_tenant_reaches_only_its_own_database(_app: Application) {
    if !servers_only() {
        return;
    }
    setup_central().await;
    let (a, b) = (bare_tenant("a").await, bare_tenant("b").await);
    let (user_a, user_b) = (
        run(&a, current_user()).await.unwrap(),
        run(&b, current_user()).await.unwrap(),
    );
    assert!(user_a.starts_with("tenancy_"), "{user_a}");
    assert_ne!(user_a, user_b);
    run(&a, insert_note("a's data")).await.unwrap().unwrap();

    // a's credentials, pointed at b's database and at the central database.
    let a_url = url(&a);
    assert!(can_read(&a_url, "notes").await, "the probe itself works");
    assert!(
        can_reach(&a, &a.database_name(), "notes").await,
        "the probe itself works"
    );
    assert!(!can_reach(&a, &b.database_name(), "notes").await);
    assert!(!can_reach(&a, central(), "tenants").await);

    // The registry keeps the password encrypted.
    let password = a_url
        .split_once("://")
        .unwrap()
        .1
        .split_once('@')
        .unwrap()
        .0
        .split_once(':')
        .unwrap()
        .1
        .to_owned();
    let stored: Option<String> = db::table("tenants")
        .connection("central")
        .filter(db::col("id").eq(a.id.as_str()))
        .value("database_password")
        .await
        .unwrap();
    assert!(!stored.unwrap().contains(&password));

    cleanup([a, b]).await;
}

#[laravel::test(app = create)]
async fn deleting_a_tenant_drops_its_user(_app: Application) {
    if !servers_only() {
        return;
    }
    setup_central().await;
    let acme = bare_tenant("acme").await;
    let user = run(&acme, current_user()).await.unwrap();
    assert!(user_exists(&user).await);

    provision::delete(acme).await.unwrap();

    assert!(!user_exists(&user).await);
}

#[laravel::test(app = create_with_broken_migrations)]
async fn a_failed_provisioning_drops_its_user_and_a_retry_gets_a_new_one(_app: Application) {
    if !servers_only() {
        return;
    }
    setup_central().await;
    let id = unique_id("broken");

    assert!(provision::create(NewTenant::new(id.clone(), "broken")).await.is_err());
    let failed = Tenant::find_or_fail(&id).await.unwrap();
    assert_eq!(failed.status, TenantStatus::Failed);
    assert!(!tenancy::database::exists(&failed).await.unwrap());
    let users: Option<String> = db::table("tenants")
        .connection("central")
        .filter(db::col("id").eq(id.as_str()))
        .value("database_user")
        .await
        .unwrap();
    assert!(!user_exists(&users.unwrap()).await, "the rollback drops the user");

    provision::delete(failed).await.unwrap();
}

#[laravel::test(app = create)]
async fn a_copy_gets_its_own_user_that_owns_everything(_app: Application) {
    if !servers_only() {
        return;
    }
    setup_central().await;
    let source = bare_tenant("source").await;
    run(&source, insert_note("copied")).await.unwrap().unwrap();

    let mut new = NewTenant::new(unique_id("copy"), "copy");
    new.copy_of = Some(source.clone());
    let copy = provision::create(new).await.unwrap();

    let (source_user, copy_user) = (
        run(&source, current_user()).await.unwrap(),
        run(&copy, current_user()).await.unwrap(),
    );
    assert_ne!(source_user, copy_user);
    assert_eq!(run(&copy, notes()).await.unwrap().unwrap(), vec!["copied".to_owned()]);
    // Only an owner can change a table, as a later migration does.
    run(&copy, async {
        db::default_connection()?
            .query("ALTER TABLE notes ADD COLUMN extra INT")
            .statement()
            .await?;
        insert_note("written by the copy's user").await
    })
    .await
    .unwrap()
    .unwrap();
    assert!(!can_reach(&source, &copy.database_name(), "notes").await);

    cleanup([source, copy]).await;
}

#[laravel::test(app = common::create)]
async fn an_existing_tenant_moves_to_its_own_user_with_its_data(app: Application) {
    setup_central().await;
    let acme = bare_tenant("acme").await;
    run(&acme, insert_note("before")).await.unwrap().unwrap();

    if !servers_only() {
        let mut same = acme.clone();
        tenancy::database::isolate(&mut same).await.unwrap();
        assert_eq!(same, acme, "SQLite has no users, so nothing changes");
        app.command("tenants:isolate")
            .await
            .assert_successful()
            .assert_output_contains("SQLite has no database users");
        cleanup([acme]).await;
        return;
    }
    let server_user = run(&acme, current_user()).await.unwrap();

    app.command(format!("tenants:isolate --tenant {}", acme.id).as_str())
        .await
        .assert_successful()
        .assert_output_contains(&format!("{}: now uses its own user", acme.id));
    let acme = Tenant::find_or_fail(&acme.id).await.unwrap();
    let user = run(&acme, current_user()).await.unwrap();
    assert_ne!(user, server_user);
    run(&acme, async {
        db::default_connection()?
            .query("ALTER TABLE notes ADD COLUMN extra INT")
            .statement()
            .await?;
        insert_note("after").await
    })
    .await
    .unwrap()
    .unwrap();
    assert_eq!(
        run(&acme, notes()).await.unwrap().unwrap(),
        vec!["before".to_owned(), "after".to_owned()]
    );

    app.command(format!("tenants:isolate --tenant {}", acme.id).as_str())
        .await
        .assert_successful()
        .assert_output_contains("already has its own user");

    let id = unique_id("pending");
    common::insert_tenant_row(id.as_str(), "pending", &format!("tenancy_test_{id}")).await;
    app.command(format!("tenants:isolate --tenant {id}").as_str())
        .await
        .assert_successful()
        .assert_output_contains("not ready, skipped");
    common::delete_tenant_row(id.as_str()).await;

    cleanup([acme]).await;
}
