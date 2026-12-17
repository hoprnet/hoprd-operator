use crate::events::{GnosisVpnClientEventEnum, IdentityHoprdEventEnum, IdentityPoolEventEnum};
use crate::gnosis_vpn_client::gnosis_vpn_client_cloud_init::{self, CloudInitParams, TestParams};
use crate::gnosis_vpn_client::gnosis_vpn_client_guest_agent::{self, GuestReadiness};
use crate::gnosis_vpn_client::gnosis_vpn_client_network_policy;
use crate::gnosis_vpn_client::gnosis_vpn_client_vm::{self, VmParams, USER_DATA_SECRET_KEY};
use crate::identity_hoprd::identity_hoprd_resource::{IdentityHoprd, IdentityHoprdPhaseEnum};
use crate::identity_pool::identity_pool_resource::{IdentityPool, IdentityPoolPhaseEnum};
use crate::model::Error;
use crate::utils::{self, ResourceIdentity};
use crate::{constants, context_data::ContextData, resource_generics};
use k8s_openapi::api::core::v1::Secret;
use k8s_openapi::api::networking::v1::NetworkPolicyPort;
use k8s_openapi::apimachinery::pkg::apis::meta::v1::OwnerReference;
use k8s_openapi::apimachinery::pkg::util::intstr::IntOrString;
use k8s_openapi::ByteString;
use kube::core::ObjectMeta;
use kube::{api::ListParams, client::Client, runtime::controller::Action, Api, CustomResource, Resource, ResourceExt};
use rand::distr::Alphanumeric;
use rand::RngExt;
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;
use std::fmt::{Display, Formatter};
use std::sync::Arc;
use std::time::Duration;
use tracing::{error, info, warn};

const DEFAULT_LOG_LEVEL: &str = "info";
const DEFAULT_CPU_CORES: u32 = 2;
const DEFAULT_MEMORY: &str = "4Gi";

/// Specification (`spec`) of the `GnosisVPNClient` resource: a virtual machine, run by KubeVirt, that has the Gnosis VPN client
/// installed and running with an identity locked from an `IdentityPool`.
#[derive(CustomResource, Serialize, Deserialize, Debug, PartialEq, Clone, JsonSchema, Default)]
#[kube(group = "hoprnet.org", version = "v1alpha1", kind = "GnosisVPNClient", plural = "gnosisvpnclients", derive = "PartialEq", namespaced)]
#[kube(status = "GnosisVpnClientStatus", shortname = "gvpnclient")]
#[serde(rename_all = "camelCase")]
pub struct GnosisVpnClientSpec {
    /// Name of the `IdentityPool`, in the same namespace, the identity is locked from. It also sets the network of the client
    pub identity_pool_name: String,
    /// Name of the `IdentityHoprd` of the pool that the client runs with. The client picks and locks a Ready identity of the pool when it is not set
    pub identity_name: Option<String>,
    /// Version of the Gnosis VPN client package: `snapshot`, `experimental` or a release such as `1.3.0`
    pub version: String,
    /// URL of blokli (`GNOSISVPN_HOPR_BLOKLI_URL`). The default of the operator configuration is used when it is not set
    pub blokli_url: Option<String>,
    /// `RUST_LOG` of the client. Defaults to `info`
    pub log_level: Option<String>,
    /// Memory limit (systemd `MemoryMax`) of the Gnosis VPN client service inside the guest, not the size of the VM (see `vm.memory`), e.g. `2G`. No limit when it is not set
    pub client_memory_max: Option<String>,
    /// Size and image of the virtual machine
    pub vm: Option<GnosisVpnClientVmSpec>,
    /// Ports that accept ingress traffic from anywhere, which the VPN traffic needs. Nothing can connect to the VM when it is not set
    pub ingress_ports: Option<Vec<IngressPort>>,
    /// Test that the VM clones at boot and runs when the operator starts it
    pub test: Option<GnosisVpnClientTestSpec>,
}

