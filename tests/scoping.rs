//! The tenant scope. Each test tries to make tenant state leak: into another tenant, into code
//! outside the scope, or past the end of the scope.

// Several tests return a future or task handle out of a scope on purpose, to see which tenant it
// runs as later.
#![allow(clippy::async_yields_async, reason = "the future or handle is the value under test")]

mod common;

use std::panic::AssertUnwindSafe;
use std::time::Duration;

use common::{bare_tenant, cleanup, current_database, insert_note, note_count, notes, setup_central, tenant};
use futures::FutureExt;
use laravel::db;
use laravel::testing::prelude::*;
use laravel::time::ToSpan;
use tenancy::{Error, Tenant, central, current, run, spawn, try_current};

/// The tenant id and database the calling code sees, or `None` without a tenant.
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

#[laravel::test(app = common::create)]
async fn the_scope_exposes_the_tenant_and_its_connection(_app: Application) {
    setup_central().await;
    let acme = tenant("acme").await;

    run(&acme, async {
        let context = current().unwrap();
        assert_eq!(context.id(), &acme.id);
        assert_eq!(context.tenant(), &acme);
        assert_eq!(context.connection(), tenancy::database::connection_name(&acme));
        assert_eq!(context.connection(), format!("tenant:{}", acme.id));
        // Entered by `run`, not by a request.
        assert_eq!(context.domain(), None);
        assert_eq!(
            db::default_connection().unwrap().driver(),
            db::connection(context.connection()).unwrap().driver()
        );
    })
    .await
    .unwrap();

    cleanup([acme]).await;
}

#[laravel::test(app = common::create)]
async fn tenant_data_is_isolated(_app: Application) {
    setup_central().await;
    let (a, b) = (tenant("a").await, tenant("b").await);

    run(&a, insert_note("secret of a")).await.unwrap().unwrap();

    assert_eq!(run(&a, notes()).await.unwrap().unwrap(), vec!["secret of a".to_owned()]);
    assert_eq!(run(&b, note_count()).await.unwrap().unwrap(), 0);
    assert_eq!(run(&a, whoami()).await.unwrap(), me(&a));
    assert_eq!(run(&b, whoami()).await.unwrap(), me(&b));

    cleanup([a, b]).await;
}

#[laravel::test(app = common::create)]
async fn queries_without_a_tenant_fail_closed(_app: Application) {
    setup_central().await;

    assert!(
        note_count().await.is_err(),
        "the default connection must not resolve outside a tenant scope"
    );
    assert!(
        db::table("tenants").count().await.is_err(),
        "not even to the central database"
    );
    assert!(matches!(current(), Err(Error::NoTenant)));
    assert!(try_current().is_none());
    assert_eq!(Error::NoTenant.to_string(), "no tenant is active in this scope");
}

#[laravel::test(app = common::create)]
async fn nested_scopes_replace_and_then_restore_the_tenant(_app: Application) {
    setup_central().await;
    let (a, b) = (tenant("a").await, tenant("b").await);

    run(&a, async {
        assert_eq!(whoami().await, me(&a));
        run(&b, async {
            assert_eq!(whoami().await, me(&b));
            run(&a, async { assert_eq!(whoami().await, me(&a)) }).await.unwrap();
            assert_eq!(whoami().await, me(&b));
        })
        .await
        .unwrap();
        assert_eq!(whoami().await, me(&a));

        central(async {
            assert_eq!(whoami().await, None);
            assert!(note_count().await.is_err());
            run(&b, async { assert_eq!(whoami().await, me(&b)) }).await.unwrap();
            assert_eq!(whoami().await, None);
        })
        .await;
        assert_eq!(whoami().await, me(&a));
    })
    .await
    .unwrap();

    assert_eq!(whoami().await, None);
    cleanup([a, b]).await;
}

