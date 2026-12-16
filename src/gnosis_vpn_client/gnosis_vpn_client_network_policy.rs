use crate::model::Error;
use k8s_openapi::{
    api::networking::v1::{NetworkPolicy, NetworkPolicyIngressRule, NetworkPolicySpec},
    apimachinery::pkg::apis::meta::v1::{LabelSelector, OwnerReference},
};
use kube::{core::ObjectMeta, Api, Client};
use std::collections::BTreeMap;
use tracing::info;

use crate::gnosis_vpn_client::gnosis_vpn_client_resource::IngressPort;
use crate::utils;

/// Builds the NetworkPolicy of the pod of a client. Only the ingress is restricted, the egress is open as the client needs the Internet.
///
/// The only traffic allowed in is the one the VPN needs, on the ports of `spec.ingressPorts` and from any source. The answers to the
/// connections that the client opens are not affected by the policy. With no ports, nothing can connect to the pod.
pub fn build_network_policy(name: &str, namespace: &str, labels: BTreeMap<String, String>, ingress_ports: &[IngressPort], owner_references: Option<Vec<OwnerReference>>) -> NetworkPolicy {
    let ingress = if ingress_ports.is_empty() {
        vec![]
    } else {
        vec![NetworkPolicyIngressRule {
            from: None,
            ports: Some(ingress_ports.iter().map(IngressPort::to_network_policy_port).collect()),
        }]
    };
    NetworkPolicy {
        metadata: ObjectMeta {
            name: Some(name.to_owned()),
            namespace: Some(namespace.to_owned()),
            labels: Some(labels.clone()),
            owner_references,
            ..ObjectMeta::default()
        },
        spec: Some(NetworkPolicySpec {
            pod_selector: Some(LabelSelector {
                match_labels: Some(labels),
                ..LabelSelector::default()
            }),
            policy_types: Some(vec!["Ingress".to_owned()]),
            ingress: Some(ingress),
            ..NetworkPolicySpec::default()
        }),
    }
}

pub async fn create_network_policy(client: &Client, policy: &NetworkPolicy) -> Result<(), Error> {
    let name = policy.metadata.name.clone().unwrap_or_default();
    let namespace = policy.metadata.namespace.clone().unwrap_or_default();
    let api: Api<NetworkPolicy> = Api::namespaced(client.clone(), &namespace);
    utils::apply(&api, &name, policy).await?;
    info!("NetworkPolicy {name} created successfully");
    Ok(())
}

pub async fn delete_network_policy(client: &Client, name: &str, namespace: &str) -> Result<(), Error> {
    let api: Api<NetworkPolicy> = Api::namespaced(client.clone(), namespace);
    utils::delete_and_wait(api, name).await?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use k8s_openapi::apimachinery::pkg::util::intstr::IntOrString;

    fn labels() -> BTreeMap<String, String> {
        BTreeMap::from([("app.kubernetes.io/instance".to_owned(), "client-1".to_owned())])
    }

    #[test]
    fn the_vpn_ports_are_allowed_in_from_anywhere() {
        let ports = vec![
            IngressPort {
                protocol: "UDP".to_owned(),
                port: 51820,
            },
            IngressPort {
                protocol: "TCP".to_owned(),
                port: 9091,
            },
        ];
        let policy = build_network_policy("client-1", "ns", labels(), &ports, None);
        let spec = policy.spec.expect("spec");
        assert_eq!(spec.policy_types, Some(vec!["Ingress".to_owned()]));
        let rule = &spec.ingress.expect("ingress")[0];
        assert!(rule.from.is_none(), "from any source");
        let allowed: Vec<(Option<String>, Option<IntOrString>)> = rule.ports.iter().flatten().map(|p| (p.protocol.clone(), p.port.clone())).collect();
        assert_eq!(
            allowed,
            vec![(Some("UDP".to_owned()), Some(IntOrString::Int(51820))), (Some("TCP".to_owned()), Some(IntOrString::Int(9091)))]
        );
    }

    #[test]
    fn with_no_ports_nothing_is_allowed_in() {
        let policy = build_network_policy("client-1", "ns", labels(), &[], None);
        assert_eq!(policy.spec.expect("spec").ingress, Some(vec![]));
    }

    #[test]
    fn the_policy_selects_the_pod_of_the_client_and_is_owned() {
        let owner = OwnerReference {
            name: "client-1".to_owned(),
            ..OwnerReference::default()
        };
        let policy = build_network_policy("client-1", "ns", labels(), &[], Some(vec![owner]));
        assert_eq!(policy.spec.expect("spec").pod_selector.expect("selector").match_labels, Some(labels()));
        assert_eq!(policy.metadata.owner_references.expect("owner").len(), 1);
    }
}
