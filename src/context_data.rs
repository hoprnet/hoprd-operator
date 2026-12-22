use k8s_openapi::api::apps::v1::Deployment;
use k8s_openapi::api::batch::v1::CronJob;
use k8s_openapi::NamespaceResourceScope;
use serde_json::json;
use std::{collections::BTreeMap, sync::Arc};
use tokio::sync::RwLock;
use tracing::{debug, error, warn};

use kube::{
    api::{ListParams, Patch, PatchParams},
    runtime::events::{Recorder, Reporter},
    runtime::reflector::{self, store::Writer, Store},
    Api, Client, Resource, ResourceExt,
};

use crate::{
    constants,
    events::ResourceEvent,
    gnosis_vpn_client::gnosis_vpn_client_resource::GnosisVPNClient,
    hoprd::hoprd_resource::Hoprd,
    identity_claim::identity_claim_resource::IdentityClaim,
    identity_hoprd::identity_hoprd_resource::IdentityHoprd,
    identity_pool::identity_pool_resource::{IdentityPool, IdentityPoolPhaseEnum},
    model::Error,
    operator_config::OperatorConfig,
};

#[derive(Clone)]
pub struct ContextData {
    /// Kubernetes client to make Kubernetes API requests with. Required for K8S resource management.
    pub client: Client,
    /// In memory state
    pub state: Arc<RwLock<State>>,

    pub config: OperatorConfig,

    /// In memory cache of the hoprd node deployments, kept up to date by a reflector driven by the Hoprd controller
    pub deployment_store: Store<Deployment>,

    /// In memory cache of the identity pool auto-funding CronJobs, kept up to date by a reflector driven by the IdentityPool controller
    pub cron_job_faucet_store: Store<CronJob>,
}

/// State wrapper around the controller outputs for the web server
impl ContextData {
    // Create a Controller Context that can update State. Returns the writer ends of the deployment
    // and cron job faucet caches, which must be driven by watchers to keep the stores up to date.
    pub async fn new(client: Client, config: OperatorConfig) -> (Self, Writer<Deployment>, Writer<CronJob>) {
        let api = Api::<IdentityPool>::all(client.clone());
        let pools: Vec<IdentityPool> = match api.list(&ListParams::default()).await {
            Ok(list) => list.items.clone(),
            Err(e) => {
                debug!("Could not fetch IdentityPools: {}", e);
                vec![]
            }
        };

        let (deployment_store, deployment_writer) = reflector::store();
        let (cron_job_faucet_store, cron_job_faucet_writer) = reflector::store();
        let context_data = ContextData {
            client,
            state: Arc::new(RwLock::new(State::new(pools))),
            config,
            deployment_store,
            cron_job_faucet_store,
        };
        (context_data, deployment_writer, cron_job_faucet_writer)
    }