#[laravel::test(app = common::create)]
async fn central_hides_the_tenant_and_keeps_its_transaction(_app: Application) {
    setup_central().await;
    let acme = tenant("acme").await;

    run(&acme, async {
        let connection = db::default_connection()?;
        connection
            .transaction(async |tx| {
                tx.query("INSERT INTO notes (body) VALUES ('before central')")
                    .statement()
                    .await?;

                central(async {
                    assert!(try_current().is_none());
                    assert!(note_count().await.is_err(), "central code can't reach tenant tables");
                    let tenants = tenancy::registry::central()?.query("SELECT count(*) FROM tenants");
                    let tenants: Option<i64> = tenants.scalar().await?;
                    assert!(tenants.unwrap_or_default() >= 1);
                    Ok::<_, laravel::Error>(())
                })
                .await?;

                tx.query("INSERT INTO notes (body) VALUES ('after central')")
                    .statement()
                    .await?;
                Ok(())
            })
            .await?;

        assert_eq!(current()?.id(), &acme.id);
        assert_eq!(note_count().await?, 2);
        Ok::<_, laravel::Error>(())
    })
    .await
    .unwrap()
    .unwrap();

    cleanup([acme]).await;
}

#[laravel::test(app = common::create)]
async fn another_tenant_inside_a_transaction_does_not_join_it(_app: Application) {
    setup_central().await;
    let (a, b) = (tenant("a").await, tenant("b").await);

    let rolled_back = run(&a, async {
        db::default_connection()?
            .transaction(async |tx| {
                tx.query("INSERT INTO notes (body) VALUES ('rolled back in a')")
                    .statement()
                    .await?;
                run(&b, insert_note("committed in b")).await??;
                Err::<(), _>(laravel::Error::msg("roll back a"))
            })
            .await
    })
    .await
    .unwrap();

    assert!(rolled_back.is_err());
    assert_eq!(
        run(&a, note_count()).await.unwrap().unwrap(),
        0,
        "a's transaction rolled back"
    );
    assert_eq!(
        run(&b, notes()).await.unwrap().unwrap(),
        vec!["committed in b".to_owned()],
        "b's write was never part of a's transaction"
    );

    cleanup([a, b]).await;
}

#[laravel::test(app = common::create)]
async fn interleaved_scopes_on_one_task_never_cross(_app: Application) {
    setup_central().await;
    let (a, b) = (tenant("a").await, tenant("b").await);

    // `join!` polls both futures on the same task, switching at every `.await`.
    let check = |tenant: Tenant| async move {
        run(&tenant, async {
            for step in 0..25 {
                insert_note(&format!("{}-{step}", tenant.id)).await?;
                tokio::task::yield_now().await;
                assert_eq!(whoami().await, me(&tenant), "step {step}");
            }
            Ok::<_, laravel::Error>(())
        })
        .await
    };
    let (ra, rb) = tokio::join!(check(a.clone()), check(b.clone()));
    ra.unwrap().unwrap();
    rb.unwrap().unwrap();

    for tenant in [&a, &b] {
        let notes = run(tenant, notes()).await.unwrap().unwrap();
        assert_eq!(notes.len(), 25);
        assert!(
            notes.iter().all(|note| note.starts_with(tenant.id.as_str())),
            "{notes:?}"
        );
    }
    cleanup([a, b]).await;
}

#[laravel::test(app = common::create)]
async fn many_tasks_for_many_tenants_never_cross(_app: Application) {
    setup_central().await;
    let tenants = futures::future::join_all((0..4).map(|_| bare_tenant("many"))).await;

    let tasks = (0..80).map(|i| {
        let tenant = tenants[i % tenants.len()].clone();
        spawn(async move {
            run(&tenant, async {
                tokio::time::sleep(Duration::from_millis((i * 7 % 13) as u64)).await;
                insert_note(tenant.id.as_str()).await?;
                tokio::task::yield_now().await;
                Ok::<_, laravel::Error>(whoami().await == me(&tenant))
            })
            .await
        })
    });

    for result in futures::future::join_all(tasks).await {
        assert!(result.unwrap().unwrap().unwrap());
    }
    for tenant in &tenants {
        let notes = run(tenant, notes()).await.unwrap().unwrap();
        assert_eq!(notes.len(), 20);
        assert!(notes.iter().all(|note| note == tenant.id.as_str()));
    }
    cleanup(tenants).await;
}

