//! PostgreSQL with a schema for each tenant (`TENANCY_POSTGRES_SCHEMAS`). The tenant schemas share
//! one database with the central tables. Each test tries to reach past the schema: into `public`,
//! into another tenant, or through a session or a copy that outlives its tenant.
//!
//! Run with `TENANCY_TEST_DRIVER=postgres-schemas`. On other drivers, each test returns at once.

mod common;

use std::time::Duration;

use common::{TestDriver, bare_tenant, cleanup, driver, insert_note, notes, setup_central, unique_id};
use laravel::db;
use laravel::db::sqlx::AssertSqlSafe;
use laravel::testing::prelude::*;
use tenancy::provision::{self, NewTenant};
use tenancy::{Error, Tenant, TenantStatus, run};

fn schemas() -> bool {
    driver() == TestDriver::PostgresSchemas
}

async fn statements(sql: &str) -> laravel::Result<()> {
    db::default_connection()?
        .query(AssertSqlSafe(sql.to_owned()))
        .unprepared()
        .await?;
    Ok(())
}

async fn text(sql: &str) -> laravel::Result<String> {
    let value: Option<String> = db::default_connection()?
        .query(AssertSqlSafe(sql.to_owned()))
        .scalar()
        .await?;
    Ok(value.unwrap_or_default())
}

async fn texts(sql: &str) -> laravel::Result<Vec<String>> {
    #[derive(db::FromRow)]
    struct Row {
        value: String,
    }
    let rows: Vec<Row> = db::default_connection()?
        .query(AssertSqlSafe(sql.to_owned()))
        .select_as()
        .await?;
    Ok(rows.into_iter().map(|row| row.value).collect())
}

#[laravel::test(app = common::create)]
async fn a_tenant_sees_only_its_own_schema(_app: Application) {
    if !schemas() {
        return;
    }
    setup_central().await;
    let (a, b) = (bare_tenant("a").await, bare_tenant("b").await);

    run(&a, async {
        assert_eq!(text("SELECT current_schema()::text").await?, a.database_name());
        assert_eq!(text("SELECT current_database()::text").await?, common::CENTRAL_DATABASE);
        assert_eq!(
            text("SELECT current_setting('application_name')").await?,
            format!("tenancy:{}", a.database_name())
        );
        // The central tables are in `public`, which is not on the search path.
        assert!(text("SELECT COUNT(*)::text FROM tenants").await.is_err());
        // b's `notes` is another table.
        insert_note("a's note").await?;
        Ok::<_, laravel::Error>(())
    })
    .await
    .unwrap()
    .unwrap();
    assert_eq!(run(&b, notes()).await.unwrap().unwrap(), Vec::<String>::new());

    cleanup([a, b]).await;
}

/// The sessions that a tenant's pools have open, in any process.
async fn sessions(tenant: &Tenant) -> i64 {
    let name = format!("tenancy:{}", tenant.database_name());
    db::query!(
        db::connection("central").unwrap(),
        "SELECT COUNT(*) FROM pg_stat_activity WHERE application_name = {name}"
    )
    .scalar::<i64>()
    .await
    .unwrap()
    .unwrap_or_default()
}