#[derive(Serialize, Deserialize, Debug, PartialEq, Clone, JsonSchema, Default)]
#[serde(rename_all = "camelCase")]
pub struct GnosisVpnClientTestSpec {
    /// https URL of the git repository
    pub repository: String,
    /// Branch, tag or commit
    #[serde(rename = "ref")]
    pub git_ref: String,
    /// The command and its first arguments, such as `["nix", "develop", "-c", "just"]`. The first element is an executable of the repository
    /// (a path with a `/`) or a command of the guest, such as `nix`. `args` are added after it
    pub command: Vec<String>,
    pub args: Option<Vec<String>>,
    /// Time limit of the command. Defaults to 3600
    pub timeout_seconds: Option<u64>,
    /// Seconds to wait after the installation, before the test starts. Defaults to 0
    pub warmup_seconds: Option<u32>,
    /// Extra variables of the command
    pub env: Option<BTreeMap<String, String>>,
    /// What happens to the virtual machine when the test has ended: it is powered off (the pod of the VM is then `Completed`, so its logs can be read, and
    /// the client moves to the phase `Stopped`), or it keeps running so a developer can still send commands to the guest. Defaults to `Never`
    pub keep_running: Option<KeepRunning>,
}

/// When the virtual machine of a test keeps running after the test has ended
#[derive(Serialize, Deserialize, Debug, PartialEq, Clone, Copy, JsonSchema, Default)]
pub enum KeepRunning {
    /// Always powered off
    #[default]
    Never,
    /// Kept when the test has failed, powered off when it has succeeded
    OnFailure,
    /// Always kept
    Always,
}

impl KeepRunning {
    /// Whether the virtual machine stays up after a test that `failed` or not
    pub fn keeps(self, failed: bool) -> bool {
        match self {
            Self::Never => false,
            Self::OnFailure => failed,
            Self::Always => true,
        }
    }
}

#[derive(Serialize, Deserialize, Debug, PartialEq, Clone, JsonSchema, Default)]
#[serde(rename_all = "camelCase")]
pub struct GnosisVpnClientVmSpec {
    /// Virtual CPU cores. Defaults to 2
    pub cpu_cores: Option<u32>,
    /// Memory of the guest, as `<number>Mi` or `<number>Gi`. Defaults to `4Gi`
    pub memory: Option<String>,
    /// containerDisk image of the guest, an Ubuntu cloud image. The default of the operator configuration is used when it is not set
    pub image: Option<String>,
}

#[derive(Serialize, Deserialize, Debug, PartialEq, Clone, JsonSchema)]
#[serde(rename_all = "camelCase")]
pub struct IngressPort {
    /// `TCP` or `UDP`
    pub protocol: String,
    pub port: u16,
}

impl IngressPort {
    pub fn to_network_policy_port(&self) -> NetworkPolicyPort {
        NetworkPolicyPort {
            protocol: Some(self.protocol.to_owned()),
            port: Some(IntOrString::Int(self.port.into())),
            end_port: None,
        }
    }
}

/// The status object of `GnosisVPNClient`
#[derive(Serialize, Deserialize, Debug, PartialEq, Clone, JsonSchema)]
#[serde(rename_all = "camelCase")]
pub struct GnosisVpnClientStatus {
    pub phase: GnosisVpnClientPhaseEnum,
    pub observed_generation: i64,
    /// Why the client is not ready, or why it has failed
    pub message: Option<String>,
    /// Identity that the client holds. Set when the client picked it, and kept by the status updates (merge patch)
    #[serde(skip_serializing_if = "Option::is_none")]
    pub identity_name: Option<String>,
}

impl Default for GnosisVpnClientStatus {
    fn default() -> Self {
        Self {
            phase: GnosisVpnClientPhaseEnum::Initializing,
            observed_generation: 0,
            message: None,
            identity_name: None,
        }
    }
}

#[derive(Serialize, Deserialize, Debug, PartialEq, Clone, JsonSchema, Copy)]
pub enum GnosisVpnClientPhaseEnum {
    /// The identity is being locked and the resources of the client are being created
    Initializing,
    /// The virtual machine exists and the client package is being installed
    Installing,
    /// The client is running and reports exit nodes
    Ready,
    /// The virtual machine was powered off after its test. The pod is `Completed` and keeps its logs, and the identity is released
    Stopped,
    /// The client could not be created, the installation failed or it did not get ready in time
    Failed,
    /// The client is being deleted
    Deleting,
}

impl Display for GnosisVpnClientPhaseEnum {
    fn fmt(&self, f: &mut Formatter) -> std::fmt::Result {
        match self {
            GnosisVpnClientPhaseEnum::Initializing => write!(f, "Initializing"),
            GnosisVpnClientPhaseEnum::Installing => write!(f, "Installing"),
            GnosisVpnClientPhaseEnum::Ready => write!(f, "Ready"),
            GnosisVpnClientPhaseEnum::Stopped => write!(f, "Stopped"),
            GnosisVpnClientPhaseEnum::Failed => write!(f, "Failed"),
            GnosisVpnClientPhaseEnum::Deleting => write!(f, "Deleting"),
        }
    }
}