#[laravel::test(app = common::create)]
async fn a_cancelled_scope_leaves_nothing_behind(_app: Application) {
    setup_central().await;
    let (a, b) = (tenant("a").await, tenant("b").await);

    let timed_out = tokio::time::timeout(Duration::from_millis(5), run(&a, std::future::pending::<()>())).await;
    assert!(timed_out.is_err());
    assert_eq!(whoami().await, None);
    assert!(note_count().await.is_err());

    run(&b, async {
        let inner = tokio::time::timeout(Duration::from_millis(5), run(&a, std::future::pending::<()>()));
        assert!(inner.await.is_err());
        assert_eq!(whoami().await, me(&b));

        // A `select!` that drops the losing tenant's scope mid-flight.
        tokio::select! {
            _ = run(&a, std::future::pending::<()>()) => unreachable!(),
            () = tokio::task::yield_now() => {}
        }
        assert_eq!(whoami().await, me(&b));
    })
    .await
    .unwrap();

    cleanup([a, b]).await;
}

#[laravel::test(app = common::create)]
async fn a_panic_inside_a_scope_leaves_nothing_behind(_app: Application) {
    setup_central().await;
    let (a, b) = (tenant("a").await, tenant("b").await);

    let panicked = AssertUnwindSafe(run(&a, async { panic!("handler bug") }))
        .catch_unwind()
        .await;
    assert!(panicked.is_err());
    assert_eq!(whoami().await, None);
    assert!(note_count().await.is_err());

    run(&b, async {
        let panicked = AssertUnwindSafe(run(&a, async { panic!("nested bug") }))
            .catch_unwind()
            .await;
        assert!(panicked.is_err());
        assert_eq!(whoami().await, me(&b));
    })
    .await
    .unwrap();

    // A panicking spawned task doesn't poison the tenant for later tasks either.
    let task = run(&a, async { spawn(async { panic!("task bug") }) }).await.unwrap();
    assert!(task.await.is_err());
    assert_eq!(run(&a, whoami()).await.unwrap(), me(&a));

    cleanup([a, b]).await;
}

#[laravel::test(app = common::create)]
async fn a_future_runs_as_the_scope_that_polls_it_not_the_one_that_built_it(_app: Application) {
    setup_central().await;
    let (a, b) = (tenant("a").await, tenant("b").await);
    run(&a, insert_note("only in a")).await.unwrap().unwrap();

    // Built inside a's scope, but not awaited there.
    let unpolled = run(&a, async { notes() }).await.unwrap();
    assert!(unpolled.await.is_err(), "outside any scope it fails closed");

    let unpolled = run(&a, async { notes() }).await.unwrap();
    assert_eq!(
        run(&b, unpolled).await.unwrap().unwrap(),
        Vec::<String>::new(),
        "inside b it reads b"
    );

    cleanup([a, b]).await;
}

