use crate::identity_claim::identity_claim_resource::{IdentityClaim, IdentityClaimPhaseEnum};
use crate::{constants, context_data::ContextData, model::Error, utils};
use futures::StreamExt;
use kube::{
    api::Api,
    client::Client,
    runtime::{
        controller::{Action, Controller},
        watcher::Config,
    },
    Resource, Result,
};
use std::sync::Arc;
use std::time::Duration;

/// Action to be taken upon an `IdentityClaim` resource during reconciliation
enum IdentityClaimAction {
    /// Validate the claim and register it
    Create,
    /// Look for a Ready identity to bind
    Bind,
    /// The claim is bound, so check whether its lifetime has elapsed
    CheckExpiration,
    /// Return the identity to the pool and remove the claim
    Delete,
    /// The claim is in a terminal phase
    NoOp,
}

fn determine_action(identity_claim: &IdentityClaim) -> IdentityClaimAction {
    if identity_claim.meta().deletion_timestamp.is_some() {
        return IdentityClaimAction::Delete;
    }
    if identity_claim.meta().finalizers.as_ref().is_none_or(|finalizers| finalizers.is_empty()) {
        return IdentityClaimAction::Create;
    }
    match identity_claim.status.as_ref().map(|status| status.phase).unwrap_or_default() {
        IdentityClaimPhaseEnum::Pending => IdentityClaimAction::Bind,
        IdentityClaimPhaseEnum::Bound => IdentityClaimAction::CheckExpiration,
        IdentityClaimPhaseEnum::Expired | IdentityClaimPhaseEnum::Failed => IdentityClaimAction::NoOp,
    }
}

async fn reconciler(identity_claim: Arc<IdentityClaim>, context: Arc<ContextData>) -> Result<Action, Error> {
    utils::catch_panics("IdentityClaim", reconcile(identity_claim, context)).await
}

async fn reconcile(identity_claim: Arc<IdentityClaim>, context: Arc<ContextData>) -> Result<Action, Error> {
    match determine_action(&identity_claim) {
        IdentityClaimAction::Create => identity_claim.create(context).await,
        IdentityClaimAction::Bind => identity_claim.bind(context).await,
        IdentityClaimAction::CheckExpiration => identity_claim.check_expiration(context).await,
        IdentityClaimAction::Delete => identity_claim.delete(context).await,
        // A claim that expired or failed is only changed by deleting it
        IdentityClaimAction::NoOp => Ok(Action::requeue(Duration::from_secs(constants::RECONCILE_LONG_FREQUENCY * 10))),
    }
}

/// Initialize the controller
pub async fn run(client: Client, context_data: Arc<ContextData>) {
    let owned_api: Api<IdentityClaim> = Api::<IdentityClaim>::all(client.clone());
    Controller::new(owned_api, Config::default())
        .shutdown_on_signal()
        .run(reconciler, utils::on_error, context_data)
        .for_each(|reconciliation_result| async move { utils::log_reconciliation_result("IdentityClaim", reconciliation_result) })
        .await;
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::identity_claim::identity_claim_resource::IdentityClaimStatus;
    use kube::core::ObjectMeta;

    fn claim(finalizers: bool, deleting: bool, phase: IdentityClaimPhaseEnum) -> IdentityClaim {
        IdentityClaim {
            metadata: ObjectMeta {
                finalizers: finalizers.then(|| vec![constants::OPERATOR_FINALIZER.to_owned()]),
                deletion_timestamp: deleting.then(|| k8s_openapi::apimachinery::pkg::apis::meta::v1::Time(k8s_openapi::jiff::Timestamp::now())),
                ..ObjectMeta::default()
            },
            status: Some(IdentityClaimStatus {
                phase,
                ..IdentityClaimStatus::default()
            }),
            ..IdentityClaim::default()
        }
    }

    #[test]
    fn actions_follow_the_lifecycle() {
        assert!(matches!(determine_action(&claim(false, false, IdentityClaimPhaseEnum::Pending)), IdentityClaimAction::Create));
        assert!(matches!(determine_action(&claim(true, false, IdentityClaimPhaseEnum::Pending)), IdentityClaimAction::Bind));
        assert!(matches!(determine_action(&claim(true, false, IdentityClaimPhaseEnum::Bound)), IdentityClaimAction::CheckExpiration));
        assert!(matches!(determine_action(&claim(true, false, IdentityClaimPhaseEnum::Expired)), IdentityClaimAction::NoOp));
        assert!(matches!(determine_action(&claim(true, false, IdentityClaimPhaseEnum::Failed)), IdentityClaimAction::NoOp));
        assert!(matches!(determine_action(&claim(true, true, IdentityClaimPhaseEnum::Bound)), IdentityClaimAction::Delete));
    }
}
