use crate::gnosis_vpn_client::gnosis_vpn_client_cloud_init::validate_param;
use crate::model::Error;
use kube::CustomResource;
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};

/// Most clients (virtual machines) a test run may use, all its test cases together
pub const MAX_REPLICAS: u32 = 50;
/// Most test cases a scenario may have
pub const MAX_TEST_CASES: usize = 20;

pub const DEFAULT_COUNT: u32 = 1;
pub const DEFAULT_TTL_SECONDS_AFTER_FINISHED: u64 = 3_600;

/// Specification (`spec`) of the `GnosisVPNTestScenario` resource: the definition of a set of test cases, each one with the test environment it runs
/// in and how many times it runs. Like a Job template, it runs nothing by itself: each `GnosisVPNTestRun` that names it is a launch, and each
/// launch has one test execution per count of each test case.
///
/// The scenario does not hold the software under test, only a default for it: each run can replace it, for example with another version.
#[derive(CustomResource, Serialize, Deserialize, Debug, PartialEq, Clone, JsonSchema)]
#[kube(
    group = "hoprnet.org",
    version = "v1alpha1",
    kind = "GnosisVPNTestScenario",
    plural = "gnosisvpntestscenarios",
    derive = "PartialEq",
    namespaced
)]
#[kube(shortname = "gvpntestscenario")]
#[serde(rename_all = "camelCase")]
pub struct GnosisVpnTestScenarioSpec {
    /// Name of the `GnosisVPNSUT`, in the same namespace, that a run uses unless it names another. A scenario without one needs a run that names it
    pub sut: Option<String>,
    /// The test cases of the scenario, each one in its environment and as many times as its count. At least one
    pub test_cases: Vec<ScenarioTestCase>,
    /// Seconds after which a finished `GnosisVPNTestRun` is deleted (and with it its clients, if any is left). Defaults to 3600
    pub ttl_seconds_after_finished: Option<u64>,
}

/// A test case of a scenario, with where and how many times it runs
#[derive(Serialize, Deserialize, Debug, PartialEq, Clone, JsonSchema)]
#[serde(rename_all = "camelCase")]
pub struct ScenarioTestCase {
    /// Name of the `GnosisVPNTestCase`, in the same namespace
    pub test_case: String,
    /// Name of the `GnosisVPNTestEnvironment`, in the same namespace, that the executions of this test case run in
    pub environment: String,
    /// How many times the test case runs, each time on its own client (virtual machine) with its own identity picked by the operator. Defaults to 1
    pub count: Option<u32>,
}

impl ScenarioTestCase {
    pub fn count(&self) -> u32 {
        self.count.unwrap_or(DEFAULT_COUNT)
    }
}

impl GnosisVpnTestScenarioSpec {
    /// How many test executions a run of the scenario has, all its test cases together
    pub fn executions(&self) -> u32 {
        self.test_cases.iter().map(ScenarioTestCase::count).sum()
    }

    pub fn ttl_seconds_after_finished(&self) -> u64 {
        self.ttl_seconds_after_finished.unwrap_or(DEFAULT_TTL_SECONDS_AFTER_FINISHED)
    }

    /// Checks the fields that the schema of the CRD cannot check. What the test cases name is checked when a run resolves it
    pub fn validate(&self) -> Result<(), Error> {
        if self.test_cases.is_empty() || self.test_cases.len() > MAX_TEST_CASES {
            return Err(Error::UserInputError(format!("spec.testCases must have between 1 and {MAX_TEST_CASES} entries")));
        }
        if let Some(sut) = &self.sut {
            validate_param("sut", sut, ".-")?;
        }
        for entry in &self.test_cases {
            validate_param("testCases[].testCase", &entry.test_case, ".-")?;
            validate_param("testCases[].environment", &entry.environment, ".-")?;
            if entry.count() == 0 {
                return Err(Error::UserInputError(format!("The count of the test case {} must be at least 1", entry.test_case)));
            }
        }
        if self.executions() > MAX_REPLICAS {
            return Err(Error::UserInputError(format!(
                "The test cases add up to {} executions: a run has at most {MAX_REPLICAS} clients",
                self.executions()
            )));
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn entry(test_case: &str, environment: &str, count: Option<u32>) -> ScenarioTestCase {
        ScenarioTestCase {
            test_case: test_case.to_owned(),
            environment: environment.to_owned(),
            count,
        }
    }

    fn spec() -> GnosisVpnTestScenarioSpec {
        GnosisVpnTestScenarioSpec {
            sut: Some("piz-palu-snapshot".to_owned()),
            test_cases: vec![entry("basic", "europe-vm-large", Some(20)), entry("downloader", "us-vm-small", None)],
            ttl_seconds_after_finished: None,
        }
    }

    #[test]
    fn a_valid_scenario_passes_and_adds_up_its_executions() {
        assert!(spec().validate().is_ok());
        assert_eq!(spec().executions(), 21, "an entry without a count runs once");
    }

    #[test]
    fn the_default_ttl_is_one_hour() {
        assert_eq!(spec().ttl_seconds_after_finished(), 3600);
    }

    #[test]
    fn a_scenario_needs_between_one_and_the_most_groups() {
        let mut empty = spec();
        empty.test_cases.clear();
        assert!(empty.validate().is_err());
        let mut many = spec();
        many.test_cases = (0..=MAX_TEST_CASES).map(|n| entry(&format!("case-{n}"), "env", Some(1))).collect();
        assert!(many.validate().is_err());
    }

    #[test]
    fn the_counts_are_at_least_one_and_at_most_the_clients_of_a_run() {
        let mut zero = spec();
        zero.test_cases[0].count = Some(0);
        assert!(zero.validate().is_err());
        let mut too_many = spec();
        too_many.test_cases = vec![entry("a", "e", Some(MAX_REPLICAS)), entry("b", "e", Some(1))];
        assert!(too_many.validate().is_err());
        too_many.test_cases = vec![entry("a", "e", Some(MAX_REPLICAS))];
        assert!(too_many.validate().is_ok());
    }

    #[test]
    fn the_names_are_checked() {
        let mut bad = spec();
        bad.test_cases[0].test_case = "a b".to_owned();
        assert!(bad.validate().is_err());
        let mut bad = spec();
        bad.test_cases[1].environment = "x;y".to_owned();
        assert!(bad.validate().is_err());
        let mut bad = spec();
        bad.sut = Some("$(id)".to_owned());
        assert!(bad.validate().is_err());
    }
}
