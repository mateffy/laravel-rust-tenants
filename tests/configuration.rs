//! The boot check. Each test breaks one setting that would let tenant data reach the wrong
//! database, and expects the application to refuse to boot.

mod common;

use laravel::config::cache::{Cache, StoreConfig};
use laravel::config::database::Database;
use laravel::config::queue::{ConnectionConfig as QueueConnection, DatabaseFailedJobs, FailedJobs, Queue};
use laravel::config::session::{Driver as SessionDriver, Session};
use laravel::config::workflow::{StoreConfig as WorkflowStore, Workflow};
use laravel::config::{Config, Env};
use laravel::foundation::ApplicationBuilder;

async fn boot(builder: ApplicationBuilder) -> Result<(), String> {
    builder.create().boot().await.map_err(|error| error.to_string())
}

async fn boot_error(configure: impl FnOnce(&mut Config, &Env) + 'static) -> String {
    boot(common::configure().with_config(configure))
        .await
        .expect_err("booting should fail")
}

#[laravel::test]
async fn a_correct_configuration_boots() {
    assert_eq!(boot(common::configure()).await, Ok(()));
}

#[laravel::test]
async fn a_registered_default_connection_stops_the_app_from_booting() {
    let error = boot_error(|config, _| config.section_mut::<Database>().default = "central".to_owned()).await;

    assert!(error.contains("tenancy is misconfigured:\n- "), "{error}");
    assert!(
        error.contains("the default database connection is `central`"),
        "{error}"
    );
    assert!(error.contains("tenancy::NO_TENANT"), "{error}");
}

#[laravel::test]
async fn an_unknown_database_server_stops_the_app_from_booting() {
    for server in ["redis://localhost", "localhost:5432", ""] {
        let error = boot(common::configure().with_env("TENANCY_DATABASE_SERVER", server))
            .await
            .expect_err(server);
        assert!(
            error.contains("must start with postgres://, mysql://, mariadb://, or sqlite://"),
            "{error}"
        );
    }
}

#[laravel::test]
async fn a_schema_for_each_tenant_needs_a_postgres_database_to_hold_the_schemas() {
    for (server, schemas, expected) in [
        (
            "postgres://u@db:5432",
            "true",
            "must name the database that holds the tenant schemas",
        ),
        (
            "postgres://u@db:5432/?sslmode=require",
            "true",
            "must name the database",
        ),
        (
            "mysql://root@db/app",
            "true",
            "requires a postgres:// `TENANCY_DATABASE_SERVER`",
        ),
        ("sqlite://storage/tenants", "true", "requires a postgres://"),
        (
            "postgres://u@db:5432/App",
            "true",
            "the database `App` in `TENANCY_DATABASE_SERVER` may only contain",
        ),
        (
            "postgres://u@db:5432/app?sslmode=require",
            "false",
            "names the database `app`. Remove it for a database for each tenant, or set `TENANCY_POSTGRES_SCHEMAS=true`",
        ),
    ] {
        let error = boot(
            common::configure()
                .with_env("TENANCY_DATABASE_SERVER", server)
                .with_env("TENANCY_POSTGRES_SCHEMAS", schemas),
        )
        .await
        .expect_err(server);
        assert!(error.contains(expected), "{server}: {error}");
    }
}

#[laravel::test]
async fn a_missing_central_connection_stops_the_app_from_booting() {
    let error = boot(common::configure().with_env("TENANCY_CENTRAL_CONNECTION", "registry"))
        .await
        .unwrap_err();

    assert!(
        error.contains("the central connection `registry` is not configured"),
        "{error}"
    );
}

#[laravel::test]
async fn a_database_session_store_must_name_its_connection() {
    let error = boot_error(|config, _| {
        let session = config.section_mut::<Session>();
        session.driver = SessionDriver::Database;
        session.connection = None;
    })
    .await;

    assert!(
        error.contains(
            "the database session store has no explicit database connection; it would follow the tenant scope"
        ),
        "{error}"
    );
}

