use futures::StreamExt;
use k8s_openapi::api::{core::v1::Secret, networking::v1::NetworkPolicy};
use kube::{
    api::Api,
    client::Client,
    runtime::{
        controller::{Action, Controller},
        watcher::Config,
    },
    Resource, ResourceExt, Result,
};
use std::sync::Arc;
use tokio::time::Duration;

use crate::{
    constants,
    context_data::ContextData,
    gnosis_vpn_client::{
        gnosis_vpn_client_resource::{GnosisVPNClient, GnosisVpnClientPhaseEnum},
        gnosis_vpn_client_vm,
    },
    model::Error,
    utils,
};

/// Action to be taken upon a `GnosisVPNClient` resource during reconciliation
#[derive(Debug, PartialEq)]
enum GnosisVpnClientAction {
    /// Lock the identity and create the resources of the client
    Create,
    /// The creation was interrupted before the installation started, so the resources are created again
    Deploy,
    /// The spec has changed, so the virtual machine is recreated
    Modify,
    /// Delete all the resources and unlock the identity
    Delete,
    /// The `VirtualMachine` is missing (e.g. manually deleted) and needs to be recreated
    RecreateVm,
    /// Look if the guest has finished the installation
    CheckReady,
    /// The guest was powered off: release the identity and keep the pod, with its logs
    Stop,
    /// Nothing to do
    NoOp,
}

/// What the virtual machine of a client is doing
#[derive(Debug, PartialEq, Clone, Copy)]
enum VmState {
    Missing,
    Running,
    /// The guest was powered off and its pod is `Completed`
    PoweredOff,
}

/// Decides the action from the state of the resource. `vm` is only known for the phases that have a virtual machine
fn decide(client: &GnosisVPNClient, vm: Option<VmState>) -> GnosisVpnClientAction {
    if client.meta().deletion_timestamp.is_some() && client.status.is_some() {
        return GnosisVpnClientAction::Delete;
    }
    let current_generation = client.meta().generation.unwrap_or(0);
    let has_finalizer = client.meta().finalizers.as_ref().is_some_and(|finalizers| !finalizers.is_empty());
    let Some(status) = client.status.as_ref() else {
        // A resource being deleted without status was never provisioned, so there is nothing to clean up
        return if client.meta().deletion_timestamp.is_some() {
            GnosisVpnClientAction::NoOp
        } else {
            GnosisVpnClientAction::Create
        };
    };
    if !has_finalizer {
        // Failed before anything was created (e.g. an invalid spec): wait for the user to change it
        if status.phase == GnosisVpnClientPhaseEnum::Failed && status.observed_generation >= current_generation {
            return GnosisVpnClientAction::NoOp;
        }
        return GnosisVpnClientAction::Create;
    }
    let spec_changed = status.observed_generation < current_generation;
    match status.phase {
        GnosisVpnClientPhaseEnum::Deleting => GnosisVpnClientAction::NoOp,
        // A change of the spec starts the virtual machine again
        GnosisVpnClientPhaseEnum::Stopped if spec_changed => GnosisVpnClientAction::Modify,
        GnosisVpnClientPhaseEnum::Stopped => GnosisVpnClientAction::NoOp,
        GnosisVpnClientPhaseEnum::Failed if spec_changed => GnosisVpnClientAction::Modify,
        GnosisVpnClientPhaseEnum::Failed => GnosisVpnClientAction::NoOp,
        GnosisVpnClientPhaseEnum::Initializing => GnosisVpnClientAction::Deploy,
        GnosisVpnClientPhaseEnum::Installing | GnosisVpnClientPhaseEnum::Ready => {
            if vm == Some(VmState::Missing) {
                GnosisVpnClientAction::RecreateVm
            } else if vm == Some(VmState::PoweredOff) {
                GnosisVpnClientAction::Stop
            } else if spec_changed {
                GnosisVpnClientAction::Modify
            } else if status.phase == GnosisVpnClientPhaseEnum::Installing {
                GnosisVpnClientAction::CheckReady
            } else {
                GnosisVpnClientAction::NoOp
            }
        }
    }
}

