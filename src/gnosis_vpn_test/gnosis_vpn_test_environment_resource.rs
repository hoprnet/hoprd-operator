use crate::gnosis_vpn_client::gnosis_vpn_client_resource::{GnosisVPNClient, GnosisVpnClientSpec, GnosisVpnClientVmSpec, IngressPort, TelemetrySpec};
use crate::model::Error;
use kube::CustomResource;
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};

/// Specification (`spec`) of the `GnosisVPNTestEnvironment` resource: the virtual machine that a test runs on, apart from what is tested and the
/// test itself: its size, where it is placed and where its metrics go.
///
/// There are only a few, named after what they are (`europe-vm-large`, `us-vm-small`). A `GnosisVPNTestScenario` assigns one to each of its test
/// cases, and a `GnosisVPNTestRun` cannot change it.
#[derive(CustomResource, Serialize, Deserialize, Debug, PartialEq, Clone, JsonSchema, Default)]
#[kube(
    group = "hoprnet.org",
    version = "v1alpha1",
    kind = "GnosisVPNTestEnvironment",
    plural = "gnosisvpntestenvironments",
    derive = "PartialEq",
    namespaced
)]
#[kube(shortname = "gvpntestenv")]
#[serde(rename_all = "camelCase")]
pub struct GnosisVpnTestEnvironmentSpec {
    /// Size and image of the virtual machine, and where it is placed (`nodeSelector` and `affinity`)
    pub vm: Option<GnosisVpnClientVmSpec>,
    /// Ports of the virtual machine that accept ingress traffic from anywhere
    pub ingress_ports: Option<Vec<IngressPort>>,
    /// Forwards the metrics of every client that runs here to an OTLP collector, see `GnosisVPNClient.spec.telemetry`
    pub telemetry: Option<TelemetrySpec>,
}

impl GnosisVpnTestEnvironmentSpec {
    /// Sets on the spec of a client what an environment decides: the virtual machine, its ports and its telemetry
    pub fn apply_to(&self, client: &mut GnosisVpnClientSpec) {
        client.vm = self.vm.clone();
        client.ingress_ports = self.ingress_ports.clone();
        client.telemetry = self.telemetry.clone();
    }

    /// Checks the fields that the schema of the CRD cannot check. They are those of a client, so they are checked as a client
    pub fn validate(&self) -> Result<(), Error> {
        let mut client = GnosisVpnClientSpec {
            identity_pool_name: "pool".to_owned(),
            identity_name: None,
            version: "snapshot".to_owned(),
            client_memory_max: None,
            vm: None,
            ingress_ports: None,
            test: None,
            env_vars: None,
            telemetry: None,
        };
        self.apply_to(&mut client);
        GnosisVPNClient::new("validation", client).validate()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn an_empty_environment_is_valid_and_sets_nothing() {
        let environment = GnosisVpnTestEnvironmentSpec::default();
        assert!(environment.validate().is_ok());
    }

    #[test]
    fn the_environment_is_validated_as_a_client() {
        let environment = GnosisVpnTestEnvironmentSpec {
            vm: Some(GnosisVpnClientVmSpec {
                memory: Some("lots".to_owned()),
                ..Default::default()
            }),
            ..Default::default()
        };
        assert!(environment.validate().is_err());
        let telemetry = GnosisVpnTestEnvironmentSpec {
            telemetry: Some(TelemetrySpec {
                interval: Some("soon".to_owned()),
                ..TelemetrySpec::default()
            }),
            ..Default::default()
        };
        assert!(telemetry.validate().is_err());
    }

    #[test]
    fn the_environment_sets_the_machine_the_ports_and_the_telemetry_of_a_client() {
        let environment = GnosisVpnTestEnvironmentSpec {
            vm: Some(GnosisVpnClientVmSpec {
                cpu_cores: Some(4),
                ..Default::default()
            }),
            ingress_ports: None,
            telemetry: Some(TelemetrySpec {
                endpoint: Some("http://collector:4318".to_owned()),
                ..TelemetrySpec::default()
            }),
        };
        let mut client = GnosisVpnClientSpec {
            identity_pool_name: "pool".to_owned(),
            identity_name: None,
            version: "1.4.2".to_owned(),
            client_memory_max: Some("2G".to_owned()),
            vm: None,
            ingress_ports: None,
            test: None,
            env_vars: None,
            telemetry: None,
        };
        environment.apply_to(&mut client);
        assert_eq!(client.vm.and_then(|vm| vm.cpu_cores), Some(4));
        assert_eq!(client.telemetry.and_then(|telemetry| telemetry.endpoint).as_deref(), Some("http://collector:4318"));
        assert_eq!(client.client_memory_max.as_deref(), Some("2G"), "what is not the environment's is left alone");
    }
}