#[laravel::test(app = common::create)]
#[expect(clippy::disallowed_methods, reason = "shows that `tokio::spawn` loses the tenant")]
async fn spawn_keeps_the_tenant_and_other_spawns_fail_closed(_app: Application) {
    setup_central().await;
    let acme = tenant("acme").await;

    run(&acme, async {
        // `tenancy::spawn` keeps the tenant.
        assert_eq!(spawn(whoami()).await.unwrap(), me(&acme));

        // The framework's spawns keep the tenant's connection, so they keep the tenant too: the
        // database and `current()` never disagree.
        assert_eq!(laravel::task::spawn(whoami()).await.unwrap(), me(&acme));
        let blocking = laravel::task::spawn_blocking(|| try_current().map(|context| context.id().clone()));
        assert_eq!(blocking.await.unwrap(), Some(acme.id.clone()));

        // Plain `tokio::spawn` keeps neither the application nor the tenant.
        assert!(tokio::spawn(async { try_current().is_none() }).await.unwrap());
    })
    .await
    .unwrap();

    // Outside a scope, and inside `central`, no spawn has a tenant to keep.
    assert_eq!(spawn(whoami()).await.unwrap(), None);
    assert_eq!(laravel::task::spawn(whoami()).await.unwrap(), None);
    let in_central = run(
        &acme,
        central(async {
            (
                spawn(whoami()).await.unwrap(),
                laravel::task::spawn(whoami()).await.unwrap(),
            )
        }),
    )
    .await
    .unwrap();
    assert_eq!(in_central, (None, None));

    // After the tenant is deleted, a task that still holds its connection has no tenant.
    let (go, wait) = tokio::sync::oneshot::channel::<()>();
    let late = run(&acme, async {
        laravel::task::spawn(async {
            wait.await.ok();
            try_current().is_none()
        })
    })
    .await
    .unwrap();
    tenancy::provision::delete(acme.clone()).await.unwrap();
    go.send(()).unwrap();
    assert!(late.await.unwrap());
}

#[laravel::test(app = common::create)]
async fn a_spawned_task_keeps_its_tenant_after_the_scope_ends(_app: Application) {
    setup_central().await;
    let (a, b) = (tenant("a").await, tenant("b").await);
    let (go, wait) = tokio::sync::oneshot::channel::<()>();

    let task = run(&a, async {
        spawn(async move {
            wait.await.ok();
            insert_note("late write").await.unwrap();
            whoami().await
        })
    })
    .await
    .unwrap();

    // The scope of a has ended; the caller is now in b.
    run(&b, async {
        go.send(()).unwrap();
        assert_eq!(task.await.unwrap(), me(&a));
        assert_eq!(note_count().await.unwrap(), 0);
    })
    .await
    .unwrap();
    assert_eq!(run(&a, notes()).await.unwrap().unwrap(), vec!["late write".to_owned()]);

    cleanup([a, b]).await;
}

#[laravel::test(app = common::create)]
async fn cache_entries_are_per_tenant(_app: Application) {
    setup_central().await;
    let (a, b) = (tenant("a").await, tenant("b").await);

    run(&a, tenancy::cache::put("plan", "pro", 5.minutes()))
        .await
        .unwrap()
        .unwrap();

    assert_eq!(
        run(&a, async { tenancy::cache::key("plan") }).await.unwrap().unwrap(),
        format!("tenant:{}:plan", a.id)
    );
    assert_eq!(
        run(&a, tenancy::cache::get::<String>("plan")).await.unwrap().unwrap(),
        Some("pro".to_owned())
    );
    assert!(run(&a, tenancy::cache::has("plan")).await.unwrap().unwrap());
    assert_eq!(
        run(&b, tenancy::cache::get::<String>("plan")).await.unwrap().unwrap(),
        None
    );
    assert!(!run(&b, tenancy::cache::has("plan")).await.unwrap().unwrap());
    assert!(
        !run(&b, tenancy::cache::forget("plan")).await.unwrap().unwrap(),
        "b can't delete a's entry"
    );
    assert_eq!(
        laravel::cache::get::<String>("plan").await.unwrap(),
        None,
        "the global key is separate"
    );

    assert!(run(&a, tenancy::cache::forget("plan")).await.unwrap().unwrap());
    assert!(!run(&a, tenancy::cache::has("plan")).await.unwrap().unwrap());

    cleanup([a, b]).await;
}

