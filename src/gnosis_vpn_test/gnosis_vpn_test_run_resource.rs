use crate::gnosis_vpn_client::gnosis_vpn_client_cloud_init::validate_param;
use crate::gnosis_vpn_client::gnosis_vpn_client_resource::KeepRunning;
use crate::gnosis_vpn_test::gnosis_vpn_test_case_resource::validate_git_ref;
use crate::model::Error;
use kube::CustomResource;
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;
use std::fmt::{Display, Formatter};

/// Specification (`spec`) of the `GnosisVPNTestRun` resource: one launch of a `GnosisVPNTestScenario`. It creates one test execution per count of
/// each test case of the scenario, all of them against the same software under test.
///
/// The spec is immutable: a different run is a new resource.
///
/// Who may create these decides who may run tests: the Role that allows `create` on `gnosisvpntestruns`. Nothing else is needed, because a run
/// can only name a scenario and set the few fields below. The test cases, their environments and the rest of the SUT are those of the scenario.
#[derive(CustomResource, Serialize, Deserialize, Debug, PartialEq, Clone, JsonSchema, Default)]
#[kube(group = "hoprnet.org", version = "v1alpha1", kind = "GnosisVPNTestRun", plural = "gnosisvpntestruns", derive = "PartialEq", namespaced)]
#[kube(status = "GnosisVpnTestRunStatus", shortname = "gvpntestrun")]
#[serde(rename_all = "camelCase")]
pub struct GnosisVpnTestRunSpec {
    /// Name of the `GnosisVPNTestScenario`, in the same namespace, that this run launches
    pub scenario_name: String,
    /// The software under test of this run, instead of the default of the scenario
    pub sut: Option<RunSutSpec>,
    /// Changes to test cases of the scenario for this run, so that a test under development needs no copy of its test case
    pub test_cases: Option<Vec<RunTestCaseSpec>>,
    /// Whether a virtual machine keeps running after its test has ended: `Never` (the default), `OnFailure` (the machines whose test did not pass) or `Always`.
    /// Each machine is powered off as soon as its own test has ended, without waiting for the others.
    /// A developer who debugs a failure sets `OnFailure` to still send commands to the guest. The run is deleted after the TTL of the scenario, and its machines with it
    pub keep_running: Option<KeepRunning>,
}

/// What a run changes of a test case of its scenario
#[derive(Serialize, Deserialize, Debug, PartialEq, Clone, JsonSchema, Default)]
#[serde(rename_all = "camelCase")]
pub struct RunTestCaseSpec {
    /// Name of a `GnosisVPNTestCase` that the scenario lists
    pub name: String,
    /// Branch, tag or commit of the repository of the test case, instead of its own
    #[serde(rename = "ref")]
    pub git_ref: Option<String>,
}

/// What a run changes of the software under test
#[derive(Serialize, Deserialize, Debug, PartialEq, Clone, JsonSchema, Default)]
#[serde(rename_all = "camelCase")]
pub struct RunSutSpec {
    /// Name of another `GnosisVPNSUT`, in the same namespace, instead of the default of the scenario
    pub name: Option<String>,
    /// Version of the Gnosis VPN client package, instead of the one of the SUT: `snapshot`, `experimental`, a release such as `1.3.0` or a build such as `1.5.1+commit.a7b7984`
    pub version: Option<String>,
    /// Environment variables of the client service added to those of the SUT. A variable of the SUT that is set here takes this value
    pub env_vars: Option<BTreeMap<String, String>>,
}

impl GnosisVpnTestRunSpec {
    /// Checks the fields that the schema of the CRD cannot check
    pub fn validate(&self) -> Result<(), Error> {
        validate_param("scenarioName", &self.scenario_name, ".-")?;
        if let Some(sut) = &self.sut {
            if let Some(name) = &sut.name {
                validate_param("sut.name", name, ".-")?;
            }
            if let Some(version) = &sut.version {
                validate_param("sut.version", version, ".-_+")?;
            }
        }
        for test_case in self.test_cases.iter().flatten() {
            validate_param("testCases.name", &test_case.name, ".-")?;
            if let Some(git_ref) = &test_case.git_ref {
                validate_git_ref(git_ref)?;
            }
        }
        Ok(())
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
    /// Name of the `IdentityPool` of the SUT, set when the run starts provisioning. Only one run per pool provisions at a time
    pub identity_pool_name: Option<String>,
    /// One entry per test execution, set when the run starts provisioning
    #[serde(default)]
    pub executions: Vec<TestExecutionStatus>,
    /// The result of the executions, together
    pub summary: Option<TestRunSummary>,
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
            executions: Vec::new(),
            summary: None,
            start_time: None,
            completion_time: None,
        }
    }
}

