use crate::model::Error;
use k8s_openapi::api::core::v1::Pod;
use k8s_openapi::apimachinery::pkg::apis::meta::v1::OwnerReference;
use kube::api::{Api, DeleteParams, DynamicObject, ListParams, Patch, PatchParams};
use kube::core::{ApiResource, GroupVersionKind};
use kube::Client;
use serde_json::{json, Value};
use std::collections::BTreeMap;
use std::time::Duration;
use tracing::info;

/// Seconds to wait for a deleted VirtualMachine to be gone
const DELETE_TIMEOUT_SECONDS: u64 = 120;
/// Key of the cloud-init `Secret` that KubeVirt reads the user-data from
pub const USER_DATA_SECRET_KEY: &str = "userdata";

/// KubeVirt is not a dependency of the operator, so its `VirtualMachine` is handled as a dynamic object
fn api_resource() -> ApiResource {
    ApiResource::from_gvk_with_plural(&GroupVersionKind::gvk("kubevirt.io", "v1", "VirtualMachine"), "virtualmachines")
}

fn api(client: &Client, namespace: &str) -> Api<DynamicObject> {
    Api::namespaced_with(client.clone(), namespace, &api_resource())
}

pub struct VmParams<'a> {
    pub name: &'a str,
    pub namespace: &'a str,
    pub labels: BTreeMap<String, String>,
    pub owner_references: Vec<OwnerReference>,
    /// containerDisk image, an Ubuntu cloud image
    pub image: &'a str,
    pub cpu_cores: u32,
    pub memory: &'a str,
    /// Name of the `Secret` with the cloud-init user-data
    pub user_data_secret: &'a str,
    /// A virtual machine that runs once (a test) is not started again when it stops. The others are always running
    pub run_once: bool,
    /// Labels that a node needs to run the VM. Empty means any node
    pub node_selector: BTreeMap<String, String>,
    /// A Kubernetes `affinity` for the pod of the VM, as the user wrote it
    pub affinity: Option<Value>,
}

/// Builds the `VirtualMachine`.
///
/// - `runStrategy: Always` makes KubeVirt create the VirtualMachineInstance, and recreate it if it stops. `Once` (a test) does not start it again:
///   the guest powers itself off at the end, and its pod is left `Completed`, with its logs.
/// - The root disk is a containerDisk, so it is ephemeral: nothing survives the VM, the identity is injected on every boot.
/// - `logSerialConsole` makes KubeVirt expose the serial console of the guest as the logs of the virt-launcher pod.
pub fn build_virtual_machine(params: &VmParams) -> Value {
    let mut vm = json!({
        "apiVersion": "kubevirt.io/v1",
        "kind": "VirtualMachine",
        "metadata": {
            "name": params.name,
            "namespace": params.namespace,
            "labels": params.labels,
            "ownerReferences": params.owner_references,
        },
        "spec": {
            "runStrategy": if params.run_once { "Once" } else { "Always" },
            "template": {
                "metadata": { "labels": params.labels },
                "spec": {
                    "domain": {
                        "cpu": { "cores": params.cpu_cores },
                        "resources": { "requests": { "memory": params.memory } },
                        "devices": {
                            "logSerialConsole": true,
                            "rng": {},
                            "disks": [
                                { "name": "rootdisk", "disk": { "bus": "virtio" } },
                                { "name": "cloudinit", "disk": { "bus": "virtio" } },
                            ],
                            "interfaces": [{ "name": "default", "masquerade": {} }],
                        },
                    },
                    "networks": [{ "name": "default", "pod": {} }],
                    "terminationGracePeriodSeconds": 30,
                    "volumes": [
                        { "name": "rootdisk", "containerDisk": { "image": params.image } },
                        { "name": "cloudinit", "cloudInitNoCloud": { "secretRef": { "name": params.user_data_secret } } },
                    ],
                },
            },
        },
    });
    // Where the VM may run. Both are left out when they are not set, so KubeVirt keeps its default scheduling
    let pod_spec = &mut vm["spec"]["template"]["spec"];
    if !params.node_selector.is_empty() {
        pod_spec["nodeSelector"] = json!(params.node_selector);
    }
    if let Some(affinity) = &params.affinity {
        pod_spec["affinity"] = affinity.clone();
    }
    vm
}

/// Server-side applies the VirtualMachine, so the creation is idempotent
pub async fn apply_virtual_machine(client: &Client, namespace: &str, name: &str, vm: &Value) -> Result<(), Error> {
    api(client, namespace).patch(name, &PatchParams::apply(crate::utils::FIELD_MANAGER).force(), &Patch::Apply(vm)).await?;
    info!("VirtualMachine {name} applied successfully");
    Ok(())
}

pub async fn get_virtual_machine(client: &Client, namespace: &str, name: &str) -> Result<Option<DynamicObject>, Error> {
    Ok(api(client, namespace).get_opt(name).await?)
}

/// Deletes the VirtualMachine, if it exists, and waits until it is gone, which includes its VirtualMachineInstance
pub async fn delete_virtual_machine(client: &Client, namespace: &str, name: &str) -> Result<(), Error> {
    let vms = api(client, namespace);
    if vms.get_opt(name).await?.is_none() {
        info!("VirtualMachine {name} about to delete not found");
        return Ok(());
    }
    vms.delete(name, &DeleteParams::default()).await?;
    let deadline = tokio::time::Instant::now() + Duration::from_secs(DELETE_TIMEOUT_SECONDS);
    while vms.get_opt(name).await?.is_some() {
        if tokio::time::Instant::now() >= deadline {
            return Err(Error::HoprdStatusError(format!("Timeout waiting for the VirtualMachine {name} to be deleted")));
        }
        tokio::time::sleep(Duration::from_secs(2)).await;
    }
    info!("VirtualMachine {name} successfully deleted");
    Ok(())
}