impl Default for GnosisVPNClient {
    fn default() -> Self {
        Self {
            metadata: ObjectMeta::default(),
            spec: GnosisVpnClientSpec::default(),
            status: Some(GnosisVpnClientStatus::default()),
        }
    }
}

/// Name of the `Secret` with the cloud-init user-data of a client
/// Key of the password in the `Secret` of the console
const CONSOLE_PASSWORD_KEY: &str = "password";

/// `Secret` with the password of the guest user, when the machine is kept running after its test
pub fn console_secret_name(name: &str) -> String {
    format!("{name}-console")
}

pub fn user_data_secret_name(name: &str) -> String {
    format!("{name}-cloud-init")
}

impl GnosisVPNClient {
    /// Name stored in `IdentityHoprd.status.hoprdNodeName` while the identity is held by this client.
    /// The prefix contains a `/`, which a Hoprd node name can never have, so it cannot collide with a node.
    pub fn holder_name(&self) -> String {
        format!("{}{}", constants::GNOSIS_VPN_CLIENT_HOLDER_PREFIX, self.name_any())
    }

    /// Identity that is asked for in the spec, or the one that the client picked before
    pub fn identity_name(&self) -> Option<String> {
        self.spec.identity_name.clone().or_else(|| self.status.as_ref().and_then(|status| status.identity_name.clone()))
    }

    fn identity_label(&self) -> String {
        self.identity_name().unwrap_or_else(|| format!("of pool {}", self.spec.identity_pool_name))
    }

    /// Checks the fields that cannot be checked by the schema of the CRD. The values that go to the guest are validated when the user-data is built
    pub fn validate(&self) -> Result<(), Error> {
        let vm = self.spec.vm.clone().unwrap_or_default();
        if vm.cpu_cores == Some(0) {
            return Err(Error::UserInputError("spec.vm.cpuCores must be greater than 0".to_owned()));
        }
        if let Some(memory) = vm.memory {
            let digits = memory.strip_suffix("Mi").or_else(|| memory.strip_suffix("Gi")).unwrap_or("");
            if digits.is_empty() || !digits.chars().all(|c| c.is_ascii_digit()) {
                return Err(Error::UserInputError(format!("Invalid spec.vm.memory '{memory}': use <number>Mi or <number>Gi")));
            }
        }
        for port in self.spec.ingress_ports.iter().flatten() {
            if !["TCP", "UDP"].contains(&port.protocol.as_str()) || port.port == 0 {
                return Err(Error::UserInputError(format!(
                    "Invalid spec.ingressPorts entry {}/{}: the protocol is TCP or UDP and the port is not 0",
                    port.protocol, port.port
                )));
            }
        }
        Ok(())
    }

    fn pod_labels(&self, identity_pool: &IdentityPool) -> BTreeMap<String, String> {
        let mut labels = utils::common_lables(identity_pool.name_any(), Some(self.name_any()), Some(constants::GNOSIS_VPN_CLIENT_COMPONENT.to_owned()));
        labels.insert(constants::LABEL_KUBERNETES_IDENTITY_POOL.to_owned(), identity_pool.name_any());
        labels.insert(constants::LABEL_NODE_NETWORK.to_owned(), identity_pool.spec.network.clone());
        labels
    }

    fn owner_references(&self) -> Result<Vec<OwnerReference>, Error> {
        Ok(vec![self
            .controller_owner_ref(&())
            .ok_or_else(|| Error::UserInputError("The GnosisVPNClient resource has no uid".to_owned()))?])
    }

