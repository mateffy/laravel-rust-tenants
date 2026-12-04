use laravel::db::AnyTransaction;

pub async fn migrate(tx: &mut AnyTransaction<'_>) -> laravel::Result<()> {
    tx.query("CREATE TABLE notes (id serial PRIMARY KEY, body text NOT NULL)")
        .statement()
        .await?;
    Ok(())
}