async fn determine_action(client: &GnosisVPNClient, context: &Arc<ContextData>) -> Result<GnosisVpnClientAction, Error> {
    let vm = match client.status.as_ref().map(|status| status.phase) {
        Some(GnosisVpnClientPhaseEnum::Installing | GnosisVpnClientPhaseEnum::Ready) if client.meta().deletion_timestamp.is_none() => {
            let namespace = client.namespace().ok_or_else(|| Error::UserInputError("The GnosisVPNClient resource has no namespace".to_owned()))?;
            let name = client.name_any();
            Some(if gnosis_vpn_client_vm::get_virtual_machine(&context.client, &namespace, &name).await?.is_none() {
                VmState::Missing
            } else if gnosis_vpn_client_vm::launcher_pod_completed(&context.client, &namespace, &name).await? {
                VmState::PoweredOff
            } else {
                VmState::Running
            })
        }
        _ => None,
    };
    Ok(decide(client, vm))
}

async fn reconciler(client: Arc<GnosisVPNClient>, context: Arc<ContextData>) -> Result<Action, Error> {
    utils::catch_panics("GnosisVPNClient", reconcile(client, context)).await
}

async fn reconcile(client: Arc<GnosisVPNClient>, context: Arc<ContextData>) -> Result<Action, Error> {
    match determine_action(&client, &context).await? {
        GnosisVpnClientAction::Create => client.create(context.clone()).await,
        GnosisVpnClientAction::Deploy => client.deploy_pending(context.clone()).await,
        GnosisVpnClientAction::Modify => client.modify(context.clone()).await,
        GnosisVpnClientAction::Delete => client.delete(context.clone()).await,
        GnosisVpnClientAction::RecreateVm => client.recreate_vm(context.clone()).await,
        GnosisVpnClientAction::CheckReady => client.check_ready(context.clone()).await,
        GnosisVpnClientAction::Stop => client.stop(context.clone()).await,
        GnosisVpnClientAction::NoOp => Ok(Action::requeue(Duration::from_secs(constants::RECONCILE_SHORT_FREQUENCY))),
    }
}