    /// Creates the resources of the client: the Secret with the user-data, the NetworkPolicy and the VirtualMachine.
    /// They are all applied, so it can be repeated until it converges
    async fn deploy(&self, context_data: &Arc<ContextData>, identity: &IdentityHoprd) -> Result<(), Error> {
        let client = context_data.client.clone();
        let namespace = self.require_namespace()?;
        let name = self.name_any();
        let owner_references = self.owner_references()?;
        let identity_pool = identity.get_identity_pool(client.clone()).await?;
        let password = identity_pool.read_password(client.clone()).await?;
        let defaults = &context_data.config.gnosis_vpn_client;
        let vm_spec = self.spec.vm.clone().unwrap_or_default();

        let test = self.spec.test.clone();
        let test_env: Vec<(String, String)> = test
            .as_ref()
            .and_then(|test| test.env.as_ref())
            .map(|env| env.iter().map(|(key, value)| (key.clone(), value.clone())).collect())
            .unwrap_or_default();
        let console_password = self.ensure_console_password(&client, &namespace, &owner_references).await?;
        let user_data = gnosis_vpn_client_cloud_init::build_user_data(&CloudInitParams {
            network: &identity_pool.spec.network,
            version: &self.spec.version,
            blokli_url: self.spec.blokli_url.as_deref().or(defaults.blokli_url.as_deref()).filter(|url| !url.is_empty()),
            log_level: self.spec.log_level.as_deref().unwrap_or(DEFAULT_LOG_LEVEL),
            client_memory_max: self.spec.client_memory_max.as_deref(),
            identity_file: &identity.spec.identity_file,
            identity_password: &password,
            console_password: console_password.as_deref(),
            test: test.as_ref().map(|test| TestParams {
                repository: &test.repository,
                git_ref: &test.git_ref,
                command: &test.command,
                args: test.args.as_deref().unwrap_or_default(),
                timeout_seconds: test.timeout_seconds.unwrap_or(3600),
                warmup_seconds: test.warmup_seconds.unwrap_or(0),
                env: &test_env,
            }),
        })?;
        let labels = self.pod_labels(&identity_pool);

        let secret_name = user_data_secret_name(&name);
        let secret = Secret {
            metadata: ObjectMeta {
                name: Some(secret_name.clone()),
                namespace: Some(namespace.clone()),
                labels: Some(labels.clone()),
                owner_references: Some(owner_references.clone()),
                ..ObjectMeta::default()
            },
            type_: Some("Opaque".to_owned()),
            data: Some(BTreeMap::from([(USER_DATA_SECRET_KEY.to_owned(), ByteString(user_data.into_bytes()))])),
            ..Secret::default()
        };
        let secret_api: Api<Secret> = Api::namespaced(client.clone(), &namespace);
        utils::apply(&secret_api, &secret_name, &secret).await?;

        let ingress_ports = self.spec.ingress_ports.clone().unwrap_or_default();
        let policy = gnosis_vpn_client_network_policy::build_network_policy(&name, &namespace, labels.clone(), &ingress_ports, Some(owner_references.clone()));
        gnosis_vpn_client_network_policy::create_network_policy(&client, &policy).await?;

        let image = vm_spec.image.unwrap_or_else(|| defaults.image.clone());
        let memory = vm_spec.memory.unwrap_or_else(|| DEFAULT_MEMORY.to_owned());
        let vm = gnosis_vpn_client_vm::build_virtual_machine(&VmParams {
            name: &name,
            namespace: &namespace,
            labels,
            owner_references,
            image: &image,
            cpu_cores: vm_spec.cpu_cores.unwrap_or(DEFAULT_CPU_CORES),
            memory: &memory,
            user_data_secret: &secret_name,
            // A test runs once: its virtual machine is not started again when it powers off or crashes
            run_once: self.spec.test.is_some(),
        });
        gnosis_vpn_client_vm::apply_virtual_machine(&client, &namespace, &name, &vm).await
    }

    /// The password to log in on the serial console of a virtual machine that is kept running after its test (`virtctl console`), kept in the
    /// `Secret` `<name>-console`. A new random one is made the first time, and it survives a recreation of the machine. `None` when the test does not keep the machine
    async fn ensure_console_password(&self, client: &Client, namespace: &str, owner_references: &[OwnerReference]) -> Result<Option<String>, Error> {
        let keeps = self.spec.test.as_ref().and_then(|test| test.keep_running).unwrap_or_default() != KeepRunning::Never;
        if !keeps {
            return Ok(None);
        }
        let name = console_secret_name(&self.name_any());
        let api: Api<Secret> = Api::namespaced(client.clone(), namespace);
        if let Some(password) = api
            .get_opt(&name)
            .await?
            .and_then(|secret| secret.data)
            .and_then(|data| data.get(CONSOLE_PASSWORD_KEY).map(|value| String::from_utf8_lossy(&value.0).into_owned()))
            .filter(|password| !password.is_empty())
        {
            return Ok(Some(password));
        }
        let password: String = rand::rng().sample_iter(&Alphanumeric).take(20).map(char::from).collect();
        let secret = Secret {
            metadata: ObjectMeta {
                name: Some(name.clone()),
                namespace: Some(namespace.to_owned()),
                owner_references: Some(owner_references.to_vec()),
                ..ObjectMeta::default()
            },
            type_: Some("Opaque".to_owned()),
            string_data: Some(BTreeMap::from([
                ("user".to_owned(), constants::GNOSIS_VPN_GUEST_USER.to_owned()),
                (CONSOLE_PASSWORD_KEY.to_owned(), password.clone()),
            ])),
            ..Secret::default()
        };
        utils::apply(&api, &name, &secret).await?;
        Ok(Some(password))
    }