    pub async fn sync_identity_pools(&self) -> Result<(), String> {
        let api_identity_pools: Api<IdentityPool> = Api::all(self.client.clone());
        let identity_pools = api_identity_pools
            .list(&ListParams::default())
            .await
            .map_err(|e| {
                error!("Could not fetch IdentityPools: {}", e);
                "Could not fetch IdentityPools".to_string()
            })?
            .items;
        let api_identities: Api<IdentityHoprd> = Api::all(self.client.clone());
        let identities = api_identities
            .list(&ListParams::default())
            .await
            .map_err(|e| {
                error!("Could not fetch IdentityHoprd: {}", e);
                "Could not fetch IdentityHoprd".to_string()
            })?
            .items;

        let mut state = self.state.write().await;
        state.identity_pool.clear();
        for identity_pool in identity_pools {
            let pool_identities = identities
                .iter()
                .filter(|identity| identity.spec.identity_pool_name == identity_pool.name_any() && identity.metadata.namespace == identity_pool.metadata.namespace)
                .cloned()
                .collect::<Vec<IdentityHoprd>>();
            let locked_pool_identities = pool_identities
                .iter()
                .filter(|identity| identity.status.as_ref().is_some_and(|status| status.hoprd_node_name.is_some()))
                .cloned()
                .collect::<Vec<IdentityHoprd>>();
            if let Some(identity_pool_status) = identity_pool.status.as_ref() {
                if (identity_pool_status.size != pool_identities.len() as i32) || (identity_pool_status.locked != locked_pool_identities.len() as i32) {
                    let mut new_status = identity_pool_status.clone();
                    new_status.size = pool_identities.len() as i32;
                    new_status.locked = locked_pool_identities.len() as i32;
                    new_status.phase = IdentityPoolPhaseEnum::Ready;
                    let identity_pool_name = identity_pool.name_any();
                    let patch = Patch::Merge(json!({"status": new_status}));
                    let identity_pool_namespace = identity_pool.namespace().unwrap_or_default();
                    let api: Api<IdentityPool> = Api::namespaced(self.client.clone(), &identity_pool_namespace);
                    match api.patch_status(&identity_pool_name, &PatchParams::default(), &patch).await {
                        Ok(_identity) => {
                            debug!("Fixed IdentityPool status {}/{}: {:?}", identity_pool_namespace, identity_pool_name, new_status);
                        }
                        Err(error) => {
                            error!("Could not update status on {}/{}: {:?}", identity_pool_namespace, identity_pool_name, error);
                        }
                    }
                }
            }
            state.add_identity_pool(identity_pool);
        }
        debug!("Synchronized IdentityPools in ContextData state");
        Ok(())
    }

    pub async fn sync_identities(&self) -> Result<(), String> {
        let api_identities: Api<IdentityHoprd> = Api::all(self.client.clone());
        let locked_identities = api_identities
            .list(&ListParams::default())
            .await
            .map_err(|e| {
                error!("Could not fetch IdentityHoprd: {}", e);
                "Could not fetch IdentityHoprd".to_string()
            })?
            .iter()
            .filter(|identity| identity.status.as_ref().is_some_and(|status| status.hoprd_node_name.is_some()))
            .cloned()
            .collect::<Vec<IdentityHoprd>>();
        let api_hoprd = Api::<Hoprd>::all(self.client.clone());
        let hoprd_holders: Vec<String> = api_hoprd
            .list(&ListParams::default())
            .await
            .map_err(|e| {
                error!("Could not fetch Hoprd: {}", e);
                "Could not fetch Hoprd".to_string()
            })?
            .items
            .iter()
            .map(|hoprd| format!("{}-{}", hoprd.namespace().unwrap_or_default(), hoprd.name_any()))
            .collect();
        // An identity can also be held by an IdentityClaim, which must not be mistaken for a Hoprd node that no longer exists
        let api_claims = Api::<IdentityClaim>::all(self.client.clone());
        let claim_holders: Vec<String> = api_claims
            .list(&ListParams::default())
            .await
            .map_err(|e| {
                error!("Could not fetch IdentityClaim: {}", e);
                "Could not fetch IdentityClaim".to_string()
            })?
            .items
            .iter()
            .map(|claim| format!("{}-{}{}", claim.namespace().unwrap_or_default(), constants::IDENTITY_CLAIM_HOLDER_PREFIX, claim.name_any()))
            .collect();
        // ... or by a GnosisVPNClient
        let api_clients = Api::<GnosisVPNClient>::all(self.client.clone());
        let client_holders: Vec<String> = api_clients
            .list(&ListParams::default())
            .await
            .map_err(|e| {
                error!("Could not fetch GnosisVPNClient: {}", e);
                "Could not fetch GnosisVPNClient".to_string()
            })?
            .items
            .iter()
            .map(|client| format!("{}-{}{}", client.namespace().unwrap_or_default(), constants::GNOSIS_VPN_CLIENT_HOLDER_PREFIX, client.name_any()))
            .collect();
        let all_holders: Vec<String> = hoprd_holders.into_iter().chain(claim_holders).chain(client_holders).collect();
        // Unlock identities whose holder, a Hoprd node, an IdentityClaim or a GnosisVPNClient, no longer exists
        for identity_hoprd in locked_identities {
            let Some(hoprd_node_name) = identity_hoprd.status.as_ref().and_then(|status| status.hoprd_node_name.as_ref()) else {
                continue;
            };
            let identity_full_name = format!("{}-{}", identity_hoprd.namespace().unwrap_or_default(), hoprd_node_name);
            if !all_holders.contains(&identity_full_name) {
                // Remove hoprd relationship. A failure on one identity must not prevent synchronizing the others
                if let Err(error) = identity_hoprd.unlock(Arc::new(self.clone())).await {
                    error!("Could not synchronize identity {}: {}", identity_full_name, error);
                }
            }
        }
        debug!("Synchronized Identities in ContextData state");
        Ok(())
    }

