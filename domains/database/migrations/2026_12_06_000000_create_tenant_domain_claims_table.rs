use laravel::db::AnyTransaction;

pub(crate) async fn migrate(tx: &mut AnyTransaction<'_>) -> laravel::Result<()> {
    // The times of the life cycle are unix seconds, so every database compares them the same way.
    tx.schema()
        .create("tenant_domain_claims", |table| {
            table.id();
            table.string("tenant_id").length(63);
            table.string("domain");
            table.string("token").length(64);
            table.enumeration("status", ["pending", "verified", "failing", "expired", "lost"]).default("pending");
            table.big_integer("claimed_at");
            table.big_integer("verified_at").nullable();
            table.big_integer("failing_since").nullable();
            table.big_integer("checked_at").nullable();
            table.big_integer("next_check_at").nullable().index();
            table.timestamps();

            // Two tenants may claim one domain. The DNS record decides which one gets it.
            table.unique(["tenant_id", "domain"]);
            table.foreign(["tenant_id"]).references("tenants", ["id"]).cascade_on_delete();
        })
        .await
}