    /// Creates the client: locks the identity and creates its resources
    pub async fn create(&self, context_data: Arc<ContextData>) -> Result<Action, Error> {
        let client = context_data.client.clone();
        let namespace = self.require_namespace()?;
        let name = self.name_any();
        context_data.send_event(self, GnosisVpnClientEventEnum::Initializing, None).await;
        self.update_status(client.clone(), GnosisVpnClientPhaseEnum::Initializing, None).await?;
        info!("Starting to create GnosisVPNClient {name} in namespace {namespace}");
        if let Err(error) = self.validate() {
            self.fail(&context_data, error.to_string()).await?;
            return Ok(Action::requeue(Duration::from_secs(constants::RECONCILE_LONG_FREQUENCY)));
        }
        let Some(identity) = self.lock_identity(context_data.clone()).await? else {
            context_data
                .send_event(self, GnosisVpnClientEventEnum::Failed, Some(format!("The identity {} cannot be locked yet", self.identity_label())))
                .await;
            return Ok(Action::requeue(Duration::from_secs(constants::RECONCILE_LONG_FREQUENCY)));
        };
        resource_generics::add_finalizer(client.clone(), self).await;
        self.deploy_and_install(&context_data, &identity).await?;
        info!("GnosisVPNClient {name} in namespace {namespace} has been created and is installing the client");
        Ok(Action::requeue(Duration::from_secs(constants::RECONCILE_SHORT_FREQUENCY)))
    }

    async fn deploy_and_install(&self, context_data: &Arc<ContextData>, identity: &IdentityHoprd) -> Result<(), Error> {
        if let Err(error) = self.deploy(context_data, identity).await {
            return match error {
                // A wrong value in the spec or a missing identity password cannot be fixed by retrying
                Error::UserInputError(_) | Error::IdentityIssue(_) => self.fail(context_data, error.to_string()).await,
                other => Err(other),
            };
        }
        context_data.send_event(self, GnosisVpnClientEventEnum::Installing, None).await;
        self.update_status(context_data.client.clone(), GnosisVpnClientPhaseEnum::Installing, None).await
    }

    /// Retries the creation of the resources of a client that was interrupted before the installation started
    pub async fn deploy_pending(&self, context_data: Arc<ContextData>) -> Result<Action, Error> {
        match self.get_identity(context_data.client.clone()).await? {
            Some(identity) => self.deploy_and_install(&context_data, &identity).await?,
            None => self.fail(&context_data, format!("The identity {} does not exist", self.identity_label())).await?,
        }
        Ok(Action::requeue(Duration::from_secs(constants::RECONCILE_SHORT_FREQUENCY)))
    }

    /// The configuration is baked in the user-data of the guest, so a change recreates the virtual machine
    pub async fn modify(&self, context_data: Arc<ContextData>) -> Result<Action, Error> {
        let client = context_data.client.clone();
        let name = self.name_any();
        context_data.send_event(self, GnosisVpnClientEventEnum::Modified, None).await;
        if let Err(error) = self.validate() {
            self.fail(&context_data, error.to_string()).await?;
            return Ok(Action::requeue(Duration::from_secs(constants::RECONCILE_LONG_FREQUENCY)));
        }
        // The identity may have been changed, so the one held is released and the new one is locked
        let Some(identity) = self.lock_identity(context_data.clone()).await? else {
            self.fail(&context_data, format!("The identity {} cannot be locked", self.identity_label())).await?;
            return Ok(Action::requeue(Duration::from_secs(constants::RECONCILE_LONG_FREQUENCY)));
        };
        self.unlock_held_identities(&context_data, Some(&identity.name_any())).await?;
        gnosis_vpn_client_vm::delete_virtual_machine(&client, &self.require_namespace()?, &name).await?;
        self.deploy_and_install(&context_data, &identity).await?;
        info!("GnosisVPNClient {name} has been modified and its virtual machine recreated");
        Ok(Action::requeue(Duration::from_secs(constants::RECONCILE_SHORT_FREQUENCY)))
    }

