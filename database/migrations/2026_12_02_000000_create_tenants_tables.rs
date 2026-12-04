use laravel::db::{AnyTransaction, Driver};

pub async fn migrate(tx: &mut AnyTransaction<'_>) -> laravel::Result<()> {
    tx.schema()
        .create("tenants", |table| {
            table.string("id").length(63).primary();
            table.string("name");
            table.json("data");
            table.enumeration("status", ["pending", "ready", "failed"]).default("pending");
            table.string("database_name").length(63).nullable().unique();
            table.timestamps();
        })
        .await?;

    tx.schema()
        .create("tenant_domains", |table| {
            table.string("domain").primary();
            table.string("tenant_id").length(63).index();
            table.boolean("is_primary").default(false);
            table.timestamps();

            table.foreign(["tenant_id"]).references("tenants", ["id"]).cascade_on_delete();
        })
        .await?;

    // One primary domain per tenant. MySQL and MariaDB have no partial indexes, so there the
    // registry is the only guard.
    if matches!(tx.driver(), Driver::Postgres | Driver::Sqlite) {
        let primary = match tx.driver() {
            Driver::Postgres => "is_primary",
            _ => "is_primary = 1",
        };
        tx.query(laravel::db::sqlx::AssertSqlSafe(format!(
            "CREATE UNIQUE INDEX tenant_domains_one_primary ON tenant_domains (tenant_id) WHERE {primary}"
        )))
        .statement()
        .await?;
    }

    Ok(())
}
