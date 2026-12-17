use crate::gnosis_vpn_client::gnosis_vpn_client_cloud_init::validate_param;
use crate::gnosis_vpn_client::gnosis_vpn_client_resource::KeepRunning;
use crate::gnosis_vpn_test::gnosis_vpn_test_scenario_resource::{validate_args, validate_git_ref, DEFAULT_REPLICAS, MAX_REPLICAS, MAX_TIMEOUT_SECONDS};
use crate::model::Error;
use kube::CustomResource;
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};
use std::fmt::{Display, Formatter};

/// Specification (`spec`) of the `GnosisVPNTestRun` resource: one execution of a `GnosisVPNTestScenario`.
///
/// The spec is immutable: a different run is a new resource.
///
/// Who may create these decides who may run tests: the Role that allows `create` on `gnosisvpntestruns`. Nothing else is needed, because a run
/// can only name a scenario and set the few fields below. The repository, the command and the rest of the clients are those of the scenario.
#[derive(CustomResource, Serialize, Deserialize, Debug, PartialEq, Clone, JsonSchema, Default)]
#[kube(group = "hoprnet.org", version = "v1alpha1", kind = "GnosisVPNTestRun", plural = "gnosisvpntestruns", derive = "PartialEq", namespaced)]
#[kube(status = "GnosisVpnTestRunStatus", shortname = "gvpntestrun")]
#[serde(rename_all = "camelCase")]
pub struct GnosisVpnTestRunSpec {
    /// Name of the `GnosisVPNTestScenario`, in the same namespace, that this run executes
    pub scenario_name: String,
    /// What this run sets of the test: the revision of the repository, and optionally its arguments and time limit
    pub test_spec: RunTestSpec,
    /// What this run sets of the clients: the version of the Gnosis VPN client, and how many there are
    pub client: RunClientSpec,
}

#[derive(Serialize, Deserialize, Debug, PartialEq, Clone, JsonSchema, Default)]
#[serde(rename_all = "camelCase")]
pub struct RunTestSpec {
    /// Branch, tag or commit of the repository of the scenario that this run executes
    #[serde(rename = "ref")]
    pub git_ref: String,
    /// Arguments added after those of the scenario
    pub args: Option<Vec<String>>,
    /// Time limit of the command, in seconds, instead of the one of the scenario
    pub timeout_seconds: Option<u64>,
}

#[derive(Serialize, Deserialize, Debug, PartialEq, Clone, JsonSchema, Default)]
#[serde(rename_all = "camelCase")]
pub struct RunClientSpec {
    /// Version of the Gnosis VPN client package: `snapshot`, `experimental` or a release such as `1.3.0`
    pub version: String,
    /// How many clients (virtual machines) the run uses, each with its own identity picked by the operator. Defaults to 1
    pub replicas: Option<u32>,
    /// Whether the virtual machines keep running after the test has ended, instead of what the scenario says: `Never`, `OnFailure` or `Always`.
    /// A developer who debugs a failure sets `OnFailure` to still send commands to the guest. The run is deleted after the TTL of the scenario, and its machines with it
    pub keep_running: Option<KeepRunning>,
}

impl GnosisVpnTestRunSpec {
    pub fn replicas(&self) -> u32 {
        self.client.replicas.unwrap_or(DEFAULT_REPLICAS)
    }

    /// Checks the fields that the schema of the CRD cannot check
    pub fn validate(&self) -> Result<(), Error> {
        if self.test_spec.timeout_seconds.is_some_and(|seconds| !(1..=MAX_TIMEOUT_SECONDS).contains(&seconds)) {
            return Err(Error::UserInputError(format!("spec.testSpec.timeoutSeconds must be between 1 and {MAX_TIMEOUT_SECONDS}")));
        }
        validate_param("client.version", &self.client.version, ".-_+")?;
        if !(1..=MAX_REPLICAS).contains(&self.replicas()) {
            return Err(Error::UserInputError(format!("spec.client.replicas must be between 1 and {MAX_REPLICAS}")));
        }
        validate_git_ref(&self.test_spec.git_ref)?;
        validate_args(self.test_spec.args.as_deref().unwrap_or_default())
    }
}

/// The status object of `GnosisVPNTestRun`
#[derive(Serialize, Deserialize, Debug, PartialEq, Clone, JsonSchema)]
#[serde(rename_all = "camelCase")]
pub struct GnosisVpnTestRunStatus {
    pub phase: GnosisVpnTestRunPhaseEnum,
    pub observed_generation: i64,
    /// Why the run waits, or why it has failed
    pub message: Option<String>,
    /// Name of the `IdentityPool` of the test, set when the run starts provisioning. Only one run per pool provisions at a time
    pub identity_pool_name: Option<String>,
    /// One entry per replica
    #[serde(default)]
    pub clients: Vec<TestRunClientStatus>,
    /// Moment (RFC 3339) the run started provisioning, and the run ended
    pub start_time: Option<String>,
    pub completion_time: Option<String>,
}