/// Initialize the controller
pub async fn run(client: Client, context_data: Arc<ContextData>) {
    let owned_api: Api<GnosisVPNClient> = Api::<GnosisVPNClient>::all(client.clone());
    let secret = Api::<Secret>::all(client.clone());
    let network_policy = Api::<NetworkPolicy>::all(client.clone());
    Controller::new(owned_api, Config::default())
        .owns(secret, Config::default())
        .owns(network_policy, Config::default())
        .shutdown_on_signal()
        .run(reconciler, utils::on_error, context_data)
        .for_each(|reconciliation_result| async move { utils::log_reconciliation_result("GnosisVPNClient", reconciliation_result) })
        .await;
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::gnosis_vpn_client::gnosis_vpn_client_resource::GnosisVpnClientStatus;
    use kube::core::ObjectMeta;

    fn resource(finalizers: bool, deleting: bool, phase: GnosisVpnClientPhaseEnum, observed_generation: i64, generation: i64) -> GnosisVPNClient {
        GnosisVPNClient {
            metadata: ObjectMeta {
                finalizers: finalizers.then(|| vec![constants::OPERATOR_FINALIZER.to_owned()]),
                deletion_timestamp: deleting.then(|| k8s_openapi::apimachinery::pkg::apis::meta::v1::Time(k8s_openapi::jiff::Timestamp::now())),
                generation: Some(generation),
                ..ObjectMeta::default()
            },
            status: Some(GnosisVpnClientStatus {
                phase,
                observed_generation,
                message: None,
                identity_name: None,
            }),
            ..GnosisVPNClient::default()
        }
    }

    #[test]
    fn a_new_resource_is_created() {
        let mut new = resource(false, false, GnosisVpnClientPhaseEnum::Initializing, 0, 1);
        new.status = None;
        assert_eq!(decide(&new, None), GnosisVpnClientAction::Create);
        assert_eq!(decide(&resource(false, false, GnosisVpnClientPhaseEnum::Initializing, 1, 1), None), GnosisVpnClientAction::Create);
    }

    #[test]
    fn an_interrupted_creation_is_resumed() {
        assert_eq!(decide(&resource(true, false, GnosisVpnClientPhaseEnum::Initializing, 1, 1), None), GnosisVpnClientAction::Deploy);
    }

    #[test]
    fn an_installing_client_is_checked_until_it_is_ready_and_then_left_alone() {
        assert_eq!(
            decide(&resource(true, false, GnosisVpnClientPhaseEnum::Installing, 1, 1), Some(VmState::Running)),
            GnosisVpnClientAction::CheckReady
        );
        assert_eq!(
            decide(&resource(true, false, GnosisVpnClientPhaseEnum::Ready, 1, 1), Some(VmState::Running)),
            GnosisVpnClientAction::NoOp
        );
    }

    #[test]
    fn a_missing_vm_is_recreated_whatever_the_phase() {
        assert_eq!(
            decide(&resource(true, false, GnosisVpnClientPhaseEnum::Installing, 1, 1), Some(VmState::Missing)),
            GnosisVpnClientAction::RecreateVm
        );
        assert_eq!(
            decide(&resource(true, false, GnosisVpnClientPhaseEnum::Ready, 1, 1), Some(VmState::Missing)),
            GnosisVpnClientAction::RecreateVm
        );
    }

    #[test]
    fn a_powered_off_vm_stops_the_client_and_a_stopped_client_is_left_alone_until_its_spec_changes() {
        for phase in [GnosisVpnClientPhaseEnum::Installing, GnosisVpnClientPhaseEnum::Ready] {
            assert_eq!(decide(&resource(true, false, phase, 1, 1), Some(VmState::PoweredOff)), GnosisVpnClientAction::Stop);
        }
        assert_eq!(decide(&resource(true, false, GnosisVpnClientPhaseEnum::Stopped, 1, 1), None), GnosisVpnClientAction::NoOp);
        assert_eq!(decide(&resource(true, false, GnosisVpnClientPhaseEnum::Stopped, 1, 2), None), GnosisVpnClientAction::Modify);
        assert_eq!(decide(&resource(true, true, GnosisVpnClientPhaseEnum::Stopped, 1, 1), None), GnosisVpnClientAction::Delete);
    }

    #[test]
    fn a_spec_change_recreates_the_vm() {
        assert_eq!(
            decide(&resource(true, false, GnosisVpnClientPhaseEnum::Ready, 1, 2), Some(VmState::Running)),
            GnosisVpnClientAction::Modify
        );
        assert_eq!(
            decide(&resource(true, false, GnosisVpnClientPhaseEnum::Installing, 1, 2), Some(VmState::Running)),
            GnosisVpnClientAction::Modify
        );
    }

    #[test]
    fn a_failed_client_waits_for_a_change_of_the_spec() {
        assert_eq!(decide(&resource(true, false, GnosisVpnClientPhaseEnum::Failed, 1, 1), None), GnosisVpnClientAction::NoOp);
        assert_eq!(decide(&resource(true, false, GnosisVpnClientPhaseEnum::Failed, 1, 2), None), GnosisVpnClientAction::Modify);
    }

    #[test]
    fn an_invalid_resource_that_never_got_its_resources_waits_for_a_change_of_the_spec() {
        assert_eq!(decide(&resource(false, false, GnosisVpnClientPhaseEnum::Failed, 1, 1), None), GnosisVpnClientAction::NoOp);
        assert_eq!(decide(&resource(false, false, GnosisVpnClientPhaseEnum::Failed, 1, 2), None), GnosisVpnClientAction::Create);
    }

    #[test]
    fn a_deleted_resource_is_cleaned_up() {
        assert_eq!(decide(&resource(true, true, GnosisVpnClientPhaseEnum::Ready, 1, 1), None), GnosisVpnClientAction::Delete);
        assert_eq!(decide(&resource(true, true, GnosisVpnClientPhaseEnum::Deleting, 1, 1), None), GnosisVpnClientAction::Delete, "resumed");
    }

    #[test]
    fn a_resource_deleted_without_status_has_nothing_to_clean() {
        let mut deleted = resource(true, true, GnosisVpnClientPhaseEnum::Ready, 1, 1);
        deleted.status = None;
        assert_eq!(decide(&deleted, None), GnosisVpnClientAction::NoOp);
    }
}