#[laravel::test(app = common::create)]
async fn crafted_cache_keys_cannot_reach_another_tenant(_app: Application) {
    setup_central().await;
    let a = tenant("a").await;
    // The id of b starts with a's id, the classic prefix collision.
    let b_id = tenancy::TenantId::new(format!("{}-b", a.id)).unwrap();
    let b = tenancy::provision::create(tenancy::provision::NewTenant::new(b_id, "b"))
        .await
        .unwrap();

    run(&b, tenancy::cache::put("token", "b's secret", 5.minutes()))
        .await
        .unwrap()
        .unwrap();

    for crafted in [
        "-b:token",
        ":token",
        "../b:token",
        "*",
        "token",
        &format!("tenant:{}:token", b.id),
    ] {
        let seen = run(&a, tenancy::cache::get::<String>(crafted)).await.unwrap().unwrap();
        assert_eq!(seen, None, "{crafted}");
    }

    run(&b, tenancy::cache::forget("token")).await.unwrap().unwrap();
    cleanup([a, b]).await;
}

#[laravel::test(app = common::create)]
async fn the_tenant_cache_fails_closed_without_a_tenant(_app: Application) {
    setup_central().await;

    assert!(matches!(tenancy::cache::key("x"), Err(Error::NoTenant)));
    assert!(matches!(tenancy::cache::get::<String>("x").await, Err(Error::NoTenant)));
    assert!(matches!(
        tenancy::cache::put("x", 1, 1.minutes()).await,
        Err(Error::NoTenant)
    ));
    assert!(matches!(tenancy::cache::has("x").await, Err(Error::NoTenant)));
    assert!(matches!(tenancy::cache::forget("x").await, Err(Error::NoTenant)));
    let in_central = central(async { tenancy::cache::get::<String>("x").await }).await;
    assert!(matches!(in_central, Err(Error::NoTenant)));
}

#[laravel::test(app = common::create)]
async fn urls_use_the_primary_domain_outside_requests(_app: Application) {
    setup_central().await;
    let acme = tenant("acme").await;
    let local = tenancy::Domain::parse(&format!("{}.localhost:8080", acme.id)).unwrap();
    acme.add_domain(&local).await.unwrap();

    let url = run(&acme, tenancy::url::to("/invoices/7")).await.unwrap().unwrap();
    assert!(url.ends_with(&format!("://{}.test/invoices/7", acme.id)), "{url}");
    let url = run(&acme, tenancy::url::to("/search?q=a b")).await.unwrap().unwrap();
    assert!(url.contains(&format!("://{}.test/search?q=", acme.id)), "{url}");

    // A URL on another host stays there; it never gains the tenant's domain as a prefix.
    let url = run(&acme, tenancy::url::to("https://example.com/x"))
        .await
        .unwrap()
        .unwrap();
    assert_eq!(url, "https://example.com/x");

    acme.remove_domain(&acme.primary_domain().await.unwrap().unwrap())
        .await
        .unwrap();
    let url = run(&acme, tenancy::url::to("/x")).await.unwrap().unwrap();
    assert!(url.ends_with(&format!("://{local}/x")), "{url}");

    cleanup([acme]).await;
}

#[laravel::test(app = common::create)]
async fn urls_fail_without_a_tenant_or_a_domain(_app: Application) {
    setup_central().await;
    let lonely = bare_tenant("lonely").await;

    assert!(matches!(tenancy::url::to("/x").await, Err(Error::NoTenant)));
    let error = run(&lonely, tenancy::url::to("/x")).await.unwrap().unwrap_err();
    assert!(
        matches!(&error, Error::Misconfigured(message) if message.contains("has no domain")),
        "{error}"
    );

    cleanup([lonely]).await;
}