impl Default for GnosisVpnTestRunStatus {
    fn default() -> Self {
        Self {
            phase: GnosisVpnTestRunPhaseEnum::Pending,
            observed_generation: 0,
            message: None,
            identity_pool_name: None,
            clients: Vec::new(),
            start_time: None,
            completion_time: None,
        }
    }
}

#[derive(Serialize, Deserialize, Debug, PartialEq, Clone, JsonSchema)]
#[serde(rename_all = "camelCase")]
pub struct TestRunClientStatus {
    /// Name of the `GnosisVPNClient`
    pub name: String,
    /// Name of the `IdentityHoprd` it runs with, once the client has locked it
    pub identity_name: Option<String>,
    /// Phase of the guest (`gvpn-vm status`): downloading, installing-dependencies, installing, warming-up, checking-out, testing, succeeded or failed
    pub phase: Option<String>,
    /// Exit code of the test command in this client. Not set while it runs
    pub exit_code: Option<i64>,
}

#[derive(Serialize, Deserialize, Debug, PartialEq, Clone, JsonSchema, Copy)]
pub enum GnosisVpnTestRunPhaseEnum {
    /// Waiting for the pool: another run provisions in it, or it has not enough Ready identities yet
    Pending,
    /// The clients are created and are installing
    Provisioning,
    /// The clients are installed and each one warms up, clones the repository and runs the command
    Running,
    /// The command ended with exit code 0 in every client
    Succeeded,
    /// A client failed, the command failed or timed out in a client, or the run is invalid
    Failed,
}

impl GnosisVpnTestRunPhaseEnum {
    /// A run that has ended, whatever the way. The clients of a finished run are deleted
    pub fn is_finished(&self) -> bool {
        matches!(self, Self::Succeeded | Self::Failed)
    }
}

impl Display for GnosisVpnTestRunPhaseEnum {
    fn fmt(&self, f: &mut Formatter) -> std::fmt::Result {
        match self {
            Self::Pending => write!(f, "Pending"),
            Self::Provisioning => write!(f, "Provisioning"),
            Self::Running => write!(f, "Running"),
            Self::Succeeded => write!(f, "Succeeded"),
            Self::Failed => write!(f, "Failed"),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn run() -> GnosisVpnTestRunSpec {
        GnosisVpnTestRunSpec {
            scenario_name: "persona".to_owned(),
            test_spec: RunTestSpec {
                git_ref: "main".to_owned(),
                args: None,
                timeout_seconds: None,
            },
            client: RunClientSpec {
                version: "snapshot".to_owned(),
                replicas: None,
                keep_running: None,
            },
        }
    }

    #[test]
    fn a_run_with_a_scenario_a_ref_and_a_version_is_valid() {
        assert!(run().validate().is_ok());
    }

    #[test]
    fn a_run_validates_its_ref_and_arguments() {
        let mut run = run();
        run.test_spec.git_ref = "feat/x".to_owned();
        run.test_spec.args = Some(vec!["--persona".to_owned(), "tourist".to_owned()]);
        assert!(run.validate().is_ok());
        run.test_spec.git_ref = "--upload-pack=x".to_owned();
        assert!(run.validate().is_err());
        run.test_spec.git_ref = "main".to_owned();
        run.test_spec.args = Some(vec!["a\0b".to_owned()]);
        assert!(run.validate().is_err());
    }

    #[test]
    fn replicas_default_to_one_and_are_bounded() {
        let mut run = run();
        assert_eq!(run.replicas(), 1);
        run.client.replicas = Some(0);
        assert!(run.validate().is_err());
        run.client.replicas = Some(MAX_REPLICAS + 1);
        assert!(run.validate().is_err());
        run.client.replicas = Some(MAX_REPLICAS);
        assert!(run.validate().is_ok());
    }

    #[test]
    fn the_version_of_the_client_is_checked() {
        let mut run = run();
        run.client.version = "1.0; rm -rf".to_owned();
        assert!(run.validate().is_err());
        run.client.version = "1.4.2+commit.1234f3e".to_owned();
        assert!(run.validate().is_ok());
    }

    #[test]
    fn a_new_run_is_pending_with_no_clients() {
        let status = GnosisVpnTestRunStatus::default();
        assert_eq!(status.phase, GnosisVpnTestRunPhaseEnum::Pending);
        assert!(status.clients.is_empty() && status.completion_time.is_none());
    }

    #[test]
    fn only_succeeded_and_failed_runs_are_finished() {
        use GnosisVpnTestRunPhaseEnum::*;
        let finished: Vec<_> = [Pending, Provisioning, Running, Succeeded, Failed].into_iter().filter(|phase| phase.is_finished()).collect();
        assert_eq!(finished, vec![Succeeded, Failed]);
    }

    #[test]
    fn the_phases_are_displayed_by_name() {
        assert_eq!(GnosisVpnTestRunPhaseEnum::Running.to_string(), "Running");
    }

    #[test]
    fn the_ref_is_called_ref_in_the_yaml() {
        let run = run();
        assert!(serde_yml::to_string(&run).unwrap_or_default().contains("ref: main"));
    }
}