    /// Recreates the virtual machine when it has been manually deleted
    pub async fn recreate_vm(&self, context_data: Arc<ContextData>) -> Result<Action, Error> {
        warn!("VirtualMachine of GnosisVPNClient {} was not found, recreating it", self.name_any());
        self.deploy_pending(context_data).await
    }

    /// Checks if the guest has finished the installation and the client reports exit nodes
    pub async fn check_ready(&self, context_data: Arc<ContextData>) -> Result<Action, Error> {
        let client = context_data.client.clone();
        let namespace = self.require_namespace()?;
        let name = self.name_any();
        let requeue = Ok(Action::requeue(Duration::from_secs(constants::RECONCILE_SHORT_FREQUENCY)));
        let Some(vm) = gnosis_vpn_client_vm::get_virtual_machine(&client, &namespace, &name).await? else {
            return requeue;
        };
        let elapsed = vm
            .metadata
            .creation_timestamp
            .map(|created| k8s_openapi::jiff::Timestamp::now().as_second() - created.0.as_second())
            .unwrap_or(0);
        let readiness = match gnosis_vpn_client_vm::find_launcher_pod(&client, &namespace, &name).await? {
            Some(pod_name) => gnosis_vpn_client_guest_agent::check_ready(&client, &namespace, &pod_name, &name).await,
            None => GuestReadiness::NotReady("the virt-launcher pod is not running yet".to_owned()),
        };
        match readiness {
            GuestReadiness::Ready => {
                info!("GnosisVPNClient {name} in namespace {namespace} is ready");
                context_data.send_event(self, GnosisVpnClientEventEnum::Ready, None).await;
                self.update_status(client, GnosisVpnClientPhaseEnum::Ready, None).await?;
            }
            GuestReadiness::InstallFailed => {
                self.fail(&context_data, "The installation of the client failed in the guest, check the logs of the virt-launcher pod".to_owned())
                    .await?;
            }
            GuestReadiness::NotReady(reason) if elapsed > constants::GNOSIS_VPN_INSTALL_TIMEOUT_SECONDS => {
                self.fail(
                    &context_data,
                    format!("The client is not ready after {} minutes: {reason}", constants::GNOSIS_VPN_INSTALL_TIMEOUT_SECONDS / 60),
                )
                .await?;
            }
            GuestReadiness::NotReady(reason) => {
                // Only patched when it changes, as every status patch triggers a new reconciliation
                if self.status.as_ref().and_then(|status| status.message.as_deref()) != Some(reason.as_str()) {
                    self.update_status(client, GnosisVpnClientPhaseEnum::Installing, Some(reason)).await?;
                }
            }
        }
        requeue
    }

    /// The guest was powered off at the end of its test: the identity is released, and the virtual machine and its pod stay, so the logs can be read
    pub async fn stop(&self, context_data: Arc<ContextData>) -> Result<Action, Error> {
        let name = self.name_any();
        self.unlock_held_identities(&context_data, None).await?;
        context_data.send_event(self, GnosisVpnClientEventEnum::Stopped, None).await;
        self.update_status(context_data.client.clone(), GnosisVpnClientPhaseEnum::Stopped, None).await?;
        info!("GnosisVPNClient {name} stopped: its virtual machine was powered off and its identity is released");
        Ok(Action::requeue(Duration::from_secs(constants::RECONCILE_SHORT_FREQUENCY)))
    }

    /// Deletes all the resources of the client and unlocks its identity
    pub async fn delete(&self, context_data: Arc<ContextData>) -> Result<Action, Error> {
        let client = context_data.client.clone();
        let namespace = self.require_namespace()?;
        let name = self.name_any();
        // A previous attempt may have been interrupted leaving the phase in Deleting. All the steps are idempotent, so the deletion is resumed
        if self.status.as_ref().is_none_or(|status| status.phase != GnosisVpnClientPhaseEnum::Deleting) {
            self.update_status(client.clone(), GnosisVpnClientPhaseEnum::Deleting, None).await?;
            context_data.send_event(self, GnosisVpnClientEventEnum::Deleting, None).await;
        }
        info!("Starting to delete GnosisVPNClient {name} from namespace {namespace}");
        gnosis_vpn_client_vm::delete_virtual_machine(&client, &namespace, &name).await?;
        gnosis_vpn_client_network_policy::delete_network_policy(&client, &name, &namespace).await?;
        let secret_api: Api<Secret> = Api::namespaced(client.clone(), &namespace);
        utils::delete_and_wait(secret_api.clone(), &user_data_secret_name(&name)).await?;
        utils::delete_and_wait(secret_api, &console_secret_name(&name)).await?;
        self.unlock_held_identities(&context_data, None).await?;
        context_data.send_event(self, GnosisVpnClientEventEnum::Deleted, None).await;
        resource_generics::delete_finalizer(client, self).await?;
        info!("GnosisVPNClient {name} in namespace {namespace} has been successfully deleted");
        Ok(Action::await_change())
    }