/// One test execution: a test case that runs on one client (virtual machine), in its environment and with the SUT of the run
#[derive(Serialize, Deserialize, Debug, PartialEq, Clone, JsonSchema)]
#[serde(rename_all = "camelCase")]
pub struct TestExecutionStatus {
    /// Name of the `GnosisVPNClient` that runs it
    pub name: String,
    /// Name of the `GnosisVPNTestCase` it runs
    pub test_case: String,
    /// Name of the `GnosisVPNTestEnvironment` it runs in
    pub environment: String,
    /// Name of the `IdentityHoprd` it runs with, once the client has locked it
    pub identity_name: Option<String>,
    /// Phase of the guest (`gvpn-vm status`): downloading, installing-dependencies, installing, checking-out, testing, succeeded or failed
    pub phase: Option<String>,
    /// Exit code of the test command in this client. Not set while it runs
    pub exit_code: Option<i64>,
    /// Result of the execution. Not set while it runs
    pub verdict: Option<TestVerdict>,
}

/// The result of a test execution, as in TTCN-3
#[derive(Serialize, Deserialize, Debug, PartialEq, Eq, Clone, Copy, JsonSchema)]
#[serde(rename_all = "UPPERCASE")]
pub enum TestVerdict {
    /// The pass criteria held: the command ended with exit code 0
    Pass,
    /// A pass criterion broke: the command ended with an exit code other than 0 and 3
    Fail,
    /// The test was blocked: the command ended with exit code 3 (the environment failed), or the client failed before the command ran
    Inconclusive,
    /// Not executed or aborted: the client gave no result before the run ended. Never a pass
    Missing,
}

impl Display for TestVerdict {
    fn fmt(&self, f: &mut Formatter) -> std::fmt::Result {
        match self {
            Self::Pass => write!(f, "PASS"),
            Self::Fail => write!(f, "FAIL"),
            Self::Inconclusive => write!(f, "INCONCLUSIVE"),
            Self::Missing => write!(f, "MISSING"),
        }
    }
}

/// The result of all the executions of a run
#[derive(Serialize, Deserialize, Debug, PartialEq, Clone, JsonSchema, Default)]
#[serde(rename_all = "camelCase")]
pub struct TestRunSummary {
    /// `FAIL` if any execution failed, `PASS` only if every execution passed, `INCONCLUSIVE` otherwise. Not set while the run goes on
    pub verdict: Option<TestVerdict>,
    pub total: u32,
    pub pass: u32,
    pub fail: u32,
    pub inconclusive: u32,
    pub missing: u32,
}

impl TestRunSummary {
    /// Counts the verdicts of the executions. A finished run has no execution without a verdict: it is `MISSING`, and the run has a verdict of its own
    pub fn of(executions: &[TestExecutionStatus], finished: bool) -> Self {
        let mut summary = Self {
            total: u32::try_from(executions.len()).unwrap_or(u32::MAX),
            ..Self::default()
        };
        for execution in executions {
            match execution.verdict.or(finished.then_some(TestVerdict::Missing)) {
                Some(TestVerdict::Pass) => summary.pass += 1,
                Some(TestVerdict::Fail) => summary.fail += 1,
                Some(TestVerdict::Inconclusive) => summary.inconclusive += 1,
                Some(TestVerdict::Missing) => summary.missing += 1,
                None => {}
            }
        }
        if finished {
            summary.verdict = Some(if summary.fail > 0 {
                TestVerdict::Fail
            } else if summary.total > 0 && summary.pass == summary.total {
                TestVerdict::Pass
            } else {
                TestVerdict::Inconclusive
            });
        }
        summary
    }
}

