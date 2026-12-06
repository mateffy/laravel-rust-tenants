//! Events for each change of a claim, such as to send the tenant an email.

use laravel::event::Event;

use crate::Claim;

/// The record was found, or the claim was approved. The domain now identifies the tenant.
#[derive(Debug, Event)]
pub struct DomainVerified {
    /// The claim, as it is now.
    pub claim: Claim,
}

/// The record of a verified domain is gone. The domain keeps working for the grace period.
#[derive(Debug, Event)]
pub struct DomainFailing {
    /// The claim, as it is now.
    pub claim: Claim,
}

/// The record of a failing domain is back.
#[derive(Debug, Event)]
pub struct DomainRecovered {
    /// The claim, as it is now.
    pub claim: Claim,
}

/// The record stayed away for the grace period. The domain no longer identifies the tenant.
#[derive(Debug, Event)]
pub struct DomainLost {
    /// The claim, as it is now.
    pub claim: Claim,
}

/// The tenant did not set the record in time.
#[derive(Debug, Event)]
pub struct ClaimExpired {
    /// The claim, as it is now.
    pub claim: Claim,
}