    /// Locks the identity of the spec for this client. The pool lock is shared with the Hoprd nodes and the IdentityClaims, so an identity is never handed out twice
    async fn lock_identity(&self, context_data: Arc<ContextData>) -> Result<Option<IdentityHoprd>, Error> {
        let holder = self.holder_name();
        let namespace = self.require_namespace()?;
        let identity_pool_name = self.spec.identity_pool_name.to_owned();
        let identity_created: Option<IdentityHoprd>;
        {
            let mut context_state = context_data.state.write().await;
            let Some(mut identity_pool_arc) = context_state.get_identity_pool(&namespace, &identity_pool_name) else {
                warn!("Identity pool {identity_pool_name} not exists yet in namespace {namespace}");
                return Ok(None);
            };
            let identity_pool: &mut IdentityPool = Arc::<IdentityPool>::make_mut(&mut identity_pool_arc);
            let candidate = match self.spec.identity_name.clone() {
                Some(identity_name) => identity_pool.get_ready_identity(context_data.client.clone(), identity_name, &holder).await?,
                None => identity_pool.get_any_ready_identity(context_data.client.clone(), &holder).await?,
            };
            if let Some(identity) = candidate {
                let already_locked = identity.status.as_ref().is_some_and(|status| status.phase == IdentityHoprdPhaseEnum::InUse);
                if !already_locked {
                    identity.update_phase(context_data.client.clone(), IdentityHoprdPhaseEnum::InUse, Some(holder.clone())).await?;
                    identity_pool.update_status(context_data.client.clone(), IdentityPoolPhaseEnum::Locked).await?;
                    context_state.update_identity_pool(identity_pool.to_owned());
                }
                identity_created = Some(identity.clone());
            } else {
                warn!("Could not lock the identity for GnosisVPNClient {}", self.name_any());
                identity_created = None;
            }
        }
        if let Some(identity) = identity_created.as_ref() {
            if self.spec.identity_name.is_none() {
                let api: Api<GnosisVPNClient> = Api::namespaced(context_data.client.clone(), &namespace);
                utils::patch_status(&api, &self.require_name()?, &serde_json::json!({ "identityName": identity.name_any() })).await?;
            }
            let identity_pool = identity.get_identity_pool(context_data.client.clone()).await?;
            context_data.send_event(&identity_pool, IdentityPoolEventEnum::Locked, Some(holder.clone())).await;
            context_data.send_event(identity, IdentityHoprdEventEnum::InUse, Some(holder)).await;
        }
        Ok(identity_created)
    }

    /// Unlocks the identities held by this client, except the one named in `keep`. Looked up by holder, so a lock that
    /// does not match the spec any more (e.g. the identity was changed) is released too
    async fn unlock_held_identities(&self, context_data: &Arc<ContextData>, keep: Option<&str>) -> Result<(), Error> {
        let holder = self.holder_name();
        let identity_api: Api<IdentityHoprd> = Api::namespaced(context_data.client.clone(), &self.require_namespace()?);
        let mut held_any = false;
        for identity in identity_api.list(&ListParams::default()).await? {
            let held = identity
                .status
                .as_ref()
                .is_some_and(|status| status.phase == IdentityHoprdPhaseEnum::InUse && status.hoprd_node_name.as_deref() == Some(holder.as_str()));
            if held {
                held_any = true;
                if keep != Some(identity.name_any().as_str()) {
                    identity.unlock(context_data.clone()).await?;
                }
            }
        }
        if !held_any && keep.is_none() {
            warn!("GnosisVPNClient {} does not have a locked identity", self.name_any());
        }
        Ok(())
    }

    async fn get_identity(&self, client: Client) -> Result<Option<IdentityHoprd>, Error> {
        let api: Api<IdentityHoprd> = Api::namespaced(client, &self.require_namespace()?);
        if let Some(identity_name) = self.identity_name() {
            return Ok(api.get_opt(&identity_name).await?);
        }
        // Not recorded yet: the identity held by this client, if the lock was made before the status was written
        let holder = self.holder_name();
        let identities = api.list(&ListParams::default()).await?;
        Ok(identities
            .into_iter()
            .find(|identity| identity.status.as_ref().is_some_and(|status| status.hoprd_node_name.as_deref() == Some(holder.as_str()))))
    }