#[laravel::test(app = common::create)]
async fn dropping_a_schema_ends_the_sessions_of_other_processes(_app: Application) {
    if !schemas() {
        return;
    }
    setup_central().await;
    let acme = bare_tenant("acme").await;
    // A pool of the tenant that `drop` doesn't know about, as in another process.
    let elsewhere = format!("elsewhere:{}", acme.id);
    db::manager().add_connection(elsewhere.clone(), tenancy::database::connection_config(&acme).unwrap());
    db::table("notes").connection(elsewhere.as_str()).count().await.unwrap();
    // Provisioning's own pool, and the other one.
    assert_eq!(sessions(&acme).await, 2);

    tenancy::database::drop(&acme).await.unwrap();

    let mut left = sessions(&acme).await;
    for _ in 0..40 {
        if left == 0 {
            break;
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
        left = sessions(&acme).await;
    }
    assert_eq!(left, 0, "the session of the other pool ends");
    assert!(!tenancy::database::exists(&acme).await.unwrap());
    db::manager().remove_connection(&elsewhere);
    provision::delete(acme).await.unwrap();
}

/// PostgreSQL reserves schema names that start with `pg_`.
fn create_with_reserved_prefix() -> Application {
    common::configure().with_env("TENANCY_DATABASE_PREFIX", "pg_").create()
}

#[laravel::test(app = create_with_reserved_prefix)]
async fn schema_names_that_postgres_reserves_are_refused_before_anything_is_written(_app: Application) {
    if !schemas() {
        return;
    }
    setup_central().await;
    let id = unique_id("reserved");
    let error = provision::create(NewTenant::new(id.clone(), "reserved"))
        .await
        .unwrap_err();
    assert!(
        matches!(&error, Error::Misconfigured(message) if message.contains("PostgreSQL reserves")),
        "{error}"
    );
    assert_eq!(Tenant::find(&id).await.unwrap(), None);
}

const RICH_SCHEMA: &str = "
    CREATE SEQUENCE invoice_numbers START 1000;
    CREATE TABLE authors (
        id bigserial PRIMARY KEY,
        email text NOT NULL UNIQUE,
        joined timestamptz NOT NULL DEFAULT now(),
        number bigint NOT NULL DEFAULT nextval('invoice_numbers')
    );
    CREATE TABLE posts (
        id bigint GENERATED BY DEFAULT AS IDENTITY PRIMARY KEY,
        author_id bigint NOT NULL REFERENCES authors (id) ON DELETE CASCADE,
        body text NOT NULL CHECK (body <> ''),
        length int GENERATED ALWAYS AS (length(body)) STORED
    );
    CREATE INDEX posts_author_id_index ON posts (author_id);
    CREATE UNLOGGED TABLE scratch (value text);
    INSERT INTO authors (email) VALUES ('ada@acme.test'), ('grace@acme.test');
    INSERT INTO posts (author_id, body) VALUES (1, 'first'), (2, 'second'), (2, 'third');
    INSERT INTO scratch VALUES ('kept');
";

const STRUCTURE: &str = "
    SELECT format('%s %s', c.relname, c.relpersistence) AS value FROM pg_class c
      WHERE c.relnamespace = current_schema()::regnamespace AND c.relkind IN ('r', 'S', 'i')
    UNION ALL
    SELECT format('%s %s %s', conname, contype, pg_get_constraintdef(oid)) FROM pg_constraint
      WHERE connamespace = current_schema()::regnamespace
    UNION ALL
    SELECT format('%s.%s %s', c.relname, a.attname, pg_get_expr(d.adbin, d.adrelid)) FROM pg_attrdef d
      JOIN pg_class c ON c.oid = d.adrelid
      JOIN pg_attribute a ON a.attrelid = d.adrelid AND a.attnum = d.adnum
      WHERE c.relnamespace = current_schema()::regnamespace
    ORDER BY 1";

#[laravel::test(app = common::create)]
async fn a_copy_has_the_same_tables_rows_keys_and_names_and_its_own_sequences(_app: Application) {
    if !schemas() {
        return;
    }
    setup_central().await;
    let source = bare_tenant("source").await;
    run(&source, statements(RICH_SCHEMA)).await.unwrap().unwrap();
    let structure = run(&source, texts(STRUCTURE)).await.unwrap().unwrap();

    let mut new = NewTenant::new(unique_id("copy"), "copy");
    new.copy_of = Some(source.clone());
    let copy = provision::create(new).await.unwrap();

    run(&copy, async {
        assert_eq!(texts(STRUCTURE).await?, structure);
        assert_eq!(
            texts("SELECT format('%s %s %s %s', id, author_id, body, length) AS value FROM posts ORDER BY id").await?,
            ["1 1 first 5", "2 2 second 6", "3 2 third 5"]
        );
        assert_eq!(text("SELECT value FROM scratch").await?, "kept");
        // Each sequence continues where the source's was.
        assert_eq!(
            text("INSERT INTO authors (email) VALUES ('linus@acme.test') RETURNING format('%s %s', id, number)")
                .await?,
            "3 1002"
        );
        assert_eq!(
            text("INSERT INTO posts (author_id, body) VALUES (3, 'fourth') RETURNING id::text").await?,
            "4"
        );
        // The foreign key and the check hold in the copy.
        assert!(
            statements("INSERT INTO posts (author_id, body) VALUES (99, 'orphan')")
                .await
                .is_err()
        );
        assert!(
            statements("INSERT INTO posts (author_id, body) VALUES (1, '')")
                .await
                .is_err()
        );
        statements("DELETE FROM authors WHERE id = 2").await?;
        assert_eq!(text("SELECT COUNT(*)::text FROM posts").await?, "2");
        // A migration that drops a serial column drops its sequence too.
        statements("ALTER TABLE authors DROP COLUMN id CASCADE").await?;
        assert!(text("SELECT 'authors_id_seq'::regclass::text").await.is_err());
        Ok::<_, laravel::Error>(())
    })
    .await
    .unwrap()
    .unwrap();

    // The copy's writes didn't touch the source, or its sequences.
    run(&source, async {
        assert_eq!(text("SELECT COUNT(*)::text FROM posts").await?, "3");
        assert_eq!(
            text("INSERT INTO authors (email) VALUES ('linus@acme.test') RETURNING format('%s %s', id, number)")
                .await?,
            "3 1002"
        );
        Ok::<_, laravel::Error>(())
    })
    .await
    .unwrap()
    .unwrap();

    cleanup([source, copy]).await;
}

#[laravel::test(app = common::create)]
async fn a_copy_refuses_objects_it_cannot_copy_and_leaves_no_schema(_app: Application) {
    if !schemas() {
        return;
    }
    setup_central().await;
    let source = bare_tenant("source").await;
    run(
        &source,
        statements("CREATE VIEW recent_notes AS SELECT * FROM notes; CREATE TYPE mood AS ENUM ('ok')"),
    )
    .await
    .unwrap()
    .unwrap();

    let id = unique_id("copy");
    let mut new = NewTenant::new(id.clone(), "copy");
    new.copy_of = Some(source.clone());
    let error = provision::create(new).await.unwrap_err();

    let message = error.to_string();
    assert!(message.contains("objects that a copy does not support"), "{message}");
    assert!(message.contains("type mood, view recent_notes"), "{message}");
    let failed = Tenant::find_or_fail(&id).await.unwrap();
    assert_eq!(failed.status, TenantStatus::Failed);
    assert!(!tenancy::database::exists(&failed).await.unwrap());

    provision::delete(failed).await.unwrap();
    cleanup([source]).await;
}

fn create_with_users() -> Application {
    common::configure().with_env("TENANCY_DATABASE_USERS", "true").create()
}

#[laravel::test(app = create_with_users)]
async fn a_tenant_user_starts_in_its_schema_without_the_pool(_app: Application) {
    if !schemas() {
        return;
    }
    setup_central().await;
    let acme = bare_tenant("acme").await;
    run(&acme, insert_note("hello")).await.unwrap().unwrap();

    // The tenant's URL, without the statements the pool runs first, as `psql` would connect.
    let mut plain = tenancy::database::connection_config(&acme).unwrap();
    plain.init_sql.clear();
    let name = format!("plain:{}", acme.id);
    db::manager().add_connection(name.clone(), plain);
    let connection = db::connection(&name).unwrap();
    let schema: Option<String> = connection
        .query("SELECT current_schema()::text")
        .scalar()
        .await
        .unwrap();
    assert_eq!(schema.unwrap(), acme.database_name());
    assert_eq!(db::table("notes").connection(name.as_str()).count().await.unwrap(), 1);
    // The central tables are out of reach, even by their full name.
    assert!(
        connection
            .query("SELECT COUNT(*) FROM public.tenants")
            .select()
            .await
            .is_err()
    );
    db::manager().remove_connection(&name);

    cleanup([acme]).await;
}
