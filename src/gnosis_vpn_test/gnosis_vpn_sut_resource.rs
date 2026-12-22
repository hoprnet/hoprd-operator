use crate::gnosis_vpn_client::gnosis_vpn_client_cloud_init::validate_param;
use crate::gnosis_vpn_client::gnosis_vpn_client_resource::{GnosisVPNClient, GnosisVpnClientSpec};
use crate::model::Error;
use kube::CustomResource;
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;

/// Specification (`spec`) of the `GnosisVPNSUT` resource: the software under test, that is, the Gnosis VPN client that a test checks: its version, its
/// configuration, and the identity pool that gives it a node and the network it runs on.
///
/// A `GnosisVPNTestScenario` names a default one, and a `GnosisVPNTestRun` can name another or replace its version and environment variables.
#[derive(CustomResource, Serialize, Deserialize, Debug, PartialEq, Clone, JsonSchema)]
#[kube(group = "hoprnet.org", version = "v1alpha1", kind = "GnosisVPNSUT", plural = "gnosisvpnsuts", derive = "PartialEq", namespaced)]
#[kube(shortname = "gvpnsut")]
#[serde(rename_all = "camelCase")]
pub struct GnosisVpnSutSpec {
    /// Name of the `IdentityPool`, in the same namespace, the identities are taken from. It also sets the network of the clients
    pub identity_pool_name: String,
    /// Version of the Gnosis VPN client package: `snapshot`, `experimental`, a release such as `1.3.0` or a build such as `1.5.1+commit.a7b7984`
    pub version: String,
    /// Memory limit of the Gnosis VPN client service inside the guest, e.g. `2G`. No limit when it is not set
    pub client_memory_max: Option<String>,
    /// Environment variables of the Gnosis VPN client service, such as `RUST_LOG`
    pub env_vars: Option<BTreeMap<String, String>>,
}

impl GnosisVpnSutSpec {
    /// Sets on the spec of a client what the SUT decides. The identity is picked by the client, and the virtual machine is the environment's
    pub fn apply_to(&self, client: &mut GnosisVpnClientSpec) {
        client.identity_pool_name.clone_from(&self.identity_pool_name);
        client.version.clone_from(&self.version);
        client.client_memory_max.clone_from(&self.client_memory_max);
        client.env_vars.clone_from(&self.env_vars);
    }

    /// Checks the fields that the schema of the CRD cannot check. They are those of a client, so they are checked as a client
    pub fn validate(&self) -> Result<(), Error> {
        validate_param("version", &self.version, ".-_+")?;
        if let Some(client_memory_max) = &self.client_memory_max {
            validate_param("clientMemoryMax", client_memory_max, "")?;
        }
        let mut client = GnosisVpnClientSpec {
            identity_pool_name: String::new(),
            identity_name: None,
            version: String::new(),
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

    fn sut() -> GnosisVpnSutSpec {
        GnosisVpnSutSpec {
            identity_pool_name: "piz-palu-prod".to_owned(),
            version: "snapshot".to_owned(),
            client_memory_max: None,
            env_vars: Some(BTreeMap::from([("RUST_LOG".to_owned(), "info".to_owned())])),
        }
    }

    #[test]
    fn a_valid_sut_passes() {
        assert!(sut().validate().is_ok());
    }

    #[test]
    fn the_sut_is_validated_as_a_client() {
        let mut bad = sut();
        bad.version = "1.0; rm -rf".to_owned();
        assert!(bad.validate().is_err());
        let mut bad = sut();
        bad.client_memory_max = Some("2 G".to_owned());
        assert!(bad.validate().is_err());
        let mut bad = sut();
        bad.env_vars = Some(BTreeMap::from([("not a name".to_owned(), "x".to_owned())]));
        assert!(bad.validate().is_err());
    }

    #[test]
    fn the_sut_sets_the_pool_the_version_the_memory_and_the_variables_of_a_client_and_leaves_its_machine() {
        let mut client = GnosisVpnClientSpec {
            identity_pool_name: String::new(),
            identity_name: None,
            version: String::new(),
            client_memory_max: None,
            vm: Some(Default::default()),
            ingress_ports: None,
            test: None,
            env_vars: None,
            telemetry: None,
        };
        sut().apply_to(&mut client);
        assert_eq!((client.identity_pool_name.as_str(), client.version.as_str()), ("piz-palu-prod", "snapshot"));
        assert_eq!(client.env_vars.and_then(|env| env.get("RUST_LOG").cloned()).as_deref(), Some("info"));
        assert!(client.vm.is_some(), "the machine is the environment's");
        assert_eq!(client.identity_name, None, "the client picks its identity");
    }
}