#[derive(Serialize, Deserialize, Debug, PartialEq, Clone, JsonSchema, Copy)]
pub enum GnosisVpnTestRunPhaseEnum {
    /// Waiting for the pool: another run provisions in it, or it has not enough Ready identities yet
    Pending,
    /// The clients are created and are installing
    Provisioning,
    /// The clients are installed and each one clones the repository and runs the command
    Running,
    /// Every execution passed
    Succeeded,
    /// An execution did not pass, the run took longer than its limits, or the run is invalid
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
            scenario_name: "release-gate".to_owned(),
            sut: None,
            test_cases: None,
            keep_running: None,
        }
    }

    #[test]
    fn the_ref_of_a_test_case_is_validated() {
        let mut spec = run();
        spec.test_cases = Some(vec![RunTestCaseSpec {
            name: "basic".to_owned(),
            git_ref: Some("feat/my-test".to_owned()),
        }]);
        assert!(spec.validate().is_ok());
        spec.test_cases = Some(vec![RunTestCaseSpec {
            name: "basic".to_owned(),
            git_ref: Some("--upload-pack=x".to_owned()),
        }]);
        assert!(spec.validate().is_err());
    }

    fn execution(verdict: Option<TestVerdict>) -> TestExecutionStatus {
        TestExecutionStatus {
            name: "r-0".to_owned(),
            test_case: "basic".to_owned(),
            environment: "europe-vm-large".to_owned(),
            identity_name: None,
            phase: None,
            exit_code: None,
            verdict,
        }
    }

    #[test]
    fn a_run_with_only_a_scenario_is_valid() {
        assert!(run().validate().is_ok());
    }

    #[test]
    fn the_name_of_the_scenario_and_what_the_run_replaces_are_checked() {
        let mut bad = run();
        bad.scenario_name = "a b".to_owned();
        assert!(bad.validate().is_err());
        let mut run = run();
        run.sut = Some(RunSutSpec {
            name: Some("other-sut".to_owned()),
            version: Some("1.4.2+commit.1234f3e".to_owned()),
            env_vars: None,
        });
        assert!(run.validate().is_ok());
        run.sut = Some(RunSutSpec {
            version: Some("1.0; rm -rf".to_owned()),
            ..RunSutSpec::default()
        });
        assert!(run.validate().is_err());
        run.sut = Some(RunSutSpec {
            name: Some("$(id)".to_owned()),
            ..RunSutSpec::default()
        });
        assert!(run.validate().is_err());
    }

    #[test]
    fn a_new_run_is_pending_with_no_executions_and_no_summary() {
        let status = GnosisVpnTestRunStatus::default();
        assert_eq!(status.phase, GnosisVpnTestRunPhaseEnum::Pending);
        assert!(status.executions.is_empty() && status.summary.is_none() && status.completion_time.is_none());
    }

    #[test]
    fn only_succeeded_and_failed_runs_are_finished() {
        use GnosisVpnTestRunPhaseEnum::*;
        let finished: Vec<_> = [Pending, Provisioning, Running, Succeeded, Failed].into_iter().filter(|phase| phase.is_finished()).collect();
        assert_eq!(finished, vec![Succeeded, Failed]);
    }

    #[test]
    fn the_phases_and_the_verdicts_are_displayed_by_name() {
        assert_eq!(GnosisVpnTestRunPhaseEnum::Running.to_string(), "Running");
        assert_eq!(TestVerdict::Inconclusive.to_string(), "INCONCLUSIVE");
    }

    #[test]
    fn a_verdict_is_written_in_capitals() {
        assert_eq!(serde_json::to_string(&TestVerdict::Pass).unwrap_or_default(), "\"PASS\"");
        assert_eq!(serde_json::to_string(&TestVerdict::Inconclusive).unwrap_or_default(), "\"INCONCLUSIVE\"");
    }

    #[test]
    fn while_the_run_goes_on_the_summary_counts_what_has_a_verdict_and_has_none_of_its_own() {
        let summary = TestRunSummary::of(&[execution(Some(TestVerdict::Pass)), execution(None), execution(Some(TestVerdict::Fail))], false);
        assert_eq!((summary.total, summary.pass, summary.fail, summary.missing), (3, 1, 1, 0));
        assert_eq!(summary.verdict, None);
    }

    #[test]
    fn a_run_fails_if_any_execution_failed_and_passes_only_if_every_one_passed() {
        use TestVerdict::*;
        let verdict = |verdicts: &[Option<TestVerdict>]| TestRunSummary::of(&verdicts.iter().copied().map(execution).collect::<Vec<_>>(), true).verdict;
        assert_eq!(verdict(&[Some(Pass), Some(Pass)]), Some(Pass));
        assert_eq!(verdict(&[Some(Pass), Some(Fail), Some(Inconclusive)]), Some(Fail));
        assert_eq!(verdict(&[Some(Pass), Some(Inconclusive)]), Some(Inconclusive));
        assert_eq!(verdict(&[Some(Pass), None]), Some(Inconclusive), "an execution with no result is MISSING, never a pass");
        assert_eq!(verdict(&[]), Some(Inconclusive), "a run without executions proves nothing");
    }

    #[test]
    fn the_executions_of_a_finished_run_that_gave_no_result_are_counted_as_missing() {
        let summary = TestRunSummary::of(&[execution(Some(TestVerdict::Pass)), execution(None)], true);
        assert_eq!((summary.pass, summary.missing), (1, 1));
    }
}
