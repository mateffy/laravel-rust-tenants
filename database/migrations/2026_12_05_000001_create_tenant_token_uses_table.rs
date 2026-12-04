use laravel::db::AnyTransaction;

pub(crate) async fn migrate(tx: &mut AnyTransaction<'_>) -> laravel::Result<()> {
    tx.schema()
        .alter("tenants", |table| {
            // Tenant tokens issued before this moment (unix seconds) no longer work.
            table.big_integer("tokens_valid_after").nullable();
        })
        .await?;

    // Single-use tenant tokens that were used, until they expire.
    tx.schema()
        .create("tenant_token_uses", |table| {
            table.string("id").length(32).primary();
            table.string("tenant_id").length(63).index();
            table.big_integer("expires_at").index();
            table.timestamp("created_at");
        })
        .await
}