#[laravel::test(app = common::create)]
async fn a_query_or_cursor_built_in_a_scope_stays_on_that_tenants_database(_app: Application) {
    use futures::TryStreamExt;

    setup_central().await;
    let (a, b) = (tenant("a").await, tenant("b").await);
    for note in ["a1", "a2", "a3"] {
        run(&a, insert_note(note)).await.unwrap().unwrap();
    }
    run(&b, insert_note("b1")).await.unwrap().unwrap();

    // Builder futures and cursors resolve their connection when they are built, not when they
    // are polled: polled in b, or after the scope ended, they still read a, never a mix.
    let count = run(&a, async { db::table("notes").count() }).await.unwrap();
    assert_eq!(run(&b, count).await.unwrap().unwrap(), 3);
    let count = run(&a, async { db::table("notes").count() }).await.unwrap();
    assert_eq!(count.await.unwrap(), 3);

    let mut cursor = run(&a, async {
        db::table("notes").select(["body"]).order_by("id").cursor::<(String,)>()
    })
    .await
    .unwrap();
    let first = run(&a, cursor.try_next()).await.unwrap().unwrap();
    let rest: Vec<(String,)> = run(&b, cursor.try_collect()).await.unwrap().unwrap();
    assert_eq!(first, Some(("a1".to_owned(),)));
    assert_eq!(rest, vec![("a2".to_owned(),), ("a3".to_owned(),)]);

    // Built outside any scope, the same query fails, also when it's polled inside one.
    let unscoped = db::table("notes").count();
    assert!(run(&a, unscoped).await.unwrap().is_err());
    let unscoped = db::table("notes").cursor::<(String,)>();
    assert!(run(&a, unscoped.try_collect::<Vec<_>>()).await.unwrap().is_err());

    cleanup([a, b]).await;
}

fn app_with_one_connection_per_tenant() -> Application {
    common::configure().with_env("TENANCY_POOL_SIZE", "1").create()
}

#[laravel::test(app = app_with_one_connection_per_tenant)]
async fn a_pool_of_one_connection_queues_work_but_never_crosses_tenants(_app: Application) {
    setup_central().await;
    let (a, b) = (bare_tenant("one-a").await, bare_tenant("one-b").await);

    let tasks = (0..40).map(|i| {
        let tenant = if i % 2 == 0 { a.clone() } else { b.clone() };
        spawn(async move {
            run(&tenant, async {
                db::default_connection()?
                    .transaction(async |tx| {
                        tx.query("INSERT INTO notes (body) VALUES ('queued')")
                            .statement()
                            .await?;
                        tokio::task::yield_now().await;
                        Ok(())
                    })
                    .await?;
                Ok::<_, laravel::Error>(whoami().await == me(&tenant))
            })
            .await
        })
    });

    let results = tokio::time::timeout(Duration::from_secs(20), futures::future::join_all(tasks))
        .await
        .expect("one connection per tenant must not deadlock");
    for result in results {
        assert!(result.unwrap().unwrap().unwrap());
    }
    for tenant in [&a, &b] {
        assert_eq!(run(tenant, note_count()).await.unwrap().unwrap(), 20);
    }
    cleanup([a, b]).await;
}

#[laravel::test(app = common::create)]
async fn a_tenant_connection_refuses_to_serve_a_different_database(_app: Application) {
    setup_central().await;
    let (a, b) = (tenant("a").await, tenant("b").await);

    // The guard of a's connection, on a connection that points at b's database: as if a server
    // URL, a proxy, or a pooler routed a's queries to b.
    // The guard is the last statement. With a schema for each tenant, the ones before it select
    // b's schema.
    let mut misrouted = tenancy::database::connection_config(&b).unwrap();
    let guard = tenancy::database::connection_config(&a)
        .unwrap()
        .init_sql
        .pop()
        .unwrap();
    *misrouted.init_sql.last_mut().unwrap() = guard;
    misrouted.acquire_timeout = Duration::from_secs(1).into();
    let name = format!("misrouted:{}", a.id);
    db::manager().add_connection(name.clone(), misrouted);

    let result = db::table("notes").connection(name.as_str()).count().await;
    assert!(result.is_err(), "a connection to the wrong database must not open");

    // The real connections still open and pass their guard.
    assert_eq!(run(&a, whoami()).await.unwrap(), me(&a));
    assert_eq!(run(&b, whoami()).await.unwrap(), me(&b));

    db::manager().remove_connection(&name);
    cleanup([a, b]).await;
}