    /// Applies a phase change to the cached `IdentityPool` and patches its status in the cluster, keeping both in sync.
    ///
    /// Returns `false` when the pool is not in the cache (for example, when it has been already deleted), so callers decide
    /// whether that is relevant. Callers must not hold the state lock, as it is acquired here.
    pub async fn update_pool_status(&self, namespace: &str, identity_pool_name: &str, phase: IdentityPoolPhaseEnum) -> Result<bool, Error> {
        let mut state = self.state.write().await;
        let Some(mut identity_pool_arc) = state.get_identity_pool(&namespace.to_owned(), &identity_pool_name.to_owned()) else {
            return Ok(false);
        };
        let identity_pool = Arc::<IdentityPool>::make_mut(&mut identity_pool_arc);
        identity_pool.update_status(self.client.clone(), phase).await?;
        state.update_identity_pool(identity_pool.to_owned());
        Ok(true)
    }

    pub async fn send_event<T: Resource<Scope = NamespaceResourceScope, DynamicType = ()>, K: ResourceEvent>(&self, resource: &T, event: K, attribute: Option<String>) {
        let recorder = Recorder::new(self.client.clone(), self.state.read().await.reporter.clone());
        if let Err(error) = recorder.publish(&event.to_event(attribute), &resource.object_ref(&())).await {
            warn!("Could not publish event for {}: {}", resource.name_any(), error);
        }
    }
}

#[derive(Debug, Clone)]
pub struct State {
    pub reporter: Reporter,
    pub identity_pool: BTreeMap<String, Arc<IdentityPool>>,
}

impl State {
    pub fn new(identity_pools: Vec<IdentityPool>) -> State {
        State {
            reporter: Reporter::from("hopr-operator-controller"),
            identity_pool: identity_pools
                .into_iter()
                .map(|identity_pool| (format!("{}-{}", identity_pool.namespace().unwrap_or_default(), identity_pool.name_any()), Arc::new(identity_pool)))
                .collect(),
        }
    }

    pub fn add_identity_pool(&mut self, identity_pool: IdentityPool) {
        self.identity_pool
            .insert(format!("{}-{}", identity_pool.namespace().unwrap_or_default(), identity_pool.name_any()), Arc::new(identity_pool));
    }

    pub fn remove_identity_pool(&mut self, namespace: &String, identity_pool_name: &String) {
        self.identity_pool.remove(&format!("{}-{}", namespace, identity_pool_name));
    }

    pub fn get_identity_pool(&self, namespace: &String, identity_pool_name: &String) -> Option<Arc<IdentityPool>> {
        self.identity_pool.get(&format!("{}-{}", namespace, identity_pool_name)).cloned()
    }

    pub fn update_identity_pool(&mut self, identity_pool: IdentityPool) {
        self.remove_identity_pool(&identity_pool.namespace().unwrap_or_default(), &identity_pool.name_any());
        self.add_identity_pool(identity_pool);
    }
}
