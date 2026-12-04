use laravel::db::AnyTransaction;

pub async fn migrate(tx: &mut AnyTransaction<'_>) -> laravel::Result<()> {
    tx.query(
        "CREATE TABLE tenants (
            id text PRIMARY KEY CHECK (id ~ '^[a-z0-9][a-z0-9_-]{0,62}$'),
            name text NOT NULL,
            data jsonb NOT NULL DEFAULT '{}',
            status text NOT NULL DEFAULT 'pending' CHECK (status IN ('pending', 'ready', 'failed')),
            database_name text UNIQUE,
            created_at timestamptz NOT NULL DEFAULT now(),
            updated_at timestamptz NOT NULL DEFAULT now()
        )",
    )
    .statement()
    .await?;

    tx.query(
        "CREATE TABLE tenant_domains (
            domain text PRIMARY KEY CHECK (domain = lower(domain)),
            tenant_id text NOT NULL REFERENCES tenants (id) ON DELETE CASCADE,
            is_primary boolean NOT NULL DEFAULT false,
            created_at timestamptz NOT NULL DEFAULT now()
        )",
    )
    .statement()
    .await?;

    tx.query("CREATE UNIQUE INDEX tenant_domains_one_primary ON tenant_domains (tenant_id) WHERE is_primary")
        .statement()
        .await?;

    Ok(())
}