/// Name of the running virt-launcher pod of the VirtualMachine, if there is one
pub async fn find_launcher_pod(client: &Client, namespace: &str, vm_name: &str) -> Result<Option<String>, Error> {
    let pods: Api<Pod> = Api::namespaced(client.clone(), namespace);
    let selector = format!("kubevirt.io=virt-launcher,vm.kubevirt.io/name={vm_name}");
    let pod = pods
        .list(&ListParams::default().labels(&selector))
        .await?
        .items
        .into_iter()
        .find(|pod| pod.metadata.deletion_timestamp.is_none() && pod.status.as_ref().and_then(|status| status.phase.as_deref()) == Some("Running"));
    Ok(pod.and_then(|pod| pod.metadata.name))
}

/// Whether the virt-launcher pod of the VirtualMachine has ended successfully: the guest was powered off and the pod is `Completed`
pub async fn launcher_pod_completed(client: &Client, namespace: &str, vm_name: &str) -> Result<bool, Error> {
    let pods: Api<Pod> = Api::namespaced(client.clone(), namespace);
    let selector = format!("kubevirt.io=virt-launcher,vm.kubevirt.io/name={vm_name}");
    Ok(pods
        .list(&ListParams::default().labels(&selector))
        .await?
        .items
        .iter()
        .any(|pod| pod.status.as_ref().and_then(|status| status.phase.as_deref()) == Some("Succeeded")))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn params() -> VmParams<'static> {
        VmParams {
            name: "client-1",
            namespace: "ns",
            labels: BTreeMap::from([("app.kubernetes.io/instance".to_owned(), "client-1".to_owned())]),
            owner_references: vec![OwnerReference {
                name: "client-1".to_owned(),
                ..OwnerReference::default()
            }],
            image: "quay.io/containerdisks/ubuntu:24.04",
            cpu_cores: 2,
            memory: "4Gi",
            user_data_secret: "client-1-cloud-init",
            run_once: false,
            node_selector: BTreeMap::new(),
            affinity: None,
        }
    }

    #[test]
    fn the_vm_can_run_on_any_node_unless_it_is_told_where() {
        let vm = build_virtual_machine(&params());
        let pod = &vm["spec"]["template"]["spec"];
        assert!(pod.get("nodeSelector").is_none() && pod.get("affinity").is_none());
    }

    #[test]
    fn the_node_selector_and_the_affinity_go_to_the_pod_of_the_vm() {
        let affinity = json!({ "nodeAffinity": { "requiredDuringSchedulingIgnoredDuringExecution": { "nodeSelectorTerms": [
            { "matchExpressions": [{ "key": "pool", "operator": "In", "values": ["vms", "vms-large"] }] }
        ] } } });
        let vm = build_virtual_machine(&VmParams {
            node_selector: BTreeMap::from([("pool".to_owned(), "vms".to_owned())]),
            affinity: Some(affinity.clone()),
            ..params()
        });
        let pod = &vm["spec"]["template"]["spec"];
        assert_eq!(pod["nodeSelector"]["pool"], "vms");
        assert_eq!(pod["affinity"], affinity);
        assert!(pod["domain"]["cpu"].is_object(), "the rest of the pod stays");
    }

    #[test]
    fn the_vm_is_always_running_and_logs_its_serial_console() {
        let vm = build_virtual_machine(&params());
        assert_eq!(vm["spec"]["runStrategy"], "Always");
        assert_eq!(vm["spec"]["template"]["spec"]["domain"]["devices"]["logSerialConsole"], true);
    }

    #[test]
    fn a_test_runs_once() {
        let vm = build_virtual_machine(&VmParams { run_once: true, ..params() });
        assert_eq!(vm["spec"]["runStrategy"], "Once");
    }

    #[test]
    fn the_root_disk_is_ephemeral_and_the_user_data_comes_from_the_secret() {
        let vm = build_virtual_machine(&params());
        let volumes = &vm["spec"]["template"]["spec"]["volumes"];
        assert_eq!(volumes[0]["containerDisk"]["image"], "quay.io/containerdisks/ubuntu:24.04");
        assert_eq!(volumes[1]["cloudInitNoCloud"]["secretRef"]["name"], "client-1-cloud-init");
        assert!(volumes
            .as_array()
            .is_some_and(|v| v.iter().all(|volume| volume.get("persistentVolumeClaim").is_none() && volume.get("dataVolume").is_none())));
    }

    #[test]
    fn the_size_is_taken_from_the_params_and_the_vm_is_owned() {
        let vm = build_virtual_machine(&params());
        assert_eq!(vm["spec"]["template"]["spec"]["domain"]["cpu"]["cores"], 2);
        assert_eq!(vm["spec"]["template"]["spec"]["domain"]["resources"]["requests"]["memory"], "4Gi");
        assert_eq!(vm["metadata"]["ownerReferences"][0]["name"], "client-1");
    }

    #[test]
    fn the_pod_carries_the_labels_the_network_policy_selects() {
        let vm = build_virtual_machine(&params());
        assert_eq!(vm["spec"]["template"]["metadata"]["labels"]["app.kubernetes.io/instance"], "client-1");
    }
}
