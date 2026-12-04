use laravel::db::AnyTransaction;

/// Fails, so provisioning has to roll back.
pub(crate) async fn migrate(tx: &mut AnyTransaction<'_>) -> laravel::Result<()> {
    tx.query("SELECT * FROM a_table_that_does_not_exist").statement().await?;
    Ok(())
}
