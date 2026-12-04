use laravel::db::AnyTransaction;

pub(crate) async fn migrate(tx: &mut AnyTransaction<'_>) -> laravel::Result<()> {
    tx.schema()
        .alter("tenants", |table| {
            // The tenant's own database user, when `TENANCY_DATABASE_USERS` is on. The password is
            // encrypted with `APP_KEY`.
            table.string("database_user").length(32).nullable();
            table.text("database_password").nullable();
        })
        .await
}