#[laravel::test]
async fn other_session_drivers_need_no_connection() {
    let builder = common::configure().with_config(|config, _| {
        let session = config.section_mut::<Session>();
        session.driver = SessionDriver::File;
        session.connection = None;
    });

    assert_eq!(boot(builder).await, Ok(()));
}

#[laravel::test]
async fn database_cache_stores_must_name_their_connection_and_lock_connection() {
    let error = boot_error(|config, _| {
        for store in config.section_mut::<Cache>().stores.values_mut() {
            if let StoreConfig::Database(store) = store {
                store.connection = None;
            }
        }
    })
    .await;
    assert!(
        error.contains("the `database` cache store has no explicit database connection"),
        "{error}"
    );
    assert!(!error.contains("cache store's locks"), "{error}");

    let error = boot_error(|config, _| {
        for store in config.section_mut::<Cache>().stores.values_mut() {
            if let StoreConfig::Database(store) = store {
                store.lock_connection = None;
            }
        }
    })
    .await;
    assert!(
        error.contains("the `database` cache store's locks has no explicit database connection"),
        "{error}"
    );
}

#[laravel::test]
async fn database_queues_and_failed_jobs_must_name_their_connection() {
    let error = boot_error(|config, _| {
        let queue = config.section_mut::<Queue>();
        for connection in queue.connections.values_mut() {
            if let QueueConnection::Database(connection) = connection {
                connection.connection = None;
            }
        }
        queue.failed = FailedJobs::Database(DatabaseFailedJobs::new());
    })
    .await;

    assert!(
        error.contains("the `database` queue connection has no explicit database connection"),
        "{error}"
    );
    assert!(
        error.contains("the failed jobs table has no explicit database connection"),
        "{error}"
    );
}

#[laravel::test]
async fn database_workflow_stores_must_name_their_connection() {
    let error = boot_error(|config, _| {
        for store in config.section_mut::<Workflow>().stores.values_mut() {
            if let WorkflowStore::Database(store) = store {
                store.connection = None;
            }
        }
    })
    .await;

    assert!(
        error.contains("the `database` workflow store has no explicit database connection"),
        "{error}"
    );
}

#[laravel::test]
async fn every_problem_is_reported_at_once() {
    let error = boot(
        common::configure()
            .with_env("TENANCY_DATABASE_SERVER", "redis://localhost")
            .with_env("TENANCY_CENTRAL_CONNECTION", "registry")
            .with_config(|config, _| {
                config.section_mut::<Database>().default = "central".to_owned();
                config.section_mut::<Queue>().failed = FailedJobs::Database(DatabaseFailedJobs::new());
            }),
    )
    .await
    .unwrap_err();

    assert_eq!(error.matches("\n- ").count(), 4, "{error}");
}

#[laravel::test]
async fn failed_jobs_outside_the_database_need_no_connection() {
    let builder =
        common::configure().with_config(|config, _| config.section_mut::<Queue>().failed = FailedJobs::Discard);

    assert_eq!(boot(builder).await, Ok(()));
}

#[laravel::test]
async fn a_tenant_disk_that_is_not_configured_stops_the_app_from_booting() {
    let error = boot(common::configure().with_env("TENANCY_DISK", "nowhere"))
        .await
        .unwrap_err();

    assert!(
        error.contains("the tenant disk `nowhere` (TENANCY_DISK) is not configured"),
        "{error}"
    );
}

#[laravel::test]
async fn a_path_prefix_that_could_swallow_central_paths_stops_the_app_from_booting() {
    for prefix in [
        "@",
        "/",
        "/t",
        "/t-",
        "/workspaces/a",
        "/@?",
        "/@#",
        "/%40",
        "/ @",
        "/_tenancy/",
        "/\\",
    ] {
        let error = boot(common::configure().with_env("TENANCY_PATH_PREFIX", prefix))
            .await
            .expect_err(prefix);
        assert!(error.contains("TENANCY_PATH_PREFIX"), "{prefix}: {error}");
    }
    for prefix in ["", "/@", "/t/", "/~", "/workspaces/", "/w:"] {
        assert_eq!(
            boot(common::configure().with_env("TENANCY_PATH_PREFIX", prefix)).await,
            Ok(()),
            "{prefix}"
        );
    }
}
