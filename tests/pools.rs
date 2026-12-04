//! Pool limits. Each test tries to make a pool close while a scope still uses it, or to make
//! eviction mix up tenants. The pool count is global to the process, so these tests run one at a
//! time.

mod common;

use std::time::Duration;

use common::{bare_tenant, cleanup, insert_note, notes, setup_central};
use laravel::db;
use laravel::testing::prelude::*;
use tenancy::{Tenant, run, spawn};

static SERIAL: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());

/// At most two tenant pools stay open.
fn create() -> Application {
    common::configure().with_env("TENANCY_MAX_POOLS", "2").create()
}

fn is_open(tenant: &Tenant) -> bool {
    db::connection(&tenancy::database::connection_name(tenant)).is_ok()
}

async fn tenants(count: usize) -> Vec<Tenant> {
    let mut tenants = Vec::new();
    for _ in 0..count {
        let tenant = bare_tenant("pool").await;
        run(&tenant, insert_note(tenant.id.as_str())).await.unwrap().unwrap();
        tenants.push(tenant);
    }
    tenants
}

async fn assert_reads_its_own(tenant: &Tenant) {
    assert_eq!(
        run(tenant, notes()).await.unwrap().unwrap(),
        vec![tenant.id.to_string()]
    );
}

#[laravel::test(app = create)]
async fn unused_pools_above_the_limit_close_least_recently_used_first(_app: Application) {
    let _serial = SERIAL.lock().await;
    setup_central().await;
    let tenants = tenants(4).await;

    for tenant in &tenants {
        assert_reads_its_own(tenant).await;
        assert!(tenancy::pools::open() <= 2, "{} pools open", tenancy::pools::open());
    }
    assert!(
        !is_open(&tenants[0]) && !is_open(&tenants[1]),
        "the oldest pools closed"
    );
    assert!(is_open(&tenants[2]) && is_open(&tenants[3]));

    // A closed pool opens again on its next scope, on the same database.
    assert_reads_its_own(&tenants[0]).await;
    assert!(is_open(&tenants[0]));
    assert!(!is_open(&tenants[2]), "now the third tenant was least recently used");

    cleanup(tenants).await;
}

#[laravel::test(app = create)]
async fn a_pool_in_use_never_closes(_app: Application) {
    let _serial = SERIAL.lock().await;
    setup_central().await;
    let tenants = tenants(4).await;
    let (go, wait) = tokio::sync::oneshot::channel::<()>();

    let held = tenants[0].clone();
    let holder = spawn(async move {
        run(&held, async {
            let connection = db::default_connection()?;
            let mut tx = connection.begin().await?;
            tx.query("INSERT INTO notes (body) VALUES ('in a transaction')")
                .statement()
                .await?;
            wait.await.ok();
            // The pool must still be there after the other tenants churned through.
            let count = db::table("notes").count().await?;
            tx.commit().await?;
            Ok::<_, laravel::Error>(count)
        })
        .await
    });
    tokio::task::yield_now().await;

    for tenant in &tenants[1..] {
        assert_reads_its_own(tenant).await;
    }
    assert!(is_open(&tenants[0]), "the pool of a running scope stays open");

    go.send(()).unwrap();
    assert_eq!(holder.await.unwrap().unwrap().unwrap(), 1);
    assert_eq!(
        run(&tenants[0], notes()).await.unwrap().unwrap(),
        vec![tenants[0].id.to_string(), "in a transaction".to_owned()]
    );

    cleanup(tenants).await;
}

#[laravel::test(app = create)]
async fn when_every_pool_is_in_use_the_limit_waits_for_a_scope_to_end(_app: Application) {
    let _serial = SERIAL.lock().await;
    setup_central().await;
    let tenants = tenants(4).await;
    let (go, wait) = tokio::sync::watch::channel(false);

    let holders: Vec<_> = tenants[..3]
        .iter()
        .cloned()
        .map(|tenant| {
            let mut wait = wait.clone();
            spawn(async move {
                run(&tenant, async {
                    wait.wait_for(|go| *go).await.ok();
                    notes().await
                })
                .await
            })
        })
        .collect();
    tokio::time::sleep(Duration::from_millis(50)).await;
    assert_eq!(tenancy::pools::open(), 3, "three scopes run, so three pools stay open");

    go.send(true).unwrap();
    for (holder, tenant) in futures::future::join_all(holders).await.into_iter().zip(&tenants) {
        assert_eq!(holder.unwrap().unwrap().unwrap(), vec![tenant.id.to_string()]);
    }
    assert_reads_its_own(&tenants[3]).await;
    assert!(tenancy::pools::open() <= 2, "{} pools open", tenancy::pools::open());

    cleanup(tenants).await;
}

#[laravel::test(app = create)]
#[expect(clippy::async_yields_async, reason = "the scope returns the task handle on purpose")]
async fn a_spawned_task_keeps_its_pool_open_after_the_scope_ends(_app: Application) {
    let _serial = SERIAL.lock().await;
    setup_central().await;
    let tenants = tenants(4).await;
    let (go, wait) = tokio::sync::oneshot::channel::<()>();

    let task = run(&tenants[0], async {
        spawn(async move {
            wait.await.ok();
            notes().await
        })
    })
    .await
    .unwrap();

    for tenant in &tenants[1..] {
        assert_reads_its_own(tenant).await;
    }
    go.send(()).unwrap();
    assert_eq!(task.await.unwrap().unwrap(), vec![tenants[0].id.to_string()]);

    cleanup(tenants).await;
}

#[laravel::test(app = create)]
async fn heavy_churn_over_the_limit_never_crosses_tenants(_app: Application) {
    let _serial = SERIAL.lock().await;
    setup_central().await;
    let tenants = tenants(6).await;

    let checks = (0..60).map(|i| {
        let tenant = tenants[(i * 7) % tenants.len()].clone();
        async move {
            run(&tenant, async {
                tokio::task::yield_now().await;
                let notes = notes().await?;
                Ok::<_, laravel::Error>(notes == vec![tenant.id.to_string()])
            })
            .await
        }
    });
    for result in futures::future::join_all(checks).await {
        assert!(result.unwrap().unwrap());
    }
    assert!(tenancy::pools::open() <= 2, "{} pools open", tenancy::pools::open());

    // Migrations hold their pool too.
    let ids: Vec<_> = tenants.iter().map(|tenant| tenant.id.clone()).collect();
    for (id, result) in tenancy::migrate::migrate_many(&ids, 4).await.unwrap() {
        assert_eq!(result.unwrap(), 0, "{id}");
    }

    cleanup(tenants).await;
}

#[laravel::test(app = create)]
async fn tenant_pools_close_idle_connections(_app: Application) {
    let _serial = SERIAL.lock().await;
    setup_central().await;
    let acme = bare_tenant("idle").await;

    let config = tenancy::database::connection_config(&acme).unwrap();
    assert_eq!(
        config.idle_timeout.map(|timeout| *timeout),
        Some(Duration::from_secs(300))
    );
    assert_eq!(config.max_connections, 5);

    cleanup([acme]).await;
}