    async fn fail(&self, context_data: &Arc<ContextData>, message: String) -> Result<(), Error> {
        error!("GnosisVPNClient {} failed: {message}", self.name_any());
        context_data.send_event(self, GnosisVpnClientEventEnum::Failed, Some(message.clone())).await;
        self.update_status(context_data.client.clone(), GnosisVpnClientPhaseEnum::Failed, Some(message)).await
    }

    pub async fn update_status(&self, client: Client, phase: GnosisVpnClientPhaseEnum, message: Option<String>) -> Result<(), Error> {
        let api: Api<GnosisVPNClient> = Api::namespaced(client, &self.require_namespace()?);
        let status = GnosisVpnClientStatus {
            phase,
            observed_generation: self.metadata.generation.unwrap_or(0),
            message,
            identity_name: None,
        };
        utils::patch_status(&api, &self.require_name()?, &status).await?;
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn client() -> GnosisVPNClient {
        let mut client = GnosisVPNClient::default();
        client.metadata.name = Some("client-1".to_owned());
        client
    }

    #[test]
    fn the_holder_cannot_collide_with_a_node_or_a_claim() {
        let holder = client().holder_name();
        assert_eq!(holder, "gvpn-client/client-1");
        assert!(holder.contains('/'));
        assert!(!holder.starts_with(constants::IDENTITY_CLAIM_HOLDER_PREFIX));
    }

    #[test]
    fn phase_is_displayed_by_name() {
        assert_eq!(GnosisVpnClientPhaseEnum::Installing.to_string(), "Installing");
        assert_eq!(GnosisVpnClientPhaseEnum::Ready.to_string(), "Ready");
    }

    #[test]
    fn the_secret_is_named_after_the_client() {
        assert_eq!(user_data_secret_name("client-1"), "client-1-cloud-init");
    }

    #[test]
    fn an_empty_vm_spec_is_valid() {
        assert!(client().validate().is_ok());
    }

    #[test]
    fn the_size_of_the_vm_is_validated() {
        let mut c = client();
        c.spec.vm = Some(GnosisVpnClientVmSpec {
            cpu_cores: Some(0),
            ..GnosisVpnClientVmSpec::default()
        });
        assert!(c.validate().is_err());
        for memory in ["4Gi", "512Mi"] {
            c.spec.vm = Some(GnosisVpnClientVmSpec {
                memory: Some(memory.to_owned()),
                ..GnosisVpnClientVmSpec::default()
            });
            assert!(c.validate().is_ok(), "{memory}");
        }
        for memory in ["4G", "Gi", "-1Gi", "4 Gi", ""] {
            c.spec.vm = Some(GnosisVpnClientVmSpec {
                memory: Some(memory.to_owned()),
                ..GnosisVpnClientVmSpec::default()
            });
            assert!(c.validate().is_err(), "{memory}");
        }
    }

    #[test]
    fn the_ingress_ports_are_validated() {
        let mut c = client();
        c.spec.ingress_ports = Some(vec![IngressPort {
            protocol: "UDP".to_owned(),
            port: 51820,
        }]);
        assert!(c.validate().is_ok());
        c.spec.ingress_ports = Some(vec![IngressPort { protocol: "ICMP".to_owned(), port: 1 }]);
        assert!(c.validate().is_err());
        c.spec.ingress_ports = Some(vec![IngressPort { protocol: "TCP".to_owned(), port: 0 }]);
        assert!(c.validate().is_err());
    }

    #[test]
    fn the_identity_is_the_one_of_the_spec_or_else_the_one_picked() {
        let mut client = client();
        assert_eq!(client.identity_name(), None);
        client.status = Some(GnosisVpnClientStatus {
            identity_name: Some("pool-2".to_owned()),
            ..GnosisVpnClientStatus::default()
        });
        assert_eq!(client.identity_name().as_deref(), Some("pool-2"));
        client.spec.identity_name = Some("pool-5".to_owned());
        assert_eq!(client.identity_name().as_deref(), Some("pool-5"));
    }

    #[test]
    fn a_status_update_does_not_clear_the_picked_identity() {
        let json = serde_json::to_value(GnosisVpnClientStatus::default()).unwrap_or_default();
        assert!(json.get("identityName").is_none());
    }
}
