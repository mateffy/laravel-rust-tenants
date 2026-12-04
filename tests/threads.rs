//! The same guarantees on a multi-threaded runtime, where a task can resume on another worker
//! thread after every `.await`. `#[laravel::test]` uses one thread, so these tests build their
//! own runtime.

mod common;

use std::collections::HashSet;
use std::sync::{Arc, Mutex};
use std::thread::ThreadId;
use std::time::Duration;

use common::{bare_tenant, cleanup, current_database, insert_note, notes, setup_central};
use laravel::testing::prelude::*;
use tenancy::{Tenant, run, spawn, try_current};

fn multi_threaded(test: impl AsyncFnOnce()) {
    tokio::runtime::Builder::new_multi_thread()
        .worker_threads(8)
        .enable_all()
        .build()
        .unwrap()
        .block_on(common::create().scope(test));
}

async fn whoami() -> Option<(String, String)> {
    let context = try_current()?;
    Some((context.id().to_string(), current_database().await.unwrap()))
}

#[expect(
    clippy::unnecessary_wraps,
    reason = "compared with `whoami`, which returns an `Option`"
)]
fn me(tenant: &Tenant) -> Option<(String, String)> {
    Some((tenant.id.to_string(), tenant.database_name()))
}

#[test]
fn scopes_hold_while_tasks_move_between_threads() {
    multi_threaded(async || {
        setup_central().await;
        let tenants = futures::future::join_all((0..4).map(|_| bare_tenant("threads"))).await;
        let threads: Arc<Mutex<HashSet<ThreadId>>> = Arc::default();
        let moves = Arc::new(Mutex::new(0usize));

        let tasks = (0..64).map(|i| {
            let tenant = tenants[i % tenants.len()].clone();
            let (threads, moves) = (Arc::clone(&threads), Arc::clone(&moves));
            spawn(async move {
                run(&tenant, async {
                    for step in 0..5 {
                        let before = std::thread::current().id();
                        threads.lock().unwrap().insert(before);
                        tokio::time::sleep(Duration::from_micros(((i * 31 + step * 17) % 500) as u64)).await;
                        if std::thread::current().id() != before {
                            *moves.lock().unwrap() += 1;
                        }
                        assert_eq!(whoami().await, me(&tenant), "task {i}, step {step}");
                        insert_note(tenant.id.as_str()).await.unwrap();
                    }
                })
                .await
            })
        });
        for result in futures::future::join_all(tasks).await {
            result.unwrap().unwrap();
        }

        assert!(
            threads.lock().unwrap().len() > 1,
            "the tasks ran on more than one thread"
        );
        assert!(*moves.lock().unwrap() > 0, "some tasks resumed on another thread");
        for tenant in &tenants {
            let notes = run(tenant, notes()).await.unwrap().unwrap();
            assert_eq!(notes.len(), 80);
            assert!(notes.iter().all(|note| note == tenant.id.as_str()));
        }
        cleanup(tenants).await;
    });
}

#[test]
fn framework_spawns_follow_the_tenant_on_other_threads() {
    multi_threaded(async || {
        setup_central().await;
        let (a, b) = (bare_tenant("fw-a").await, bare_tenant("fw-b").await);

        let tasks = (0..40).map(|i| {
            let tenant = if i % 2 == 0 { a.clone() } else { b.clone() };
            async move {
                run(&tenant, async {
                    let spawned = laravel::task::spawn(whoami()).await.unwrap();
                    let blocking = laravel::task::spawn_blocking(|| try_current().map(|c| c.id().to_string()));
                    // Spawned inside `central`. (`central(laravel::task::spawn(..))` would spawn
                    // first, in the tenant scope, and only await the handle in `central`.)
                    let nested_central =
                        tenancy::central(async { laravel::task::spawn(whoami()).await.unwrap() }).await;
                    (spawned, blocking.await.unwrap(), nested_central)
                })
                .await
                .unwrap()
            }
        });
        let results = futures::future::join_all(tasks.map(laravel::task::spawn)).await;

        for (i, result) in results.into_iter().enumerate() {
            let tenant = if i % 2 == 0 { &a } else { &b };
            let (spawned, blocking, nested_central) = result.unwrap();
            assert_eq!(spawned, me(tenant));
            assert_eq!(blocking, Some(tenant.id.to_string()));
            assert_eq!(nested_central, None);
        }
        cleanup([a, b]).await;
    });
}

#[test]
#[expect(
    clippy::disallowed_methods,
    reason = "requests need their own tasks to run on several threads, like a server"
)]
fn concurrent_requests_on_many_threads_never_cross() {
    tokio::runtime::Builder::new_multi_thread()
        .worker_threads(8)
        .enable_all()
        .build()
        .unwrap()
        .block_on(async {
            let app = Arc::new(
                common::configure()
                    .with_routing(|routing, _| {
                        routing.web(|route| {
                            route.middleware(tenancy::middleware::require_tenant).group(|route| {
                                route.get("/whoami", async || {
                                    tokio::task::yield_now().await;
                                    let (id, database) = whoami().await.unwrap_or_default();
                                    format!("{id}@{database}")
                                });
                            });
                        });
                    })
                    .create(),
            );
            let setup = Arc::clone(&app);
            let tenants = setup
                .scope(async || {
                    setup_central().await;
                    futures::future::join_all((0..4).map(|_| common::tenant("req"))).await
                })
                .await;

            let requests = (0..80).map(|i| {
                let (app, tenant) = (Arc::clone(&app), tenants[i % tenants.len()].clone());
                tokio::spawn(async move {
                    let response = app.get("/whoami").header("host", format!("{}.test", tenant.id)).await;
                    response.assert_ok();
                    (
                        response.text().clone(),
                        format!("{}@{}", tenant.id, tenant.database_name()),
                    )
                })
            });
            for result in futures::future::join_all(requests).await {
                let (seen, expected) = result.unwrap();
                assert_eq!(seen, expected);
            }

            setup.scope(async || cleanup(tenants).await).await;
        });
}

#[test]
fn a_scope_that_ends_outside_the_application_releases_its_pool() {
    let runtime = tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()
        .unwrap();
    let app = common::create();
    let (tenant, context) = runtime.block_on(app.scope(async || {
        setup_central().await;
        let tenant = bare_tenant("outside").await;
        let context = run(&tenant, async { tenancy::current().unwrap() }).await.unwrap();
        (tenant, context)
    }));

    // The last reference to the scope, and with it the pool lease, drops outside the application.
    drop(context);

    runtime.block_on(app.scope(async || {
        assert_eq!(run(&tenant, notes()).await.unwrap().unwrap(), Vec::<String>::new());
        cleanup([tenant]).await;
    }));
}
