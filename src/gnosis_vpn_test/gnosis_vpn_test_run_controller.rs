use crate::gnosis_vpn_client::gnosis_vpn_client_guest_agent::{self, GuestRunState};
use crate::gnosis_vpn_client::gnosis_vpn_client_resource::{GnosisVPNClient, GnosisVpnClientPhaseEnum, GnosisVpnClientSpec, GnosisVpnClientTestSpec};
use crate::gnosis_vpn_client::gnosis_vpn_client_vm;
use crate::gnosis_vpn_test::gnosis_vpn_sut_resource::{GnosisVPNSUT, GnosisVpnSutSpec};
use crate::gnosis_vpn_test::gnosis_vpn_test_case_resource::{GnosisVPNTestCase, GnosisVpnTestCaseSpec, DEFAULT_TIMEOUT_SECONDS};
use crate::gnosis_vpn_test::gnosis_vpn_test_environment_resource::{GnosisVPNTestEnvironment, GnosisVpnTestEnvironmentSpec};
use crate::gnosis_vpn_test::gnosis_vpn_test_run_resource::{
    GnosisVPNTestRun, GnosisVpnTestRunPhaseEnum, GnosisVpnTestRunStatus, RunSutSpec, RunTestCaseSpec, TestExecutionStatus, TestRunSummary, TestVerdict,
};
use crate::gnosis_vpn_test::gnosis_vpn_test_scenario_resource::GnosisVPNTestScenario;
use crate::identity_hoprd::identity_hoprd_resource::IdentityHoprdPhaseEnum;
use crate::model::Error;
use crate::{constants, context_data::ContextData, utils};
use futures::StreamExt;
use k8s_openapi::jiff::Timestamp;
use kube::api::{DeleteParams, ListParams, PostParams};
use kube::runtime::controller::{Action, Controller};
use kube::runtime::watcher::Config;
use kube::{Api, Client, Resource, ResourceExt};
use std::collections::{BTreeMap, BTreeSet};
use std::sync::Arc;
use std::time::Duration;
use tokio::sync::Mutex;
use tracing::{info, warn};

/// Only one run per identity pool provisions at a time. Runs that each hold part of the identities they need would wait for each other forever.
/// The check and the move to `Provisioning` happen under this lock (the operator runs as a single replica)
static PROVISION_LOCK: Mutex<()> = Mutex::const_new(());

/// Exit code of the persona of the test environment when the test could not run (the environment failed), as opposed to a failed check
const EXIT_CODE_INCONCLUSIVE: i64 = 3;

/// A client is named after its run, so the clients of a run are found and numbered by name
pub fn client_name(test_run_name: &str, index: u32) -> String {
    format!("{test_run_name}-{index}")
}

/// What the run knows about one of its clients
#[derive(Debug, Clone, PartialEq)]
pub struct ClientObservation {
    pub name: String,
    pub identity_name: Option<String>,
    /// Set when the `GnosisVPNClient` is in phase Failed
    pub client_failure: Option<String>,
    /// `None` while the guest does not answer (no pod yet, booting, or already powered off)
    pub guest: Option<GuestRunState>,
    /// The verdict that an earlier reconciliation recorded. The machine of an execution that has ended is powered off at once, so it cannot be asked again
    pub recorded: Option<TestVerdict>,
}

/// Seconds a run may take
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Limits {
    /// Until all the clients are installed
    pub install_seconds: i64,
    /// Until the run has ended
    pub test_run_seconds: i64,
}

/// How a run is going: its phase, and why
#[derive(Debug, Clone, PartialEq)]
pub struct Outcome {
    pub phase: GnosisVpnTestRunPhaseEnum,
    pub message: Option<String>,
}

fn guest_phase_is_installed(phase: &str) -> bool {
    matches!(phase, "checking-out" | "testing" | "succeeded")
}

/// The verdict of a test execution, from what its client reports. `None` while it goes on.
///
/// A command that ends with exit code 0 passes and one that ends with 3 is inconclusive: the persona reports so when the environment failed and the
/// test could not run. Any other code fails. A client that fails before the command runs (it is not installed, or its identity cannot be locked)
/// never tested anything, so it is inconclusive as well
pub fn execution_verdict(observation: &ClientObservation) -> Option<TestVerdict> {
    if observation.recorded.is_some() {
        return observation.recorded;
    }
    if observation.client_failure.is_some() {
        return Some(TestVerdict::Inconclusive);
    }
    let guest = observation.guest.as_ref()?;
    match guest.phase.as_str() {
        "succeeded" => Some(TestVerdict::Pass),
        "failed" if guest.failed_phase.as_deref() == Some("testing") => Some(match guest.exit_code {
            Some(EXIT_CODE_INCONCLUSIVE) => TestVerdict::Inconclusive,
            _ => TestVerdict::Fail,
        }),
        "failed" => Some(TestVerdict::Inconclusive),
        _ => None,
    }
}

/// Why an execution did not pass, in a sentence
fn failure_description(observation: &ClientObservation) -> String {
    if let Some(failure) = &observation.client_failure {
        return format!("Client {} failed: {failure}", observation.name);
    }
    let guest = observation.guest.as_ref();
    let code = guest.and_then(|guest| guest.exit_code).map_or_else(|| "unknown".to_owned(), |code| code.to_string());
    match guest.and_then(|guest| guest.failed_phase.as_deref()) {
        Some(phase) => format!("Client {} failed in {phase} (exit code {code})", observation.name),
        None => format!("Client {} did not pass (exit code {code})", observation.name),
    }
}

/// How a run that has started provisioning is going, from what its clients report. It ends when every execution has ended, so each one has its
/// own verdict, and it succeeds only if every one passed
pub fn evaluate(observations: &[ClientObservation], expected: usize, elapsed_seconds: i64, limits: &Limits) -> Outcome {
    let all_present = observations.len() == expected;
    let verdicts: Vec<Option<TestVerdict>> = observations.iter().map(execution_verdict).collect();
    if all_present && verdicts.iter().all(Option::is_some) {
        let not_passed: Vec<&ClientObservation> = observations
            .iter()
            .zip(&verdicts)
            .filter(|(_, verdict)| **verdict != Some(TestVerdict::Pass))
            .map(|(observation, _)| observation)
            .collect();
        let Some(first) = not_passed.first() else {
            return Outcome {
                phase: GnosisVpnTestRunPhaseEnum::Succeeded,
                message: None,
            };
        };
        return Outcome {
            phase: GnosisVpnTestRunPhaseEnum::Failed,
            message: Some(format!("{} of {expected} executions did not pass. {}", not_passed.len(), failure_description(first))),
        };
    }
    // An execution that has ended is past the installation, whatever way it ended
    let past_installation =
        |observation: &ClientObservation, verdict: &Option<TestVerdict>| verdict.is_some() || observation.guest.as_ref().is_some_and(|guest| guest_phase_is_installed(&guest.phase));
    let installed = observations.iter().zip(&verdicts).filter(|(observation, verdict)| past_installation(observation, verdict)).count();
    if all_present && installed == expected {
        if elapsed_seconds > limits.test_run_seconds {
            return Outcome {
                phase: GnosisVpnTestRunPhaseEnum::Failed,
                message: Some(format!("The run did not end after {} minutes", limits.test_run_seconds / 60)),
            };
        }
        return Outcome {
            phase: GnosisVpnTestRunPhaseEnum::Running,
            message: None,
        };
    }
    if elapsed_seconds > limits.install_seconds {
        return Outcome {
            phase: GnosisVpnTestRunPhaseEnum::Failed,
            message: Some(format!("The clients are not installed after {} minutes", limits.install_seconds / 60)),
        };
    }
    Outcome {
        phase: GnosisVpnTestRunPhaseEnum::Provisioning,
        message: Some(format!("{installed} of {expected} clients installed")),
    }
}

/// One test case of a run, with the environment it runs in
#[derive(Debug, Clone, PartialEq)]
pub struct ResolvedTestCase {
    pub test_case_name: String,
    pub test_case: GnosisVpnTestCaseSpec,
    pub environment_name: String,
    pub environment: GnosisVpnTestEnvironmentSpec,
    pub count: u32,
}

/// Everything a run needs, read from what the scenario names: the SUT with the changes of the run, and its test cases
#[derive(Debug, Clone, PartialEq)]
pub struct ResolvedRun {
    pub scenario_name: String,
    pub sut: GnosisVpnSutSpec,
    pub test_cases: Vec<ResolvedTestCase>,
}

impl ResolvedRun {
    /// How many executions the run has
    pub fn executions(&self) -> u32 {
        self.test_cases.iter().map(|entry| entry.count).sum()
    }

    /// The entry that execution `index` belongs to: the test cases are numbered one after the other
    pub fn test_case_of(&self, index: u32) -> Option<&ResolvedTestCase> {
        let mut first = 0;
        self.test_cases.iter().find(|entry| {
            let last = first + entry.count;
            let found = index < last;
            first = last;
            found
        })
    }

    /// The executions of the run before any client has answered
    pub fn planned_executions(&self, test_run_name: &str) -> Vec<TestExecutionStatus> {
        (0..self.executions())
            .filter_map(|index| {
                self.test_case_of(index).map(|entry| TestExecutionStatus {
                    name: client_name(test_run_name, index),
                    test_case: entry.test_case_name.clone(),
                    environment: entry.environment_name.clone(),
                    identity_name: None,
                    phase: None,
                    exit_code: None,
                    verdict: None,
                })
            })
            .collect()
    }
}

/// The SUT of a run: the one it names, or else the default of the scenario, with the version and the variables that the run sets
/// The test case with what the run changes of it
pub fn merge_test_case(base: &GnosisVpnTestCaseSpec, changes: Option<&RunTestCaseSpec>) -> GnosisVpnTestCaseSpec {
    let mut merged = base.clone();
    if let Some(git_ref) = changes.and_then(|changes| changes.git_ref.clone()) {
        merged.git_ref = git_ref;
    }
    merged
}

pub fn merge_sut(base: &GnosisVpnSutSpec, changes: Option<&RunSutSpec>) -> GnosisVpnSutSpec {
    let mut sut = base.clone();
    if let Some(changes) = changes {
        if let Some(version) = &changes.version {
            sut.version.clone_from(version);
        }
        if let Some(env_vars) = &changes.env_vars {
            sut.env_vars.get_or_insert_with(BTreeMap::new).extend(env_vars.clone());
        }
    }
    sut
}

/// The `GnosisVPNClient` of one execution of a run: the SUT of the run, the environment it runs in, and its test case
pub fn build_client(test_run: &GnosisVPNTestRun, resolved: &ResolvedRun, index: u32) -> Option<GnosisVPNClient> {
    let entry = resolved.test_case_of(index)?;
    let test_run_name = test_run.name_any();
    let mut spec = GnosisVpnClientSpec {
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
    resolved.sut.apply_to(&mut spec);
    entry.environment.apply_to(&mut spec);
    let env = BTreeMap::from([
        ("GVPN_TEST_RUN".to_owned(), test_run_name.clone()),
        ("GVPN_TEST_CASE".to_owned(), entry.test_case_name.clone()),
        ("GVPN_TEST_ENVIRONMENT".to_owned(), entry.environment_name.clone()),
        ("GVPN_CLIENT_INDEX".to_owned(), index.to_string()),
        ("GVPN_NUM_CLIENTS".to_owned(), resolved.executions().to_string()),
    ]);
    spec.test = Some(GnosisVpnClientTestSpec {
        repository: entry.test_case.repository.clone(),
        git_ref: entry.test_case.git_ref.clone(),
        command: entry.test_case.command.clone(),
        args: Some(entry.test_case.args.clone().unwrap_or_default()),
        timeout_seconds: Some(entry.test_case.timeout_seconds()),
        env: Some(env),
        keep_running: test_run.spec.keep_running,
    });
    let mut client = GnosisVPNClient::new(&client_name(&test_run_name, index), spec);
    client.metadata.namespace = test_run.namespace();
    client.metadata.labels = Some(BTreeMap::from([
        (constants::LABEL_TEST_RUN.to_owned(), test_run_name),
        (constants::LABEL_TEST_SCENARIO.to_owned(), resolved.scenario_name.clone()),
        (constants::LABEL_TEST_CASE.to_owned(), entry.test_case_name.clone()),
        (constants::LABEL_TEST_ENVIRONMENT.to_owned(), entry.environment_name.clone()),
    ]));
    // The client is owned by the run: deleting the run deletes its clients, and the clients release their identities
    client.metadata.owner_references = test_run.controller_owner_ref(&()).map(|owner| vec![owner]);
    Some(client)
}

/// The limits of a run: installing, the longest command of its test cases and a margin. They are read from the clients, which carry
/// what their test case set, so a test case that is deleted while the run goes on changes nothing
pub fn limits_of(clients: &[GnosisVPNClient]) -> Limits {
    let tests: Vec<&GnosisVpnClientTestSpec> = clients.iter().filter_map(|client| client.spec.test.as_ref()).collect();
    let script_seconds = tests
        .iter()
        .map(|test| test.timeout_seconds.unwrap_or(DEFAULT_TIMEOUT_SECONDS))
        .max()
        .unwrap_or(DEFAULT_TIMEOUT_SECONDS);
    Limits {
        install_seconds: constants::GNOSIS_VPN_INSTALL_TIMEOUT_SECONDS,
        test_run_seconds: constants::GNOSIS_VPN_INSTALL_TIMEOUT_SECONDS + i64::try_from(script_seconds).unwrap_or(i64::MAX / 4) + constants::GNOSIS_VPN_TEST_RUN_MARGIN_SECONDS,
    }
}

fn seconds_since(timestamp: Option<&str>) -> i64 {
    timestamp
        .and_then(|timestamp| timestamp.parse::<Timestamp>().ok())
        .map_or(0, |timestamp| Timestamp::now().as_second() - timestamp.as_second())
}

fn now() -> String {
    Timestamp::now().to_string()
}

/// The executions of a run as its clients report them, in the order they were planned. One whose client is not there yet keeps what was planned
fn execution_statuses(planned: &[TestExecutionStatus], observations: &[ClientObservation]) -> Vec<TestExecutionStatus> {
    planned
        .iter()
        .map(|planned| match observations.iter().find(|observation| observation.name == planned.name) {
            Some(observation) if observation.recorded.is_some() => planned.clone(),
            Some(observation) => TestExecutionStatus {
                identity_name: observation.identity_name.clone(),
                phase: observation.guest.as_ref().map(|guest| guest.phase.clone()),
                exit_code: observation.guest.as_ref().and_then(|guest| guest.exit_code),
                verdict: execution_verdict(observation),
                ..planned.clone()
            },
            None => TestExecutionStatus {
                identity_name: None,
                phase: None,
                exit_code: None,
                verdict: None,
                ..planned.clone()
            },
        })
        .collect()
}

// ---------------------------------------------------------------------------------------------------------------------------------
// Reconciliation
// ---------------------------------------------------------------------------------------------------------------------------------

fn namespace_of(test_run: &GnosisVPNTestRun) -> Result<String, Error> {
    test_run.namespace().ok_or_else(|| Error::MissingField("metadata.namespace of the GnosisVPNTestRun".to_owned()))
}

async fn patch_status(context: &Arc<ContextData>, test_run: &GnosisVPNTestRun, status: &GnosisVpnTestRunStatus) -> Result<(), Error> {
    let api: Api<GnosisVPNTestRun> = Api::namespaced(context.client.clone(), &namespace_of(test_run)?);
    utils::patch_status(&api, &test_run.name_any(), status).await?;
    Ok(())
}

fn base_status(test_run: &GnosisVPNTestRun) -> GnosisVpnTestRunStatus {
    let mut status = test_run.status.clone().unwrap_or_default();
    status.observed_generation = test_run.metadata.generation.unwrap_or(0);
    status
}

/// Ends the run as Failed without clients
async fn fail(context: &Arc<ContextData>, test_run: &GnosisVPNTestRun, message: String) -> Result<Action, Error> {
    warn!("GnosisVPNTestRun {} failed: {message}", test_run.name_any());
    let mut status = base_status(test_run);
    status.phase = GnosisVpnTestRunPhaseEnum::Failed;
    status.message = Some(message);
    status.completion_time = Some(now());
    patch_status(context, test_run, &status).await?;
    Ok(Action::requeue(Duration::from_secs(constants::RECONCILE_SHORT_FREQUENCY)))
}

async fn list_clients(context: &Arc<ContextData>, test_run: &GnosisVPNTestRun) -> Result<Vec<GnosisVPNClient>, Error> {
    let api: Api<GnosisVPNClient> = Api::namespaced(context.client.clone(), &namespace_of(test_run)?);
    let selector = format!("{}={}", constants::LABEL_TEST_RUN, test_run.name_any());
    Ok(api.list(&ListParams::default().labels(&selector)).await?.items)
}

/// Creates the clients that are missing. The creation is idempotent, so an interrupted provisioning is resumed
async fn ensure_clients(context: &Arc<ContextData>, test_run: &GnosisVPNTestRun, resolved: &ResolvedRun, existing: &BTreeSet<String>) -> Result<(), Error> {
    let api: Api<GnosisVPNClient> = Api::namespaced(context.client.clone(), &namespace_of(test_run)?);
    for index in 0..resolved.executions() {
        let name = client_name(&test_run.name_any(), index);
        let Some(client) = build_client(test_run, resolved, index).filter(|_| !existing.contains(&name)) else {
            continue;
        };
        match api.create(&PostParams::default(), &client).await {
            Ok(_) => info!("Created client {name} of GnosisVPNTestRun {}", test_run.name_any()),
            Err(kube::Error::Api(response)) if response.code == 409 => {}
            Err(error) => return Err(error.into()),
        }
    }
    Ok(())
}

/// The clients of the run, as they report. An execution that has ended keeps what was recorded: its machine is powered off, so it is not asked
async fn observe_clients(context: &Arc<ContextData>, namespace: &str, clients: &[GnosisVPNClient], recorded: &[TestExecutionStatus]) -> Vec<ClientObservation> {
    let observations = clients.iter().map(|client| async move {
        let name = client.name_any();
        let ended = recorded
            .iter()
            .find(|execution| execution.name == name && execution.verdict.is_some_and(|verdict| verdict != TestVerdict::Missing));
        let failed = client.status.as_ref().filter(|status| status.phase == GnosisVpnClientPhaseEnum::Failed);
        let client_failure = failed.map(|status| status.message.clone().unwrap_or_else(|| "no message".to_owned()));
        let guest = if let Some(ended) = ended {
            ended.phase.clone().map(|phase| GuestRunState {
                phase,
                exit_code: ended.exit_code,
                failed_phase: None,
            })
        } else if client_failure.is_some() {
            None
        } else {
            match gnosis_vpn_client_vm::find_launcher_pod(&context.client, namespace, &name).await {
                Ok(Some(pod)) => gnosis_vpn_client_guest_agent::run_state(&context.client, namespace, &pod, &name).await.ok(),
                _ => None,
            }
        };
        ClientObservation {
            name,
            identity_name: client.identity_name(),
            client_failure,
            guest,
            recorded: ended.and_then(|ended| ended.verdict),
        }
    });
    futures::future::join_all(observations).await
}

async fn get_scenario(context: &Arc<ContextData>, test_run: &GnosisVPNTestRun) -> Result<Option<GnosisVPNTestScenario>, Error> {
    let api: Api<GnosisVPNTestScenario> = Api::namespaced(context.client.clone(), &namespace_of(test_run)?);
    Ok(api.get_opt(&test_run.spec.scenario_name).await?)
}

/// Reads what the scenario names: the SUT, and the test case and the environment of each one. `Err` says what the user has to fix
async fn resolve(context: &Arc<ContextData>, test_run: &GnosisVPNTestRun, scenario: &GnosisVPNTestScenario) -> Result<Result<ResolvedRun, String>, Error> {
    let namespace = namespace_of(test_run)?;
    let changes = test_run.spec.sut.as_ref();
    let Some(sut_name) = changes.and_then(|sut| sut.name.clone()).or_else(|| scenario.spec.sut.clone()) else {
        return Ok(Err(format!(
            "Neither the run nor the scenario {} names a GnosisVPNSUT: set spec.sut.name in the run or spec.sut in the scenario",
            scenario.name_any()
        )));
    };
    let suts: Api<GnosisVPNSUT> = Api::namespaced(context.client.clone(), &namespace);
    let Some(sut) = suts.get_opt(&sut_name).await? else {
        return Ok(Err(format!("The GnosisVPNSUT {sut_name} does not exist in namespace {namespace}")));
    };
    let sut = merge_sut(&sut.spec, changes);
    if let Err(error) = sut.validate() {
        return Ok(Err(format!("The GnosisVPNSUT {sut_name}, with what the run sets, is invalid: {error}")));
    }
    let cases: Api<GnosisVPNTestCase> = Api::namespaced(context.client.clone(), &namespace);
    let environments: Api<GnosisVPNTestEnvironment> = Api::namespaced(context.client.clone(), &namespace);
    let changes = test_run.spec.test_cases.as_deref().unwrap_or_default();
    if let Some(unknown) = changes.iter().find(|change| !scenario.spec.test_cases.iter().any(|entry| entry.test_case == change.name)) {
        return Ok(Err(format!(
            "spec.testCases of the run names {}, which the scenario {} does not list",
            unknown.name,
            scenario.name_any()
        )));
    }
    let mut test_cases = Vec::new();
    for entry in &scenario.spec.test_cases {
        let Some(test_case) = cases.get_opt(&entry.test_case).await? else {
            return Ok(Err(format!("The GnosisVPNTestCase {} does not exist in namespace {namespace}", entry.test_case)));
        };
        let test_case_spec = merge_test_case(&test_case.spec, changes.iter().find(|change| change.name == entry.test_case));
        if let Err(error) = test_case_spec.validate() {
            return Ok(Err(format!("The GnosisVPNTestCase {} is invalid: {error}", entry.test_case)));
        }
        let Some(environment) = environments.get_opt(&entry.environment).await? else {
            return Ok(Err(format!("The GnosisVPNTestEnvironment {} does not exist in namespace {namespace}", entry.environment)));
        };
        if let Err(error) = environment.spec.validate() {
            return Ok(Err(format!("The GnosisVPNTestEnvironment {} is invalid: {error}", entry.environment)));
        }
        test_cases.push(ResolvedTestCase {
            test_case_name: entry.test_case.clone(),
            test_case: test_case_spec,
            environment_name: entry.environment.clone(),
            environment: environment.spec,
            count: entry.count(),
        });
    }
    Ok(Ok(ResolvedRun {
        scenario_name: scenario.name_any(),
        sut,
        test_cases,
    }))
}

/// Pending: validates the run, and starts provisioning when the pool has room for it
async fn pending(context: &Arc<ContextData>, test_run: &GnosisVPNTestRun) -> Result<Action, Error> {
    let namespace = namespace_of(test_run)?;
    if let Err(error) = test_run.spec.validate() {
        return fail(context, test_run, error.to_string()).await;
    }
    if test_run.name_any().len() > 50 {
        return fail(
            context,
            test_run,
            "The name of the run is too long: it is the prefix of the names of its virtual machines (50 characters at most)".to_owned(),
        )
        .await;
    }
    let Some(scenario) = get_scenario(context, test_run).await? else {
        return fail(
            context,
            test_run,
            format!("The GnosisVPNTestScenario {} does not exist in namespace {namespace}", test_run.spec.scenario_name),
        )
        .await;
    };
    if let Err(error) = scenario.spec.validate() {
        return fail(context, test_run, format!("The GnosisVPNTestScenario {} is invalid: {error}", scenario.name_any())).await;
    }
    let resolved = match resolve(context, test_run, &scenario).await? {
        Ok(resolved) => resolved,
        Err(message) => return fail(context, test_run, message).await,
    };
    let pool_name = resolved.sut.identity_pool_name.clone();
    let replicas = resolved.executions() as usize;
    {
        let _provisioning = PROVISION_LOCK.lock().await;
        let wait_reason = wait_reason(context, test_run, &namespace, &pool_name, replicas).await?;
        if let Some(Err(message)) = &wait_reason {
            return fail(context, test_run, message.clone()).await;
        }
        if let Some(Ok(message)) = wait_reason {
            let mut status = base_status(test_run);
            status.phase = GnosisVpnTestRunPhaseEnum::Pending;
            if status.message.as_deref() != Some(message.as_str()) || test_run.status.is_none() {
                status.message = Some(message);
                patch_status(context, test_run, &status).await?;
            }
            return Ok(Action::requeue(Duration::from_secs(constants::RECONCILE_SHORT_FREQUENCY)));
        }
        let mut status = base_status(test_run);
        status.phase = GnosisVpnTestRunPhaseEnum::Provisioning;
        status.message = None;
        status.identity_pool_name = Some(pool_name);
        status.executions = resolved.planned_executions(&test_run.name_any());
        status.start_time = Some(now());
        patch_status(context, test_run, &status).await?;
    }
    ensure_clients(context, test_run, &resolved, &BTreeSet::new()).await?;
    info!("GnosisVPNTestRun {} started provisioning {replicas} clients", test_run.name_any());
    Ok(Action::requeue(Duration::from_secs(constants::RECONCILE_SHORT_FREQUENCY)))
}

/// `None`: the run can start. `Some(Ok(reason))`: it waits. `Some(Err(reason))`: it can never start
async fn wait_reason(context: &Arc<ContextData>, test_run: &GnosisVPNTestRun, namespace: &str, pool_name: &str, replicas: usize) -> Result<Option<Result<String, String>>, Error> {
    let test_runs: Api<GnosisVPNTestRun> = Api::namespaced(context.client.clone(), namespace);
    let provisioning = test_runs.list(&ListParams::default()).await?.items.into_iter().find(|other| {
        other.name_any() != test_run.name_any()
            && other
                .status
                .as_ref()
                .is_some_and(|status| status.phase == GnosisVpnTestRunPhaseEnum::Provisioning && status.identity_pool_name.as_deref() == Some(pool_name))
    });
    if let Some(other) = provisioning {
        return Ok(Some(Ok(format!("Waiting for the run {} to finish provisioning in the pool {pool_name}", other.name_any()))));
    }
    let pool = context.state.read().await.get_identity_pool(&namespace.to_owned(), &pool_name.to_owned());
    let Some(pool) = pool else {
        return Ok(Some(Ok(format!("The IdentityPool {pool_name} does not exist yet"))));
    };
    let identities = pool.get_pool_identities(context.client.clone()).await?;
    if replicas > identities.len() {
        return Ok(Some(Err(format!("The run needs {replicas} identities and the pool {pool_name} has {}", identities.len()))));
    }
    let ready = identities
        .iter()
        .filter(|identity| identity.status.as_ref().is_some_and(|status| status.phase == IdentityHoprdPhaseEnum::Ready))
        .count();
    if ready < replicas {
        return Ok(Some(Ok(format!("The run needs {replicas} identities and the pool {pool_name} has {ready} ready"))));
    }
    Ok(None)
}

/// Provisioning and Running: creates what is missing, asks the clients and records what they report
async fn observe(context: &Arc<ContextData>, test_run: &GnosisVPNTestRun, current: &GnosisVpnTestRunStatus) -> Result<Action, Error> {
    let namespace = namespace_of(test_run)?;
    let expected = current.executions.len();
    let mut clients = list_clients(context, test_run).await?;
    let existing: BTreeSet<String> = clients.iter().map(ResourceExt::name_any).collect();
    if current.executions.iter().any(|execution| !existing.contains(&execution.name)) {
        // Only what is missing needs the scenario and what it names
        let resolved = match get_scenario(context, test_run).await? {
            Some(scenario) => resolve(context, test_run, &scenario).await?,
            None => Err(format!("The GnosisVPNTestScenario {} was deleted while the run was starting", test_run.spec.scenario_name)),
        };
        match resolved {
            Ok(resolved) => {
                ensure_clients(context, test_run, &resolved, &existing).await?;
                clients = list_clients(context, test_run).await?;
            }
            Err(message) => return fail(context, test_run, format!("{message} while the run was starting")).await,
        }
    }
    let observations = observe_clients(context, &namespace, &clients, &current.executions).await;
    let outcome = evaluate(&observations, expected, seconds_since(current.start_time.as_deref()), &limits_of(&clients));
    let mut status = base_status(test_run);
    status.phase = outcome.phase;
    status.message = outcome.message;
    status.executions = execution_statuses(&current.executions, &observations);
    let finished = outcome.phase.is_finished();
    if finished {
        // An execution that gave no result before the run ended was aborted
        for execution in status.executions.iter_mut().filter(|execution| execution.verdict.is_none()) {
            execution.verdict = Some(TestVerdict::Missing);
        }
    }
    status.summary = Some(TestRunSummary::of(&status.executions, finished));
    if finished && status.completion_time.is_none() {
        status.completion_time = Some(now());
        info!(
            "GnosisVPNTestRun {} ended: {} ({})",
            test_run.name_any(),
            outcome.phase,
            status.summary.as_ref().and_then(|summary| summary.verdict).map_or_else(String::new, |verdict| verdict.to_string())
        );
    }
    // Every status patch triggers a new reconciliation, so it is only patched when it changes
    if status != *current {
        patch_status(context, test_run, &status).await?;
    }
    // As soon as an execution has ended, its machine is powered off, without waiting for the others. Its verdict is recorded first, because
    // a machine that is off cannot be asked. A machine that does not answer is asked again at the next reconciliation
    for client in clients.iter().filter(|client| client.metadata.deletion_timestamp.is_none()) {
        if let Some(verdict) = status.executions.iter().find(|execution| execution.name == client.name_any()).and_then(|execution| execution.verdict) {
            if verdict != TestVerdict::Missing && !keeps_running(client, verdict != TestVerdict::Pass) {
                stop_client(context, &namespace, client).await;
            }
        }
    }
    Ok(Action::requeue(Duration::from_secs(constants::RECONCILE_SHORT_FREQUENCY)))
}

/// Whether the machine of a client stays up when its test has ended, as the run asked for. `OnFailure` keeps the machines whose test did not pass
fn keeps_running(client: &GnosisVPNClient, not_passed: bool) -> bool {
    client.spec.test.as_ref().and_then(|test| test.keep_running).unwrap_or_default().keeps(not_passed)
}

/// Powers off the virtual machine of a client, and says whether it has to be asked again. Its pod is left `Completed` with its logs, and the
/// client moves to `Stopped`, which releases its identity. The machine is not deleted: it goes with the run, after its TTL
async fn stop_client(context: &Arc<ContextData>, namespace: &str, client: &GnosisVPNClient) -> bool {
    let name = client.name_any();
    if client.status.as_ref().is_some_and(|status| status.phase == GnosisVpnClientPhaseEnum::Stopped) {
        return false;
    }
    match gnosis_vpn_client_vm::find_launcher_pod(&context.client, namespace, &name).await {
        Ok(Some(pod)) => {
            if let Err(error) = gnosis_vpn_client_guest_agent::power_off(&context.client, namespace, &pod, &name).await {
                warn!("Could not power off the virtual machine of the client {name}: {error}");
            }
        }
        Ok(None) => {}
        Err(error) => warn!("Could not look for the pod of the client {name}: {error}"),
    }
    true
}

/// Whether the execution of a client did not pass. One that gave no verdict did not either
fn not_passed(status: &GnosisVpnTestRunStatus, client_name: &str) -> bool {
    status.executions.iter().find(|execution| execution.name == client_name).and_then(|execution| execution.verdict) != Some(TestVerdict::Pass)
}

/// Succeeded and Failed: powers off the virtual machines of the clients, except those that the run keeps running (they have to be stopped by hand),
/// and deletes the run after its TTL, and the clients with it
async fn finish(context: &Arc<ContextData>, test_run: &GnosisVPNTestRun, current: &GnosisVpnTestRunStatus) -> Result<Action, Error> {
    let namespace = namespace_of(test_run)?;
    let clients = list_clients(context, test_run).await?;
    let mut stopping = false;
    for client in clients
        .iter()
        .filter(|client| client.metadata.deletion_timestamp.is_none() && !keeps_running(client, not_passed(current, &client.name_any())))
    {
        stopping |= stop_client(context, &namespace, client).await;
    }
    let ttl = get_scenario(context, test_run)
        .await?
        .map_or(crate::gnosis_vpn_test::gnosis_vpn_test_scenario_resource::DEFAULT_TTL_SECONDS_AFTER_FINISHED, |scenario| {
            scenario.spec.ttl_seconds_after_finished()
        });
    let remaining = i64::try_from(ttl).unwrap_or(i64::MAX) - seconds_since(current.completion_time.as_deref());
    if remaining > 0 {
        // A machine that does not answer (it is booting, or has no agent) is asked again, until the TTL deletes it
        let wait = if stopping { constants::RECONCILE_SHORT_FREQUENCY } else { 300 };
        return Ok(Action::requeue(Duration::from_secs(u64::try_from(remaining).unwrap_or(1).clamp(1, wait))));
    }
    let test_run_api: Api<GnosisVPNTestRun> = Api::namespaced(context.client.clone(), &namespace);
    match test_run_api.delete(&test_run.name_any(), &DeleteParams::default()).await {
        Ok(_) | Err(kube::Error::Api(_)) => info!("GnosisVPNTestRun {} deleted after its TTL", test_run.name_any()),
        Err(error) => return Err(error.into()),
    }
    Ok(Action::await_change())
}

async fn reconcile(test_run: Arc<GnosisVPNTestRun>, context: Arc<ContextData>) -> Result<Action, Error> {
    // The clients are owned by the run, so the garbage collector deletes them with it
    if test_run.metadata.deletion_timestamp.is_some() {
        return Ok(Action::await_change());
    }
    let status = test_run.status.clone().unwrap_or_default();
    match status.phase {
        GnosisVpnTestRunPhaseEnum::Pending => pending(&context, &test_run).await,
        GnosisVpnTestRunPhaseEnum::Provisioning | GnosisVpnTestRunPhaseEnum::Running => observe(&context, &test_run, &status).await,
        GnosisVpnTestRunPhaseEnum::Succeeded | GnosisVpnTestRunPhaseEnum::Failed => finish(&context, &test_run, &status).await,
    }
}

async fn reconciler(test_run: Arc<GnosisVPNTestRun>, context: Arc<ContextData>) -> Result<Action, Error> {
    utils::catch_panics("GnosisVPNTestRun", reconcile(test_run, context)).await
}

/// Initialize the controller
pub async fn run(client: Client, context_data: Arc<ContextData>) {
    let test_runs: Api<GnosisVPNTestRun> = Api::all(client.clone());
    let clients: Api<GnosisVPNClient> = Api::all(client.clone());
    Controller::new(test_runs, Config::default())
        .owns(clients, Config::default())
        .shutdown_on_signal()
        .run(reconciler, utils::on_error, context_data)
        .for_each(|reconciliation_result| async move { utils::log_reconciliation_result("GnosisVPNTestRun", reconciliation_result) })
        .await;
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::gnosis_vpn_client::gnosis_vpn_client_resource::{GnosisVpnClientVmSpec, KeepRunning, TelemetrySpec};
    use crate::gnosis_vpn_test::gnosis_vpn_test_run_resource::GnosisVpnTestRunSpec;

    const LIMITS: Limits = Limits {
        install_seconds: 900,
        test_run_seconds: 5000,
    };

    fn guest(phase: &str, exit_code: Option<i64>, failed_phase: Option<&str>) -> Option<GuestRunState> {
        Some(GuestRunState {
            phase: phase.to_owned(),
            exit_code,
            failed_phase: failed_phase.map(str::to_owned),
        })
    }

    fn observation(name: &str, guest: Option<GuestRunState>) -> ClientObservation {
        ClientObservation {
            name: name.to_owned(),
            identity_name: Some("pool-1".to_owned()),
            client_failure: None,
            guest,
            recorded: None,
        }
    }

    #[test]
    fn an_execution_that_ended_keeps_its_recorded_verdict_when_its_machine_no_longer_answers() {
        let mut ended = observation("r-0", None);
        ended.recorded = Some(TestVerdict::Pass);
        assert_eq!(execution_verdict(&ended), Some(TestVerdict::Pass));
        let outcome = evaluate(&[ended.clone(), observation("r-1", guest("testing", None, None))], 2, 60, &LIMITS);
        assert_eq!(outcome.phase, GnosisVpnTestRunPhaseEnum::Running, "the other execution is still testing");
        let outcome = evaluate(&[ended, observation("r-1", guest("succeeded", Some(0), None))], 2, 60, &LIMITS);
        assert_eq!(outcome.phase, GnosisVpnTestRunPhaseEnum::Succeeded);
    }

    #[test]
    fn what_was_recorded_of_an_execution_that_ended_is_not_overwritten() {
        let planned = TestExecutionStatus {
            phase: Some("failed".to_owned()),
            exit_code: Some(1),
            verdict: Some(TestVerdict::Fail),
            identity_name: Some("pool-1".to_owned()),
            ..resolved().planned_executions("run-1")[0].clone()
        };
        let mut off = observation(&planned.name, None);
        off.recorded = Some(TestVerdict::Fail);
        assert_eq!(execution_statuses(std::slice::from_ref(&planned), &[off]), vec![planned]);
    }

    #[test]
    fn only_the_machines_whose_test_did_not_pass_are_kept_on_failure() {
        let mut status = GnosisVpnTestRunStatus {
            executions: resolved().planned_executions("run-1"),
            ..GnosisVpnTestRunStatus::default()
        };
        status.executions[0].verdict = Some(TestVerdict::Pass);
        status.executions[1].verdict = Some(TestVerdict::Fail);
        assert!(!not_passed(&status, &status.executions[0].name));
        assert!(not_passed(&status, &status.executions[1].name));
        assert!(not_passed(&status, &status.executions[2].name), "no verdict is not a pass");
    }

    #[test]
    fn clients_that_do_not_answer_yet_are_provisioning() {
        let verdict = evaluate(&[observation("r-0", None), observation("r-1", guest("installing", None, None))], 2, 60, &LIMITS);
        assert_eq!(verdict.phase, GnosisVpnTestRunPhaseEnum::Provisioning);
        assert_eq!(verdict.message.as_deref(), Some("0 of 2 clients installed"));
    }

    #[test]
    fn missing_clients_keep_the_run_provisioning() {
        let verdict = evaluate(&[observation("r-0", guest("testing", None, None))], 2, 60, &LIMITS);
        assert_eq!(verdict.phase, GnosisVpnTestRunPhaseEnum::Provisioning);
    }

    #[test]
    fn all_clients_past_the_installation_are_running() {
        let verdict = evaluate(
            &[observation("r-0", guest("checking-out", None, None)), observation("r-1", guest("succeeded", Some(0), None))],
            2,
            60,
            &LIMITS,
        );
        assert_eq!(verdict.phase, GnosisVpnTestRunPhaseEnum::Running);
    }

    #[test]
    fn all_clients_succeeded_is_succeeded() {
        let verdict = evaluate(
            &[observation("r-0", guest("succeeded", Some(0), None)), observation("r-1", guest("succeeded", Some(0), None))],
            2,
            60,
            &LIMITS,
        );
        assert_eq!(verdict.phase, GnosisVpnTestRunPhaseEnum::Succeeded);
    }

    #[test]
    fn a_failed_execution_does_not_end_the_run_while_the_others_go_on() {
        let verdict = evaluate(
            &[observation("r-0", guest("testing", None, None)), observation("r-1", guest("failed", Some(7), Some("testing")))],
            2,
            60,
            &LIMITS,
        );
        assert_eq!(verdict.phase, GnosisVpnTestRunPhaseEnum::Running, "every execution gets its own verdict");
    }

    #[test]
    fn when_every_execution_has_ended_one_that_did_not_pass_fails_the_run_with_its_exit_code() {
        let verdict = evaluate(
            &[observation("r-0", guest("succeeded", Some(0), None)), observation("r-1", guest("failed", Some(7), Some("testing")))],
            2,
            60,
            &LIMITS,
        );
        assert_eq!(verdict.phase, GnosisVpnTestRunPhaseEnum::Failed);
        assert_eq!(verdict.message.as_deref(), Some("1 of 2 executions did not pass. Client r-1 failed in testing (exit code 7)"));
    }

    #[test]
    fn a_failed_client_resource_fails_the_run_once_the_others_have_ended() {
        let mut failed = observation("r-0", None);
        failed.client_failure = Some("The identity cannot be locked".to_owned());
        let ended = evaluate(&[failed.clone()], 1, 60, &LIMITS);
        assert_eq!(ended.phase, GnosisVpnTestRunPhaseEnum::Failed);
        assert!(ended.message.is_some_and(|message| message.contains("cannot be locked")));
        let going = evaluate(&[failed, observation("r-1", guest("testing", None, None))], 2, 60, &LIMITS);
        assert_eq!(going.phase, GnosisVpnTestRunPhaseEnum::Running, "an execution that ended counts as installed");
    }

    #[test]
    fn the_limits_fail_a_run_that_does_not_progress() {
        let installing = [observation("r-0", guest("installing", None, None))];
        assert_eq!(evaluate(&installing, 1, 901, &LIMITS).phase, GnosisVpnTestRunPhaseEnum::Failed);
        let testing = [observation("r-0", guest("testing", None, None))];
        assert_eq!(evaluate(&testing, 1, 901, &LIMITS).phase, GnosisVpnTestRunPhaseEnum::Running);
        assert_eq!(evaluate(&testing, 1, 5001, &LIMITS).phase, GnosisVpnTestRunPhaseEnum::Failed);
    }

    #[test]
    fn the_exit_code_of_the_command_gives_the_verdict() {
        let verdict = |guest: Option<GuestRunState>| execution_verdict(&observation("r-0", guest));
        assert_eq!(verdict(guest("succeeded", Some(0), None)), Some(TestVerdict::Pass));
        assert_eq!(verdict(guest("failed", Some(1), Some("testing"))), Some(TestVerdict::Fail));
        assert_eq!(verdict(guest("failed", Some(2), Some("testing"))), Some(TestVerdict::Fail));
        assert_eq!(
            verdict(guest("failed", Some(3), Some("testing"))),
            Some(TestVerdict::Inconclusive),
            "the persona could not run the test"
        );
        assert_eq!(verdict(guest("failed", None, Some("testing"))), Some(TestVerdict::Fail));
    }

    #[test]
    fn an_execution_that_never_reached_its_command_is_inconclusive_and_one_that_goes_on_has_no_verdict() {
        let verdict = |guest: Option<GuestRunState>| execution_verdict(&observation("r-0", guest));
        assert_eq!(verdict(guest("failed", Some(1), Some("installing"))), Some(TestVerdict::Inconclusive));
        assert_eq!(verdict(guest("failed", Some(1), None)), Some(TestVerdict::Inconclusive));
        assert_eq!(verdict(guest("testing", None, None)), None);
        assert_eq!(verdict(None), None);
        let mut failed = observation("r-0", None);
        failed.client_failure = Some("no identity".to_owned());
        assert_eq!(execution_verdict(&failed), Some(TestVerdict::Inconclusive));
    }

    fn resolved() -> ResolvedRun {
        let case = |name: &str| GnosisVpnTestCaseSpec {
            repository: "https://github.com/gnosis/gnosis_vpn-testenv.git".to_owned(),
            git_ref: format!("{name}-ref"),
            command: vec!["scripts/persona.sh".to_owned()],
            args: Some(vec!["--persona".to_owned(), name.to_owned()]),
            timeout_seconds: Some(if name == "basic" { 600 } else { 1200 }),
        };
        ResolvedRun {
            scenario_name: "release-gate".to_owned(),
            sut: GnosisVpnSutSpec {
                identity_pool_name: "piz-palu-prod".to_owned(),
                version: "1.4.2".to_owned(),
                client_memory_max: None,
                env_vars: Some(BTreeMap::from([("RUST_LOG".to_owned(), "debug".to_owned())])),
            },
            test_cases: vec![
                ResolvedTestCase {
                    test_case_name: "basic".to_owned(),
                    test_case: case("basic"),
                    environment_name: "europe-vm-large".to_owned(),
                    environment: GnosisVpnTestEnvironmentSpec {
                        vm: Some(GnosisVpnClientVmSpec {
                            cpu_cores: Some(4),
                            ..Default::default()
                        }),
                        ingress_ports: None,
                        telemetry: Some(TelemetrySpec::default()),
                    },
                    count: 2,
                },
                ResolvedTestCase {
                    test_case_name: "downloader".to_owned(),
                    test_case: case("downloader"),
                    environment_name: "us-vm-small".to_owned(),
                    environment: GnosisVpnTestEnvironmentSpec::default(),
                    count: 1,
                },
            ],
        }
    }

    fn test_run(spec: GnosisVpnTestRunSpec) -> GnosisVPNTestRun {
        let mut test_run = GnosisVPNTestRun::new("run-1", spec);
        test_run.metadata.namespace = Some("core-team".to_owned());
        test_run.metadata.uid = Some("uid-1".to_owned());
        test_run
    }

    fn spec() -> GnosisVpnTestRunSpec {
        GnosisVpnTestRunSpec {
            scenario_name: "release-gate".to_owned(),
            sut: None,
            test_cases: None,
            keep_running: None,
        }
    }

    #[test]
    fn a_run_changes_the_ref_of_a_test_case_and_nothing_else() {
        let base = resolved().test_cases[0].test_case.clone();
        assert_eq!(merge_test_case(&base, None), base);
        let changed = merge_test_case(
            &base,
            Some(&RunTestCaseSpec {
                name: "basic".to_owned(),
                git_ref: Some("my-branch".to_owned()),
            }),
        );
        assert_eq!(changed.git_ref, "my-branch");
        assert_eq!((&changed.command, &changed.args), (&base.command, &base.args));
        assert_eq!(
            merge_test_case(
                &base,
                Some(&RunTestCaseSpec {
                    name: "basic".to_owned(),
                    git_ref: None
                })
            ),
            base
        );
    }

    #[test]
    fn the_executions_are_numbered_through_the_groups_one_after_the_other() {
        let resolved = resolved();
        assert_eq!(resolved.executions(), 3);
        let cases: Vec<Option<&str>> = (0..4).map(|index| resolved.test_case_of(index).map(|entry| entry.test_case_name.as_str())).collect();
        assert_eq!(cases, vec![Some("basic"), Some("basic"), Some("downloader"), None]);
    }

    #[test]
    fn the_planned_executions_name_their_client_their_test_case_and_their_environment() {
        let planned = resolved().planned_executions("run-1");
        let names: Vec<(&str, &str, &str)> = planned
            .iter()
            .map(|execution| (execution.name.as_str(), execution.test_case.as_str(), execution.environment.as_str()))
            .collect();
        assert_eq!(
            names,
            vec![
                ("run-1-0", "basic", "europe-vm-large"),
                ("run-1-1", "basic", "europe-vm-large"),
                ("run-1-2", "downloader", "us-vm-small")
            ]
        );
        assert!(planned.iter().all(|execution| execution.verdict.is_none() && execution.phase.is_none()));
    }

    #[test]
    fn the_run_sets_the_version_and_adds_variables_to_the_sut() {
        let base = resolved().sut;
        assert_eq!(merge_sut(&base, None), base);
        let changed = merge_sut(
            &base,
            Some(&RunSutSpec {
                name: Some("ignored-here".to_owned()),
                version: Some("1.5.1+commit.a7b7984".to_owned()),
                env_vars: Some(BTreeMap::from([("RUST_LOG".to_owned(), "trace".to_owned()), ("RUST_BACKTRACE".to_owned(), "1".to_owned())])),
            }),
        );
        assert_eq!(changed.version, "1.5.1+commit.a7b7984");
        assert_eq!(changed.identity_pool_name, "piz-palu-prod", "the pool is the SUT's");
        let env = changed.env_vars.unwrap_or_default();
        assert_eq!((env.get("RUST_LOG").map(String::as_str), env.get("RUST_BACKTRACE").map(String::as_str)), (Some("trace"), Some("1")));
        let without = merge_sut(
            &GnosisVpnSutSpec { env_vars: None, ..base },
            Some(&RunSutSpec {
                env_vars: Some(BTreeMap::from([("A".to_owned(), "b".to_owned())])),
                ..RunSutSpec::default()
            }),
        );
        assert_eq!(without.env_vars.and_then(|env| env.get("A").cloned()).as_deref(), Some("b"));
    }

    #[test]
    fn a_client_has_the_sut_of_the_run_the_environment_of_its_group_and_its_test_case() {
        let resolved = resolved();
        let client = build_client(&test_run(spec()), &resolved, 2).expect("a client");
        assert_eq!(client.name_any(), "run-1-2");
        assert_eq!(client.namespace().as_deref(), Some("core-team"));
        assert_eq!(client.spec.identity_name, None);
        assert_eq!((client.spec.identity_pool_name.as_str(), client.spec.version.as_str()), ("piz-palu-prod", "1.4.2"));
        assert_eq!(client.spec.env_vars.as_ref().and_then(|env| env.get("RUST_LOG")).map(String::as_str), Some("debug"));
        assert!(client.spec.vm.is_none() && client.spec.telemetry.is_none(), "the environment of the third execution is empty");
        let carried = client.spec.test.clone().expect("a test");
        assert_eq!((carried.git_ref.as_str(), carried.command.as_slice()), ("downloader-ref", ["scripts/persona.sh".to_owned()].as_slice()));
        assert_eq!(carried.args, Some(vec!["--persona".to_owned(), "downloader".to_owned()]));
        assert_eq!(carried.timeout_seconds, Some(1200));
        let env = carried.env.expect("env");
        for (name, value) in [
            ("GVPN_TEST_RUN", "run-1"),
            ("GVPN_TEST_CASE", "downloader"),
            ("GVPN_TEST_ENVIRONMENT", "us-vm-small"),
            ("GVPN_CLIENT_INDEX", "2"),
            ("GVPN_NUM_CLIENTS", "3"),
        ] {
            assert_eq!(env.get(name).map(String::as_str), Some(value), "{name}");
        }
        for (label, value) in [
            (constants::LABEL_TEST_RUN, "run-1"),
            (constants::LABEL_TEST_SCENARIO, "release-gate"),
            (constants::LABEL_TEST_CASE, "downloader"),
            (constants::LABEL_TEST_ENVIRONMENT, "us-vm-small"),
        ] {
            assert_eq!(client.labels().get(label).map(String::as_str), Some(value), "{label}");
        }
    }

    #[test]
    fn the_clients_of_a_group_get_the_environment_of_that_group() {
        let resolved = resolved();
        let first = build_client(&test_run(spec()), &resolved, 0).expect("a client");
        assert_eq!(first.spec.vm.and_then(|vm| vm.cpu_cores), Some(4));
        assert!(first.spec.telemetry.is_some());
        assert!(build_client(&test_run(spec()), &resolved, 3).is_none(), "there is no fourth execution");
    }

    #[test]
    fn a_run_keeps_its_machines_running_as_it_says() {
        let resolved = resolved();
        let keeps = |keep_running: Option<KeepRunning>| {
            build_client(&test_run(GnosisVpnTestRunSpec { keep_running, ..spec() }), &resolved, 0)
                .and_then(|client| client.spec.test)
                .and_then(|test| test.keep_running)
        };
        assert_eq!(keeps(None), None);
        assert_eq!(keeps(Some(KeepRunning::OnFailure)), Some(KeepRunning::OnFailure));
    }

    #[test]
    fn a_machine_is_kept_running_only_when_asked_to() {
        assert!(!KeepRunning::default().keeps(true), "powered off by default, whatever the outcome");
        assert!(!KeepRunning::OnFailure.keeps(false));
        assert!(KeepRunning::OnFailure.keeps(true));
        assert!(KeepRunning::Always.keeps(false));
    }

    #[test]
    fn the_client_is_owned_by_the_run() {
        let owners = build_client(&test_run(spec()), &resolved(), 0).and_then(|client| client.metadata.owner_references).unwrap_or_default();
        assert_eq!(owners.len(), 1);
        assert_eq!((owners[0].kind.as_str(), owners[0].name.as_str(), owners[0].controller), ("GnosisVPNTestRun", "run-1", Some(true)));
    }

    #[test]
    fn the_limits_add_install_the_longest_command_and_margin() {
        let resolved = resolved();
        let clients: Vec<GnosisVPNClient> = (0..3).filter_map(|index| build_client(&test_run(spec()), &resolved, index)).collect();
        let limits = limits_of(&clients);
        assert_eq!(limits.install_seconds, 900);
        assert_eq!(limits.test_run_seconds, 900 + 1200 + 300, "the downloader, 1200 seconds, is the longest");
        assert_eq!(limits_of(&[]).test_run_seconds, 900 + 3600 + 300, "without clients the defaults apply");
    }

    #[test]
    fn the_executions_are_listed_in_the_order_they_were_planned_with_what_their_client_reports() {
        let planned = resolved().planned_executions("run-1");
        let observations = vec![
            observation("run-1-2", guest("succeeded", Some(0), None)),
            observation("run-1-0", guest("failed", Some(1), Some("testing"))),
        ];
        let statuses = execution_statuses(&planned, &observations);
        let listed: Vec<(&str, Option<TestVerdict>, Option<i64>)> = statuses.iter().map(|status| (status.name.as_str(), status.verdict, status.exit_code)).collect();
        assert_eq!(
            listed,
            vec![("run-1-0", Some(TestVerdict::Fail), Some(1)), ("run-1-1", None, None), ("run-1-2", Some(TestVerdict::Pass), Some(0))]
        );
        assert_eq!(statuses[0].test_case, "basic");
        assert_eq!(statuses[2].environment, "us-vm-small");
        assert_eq!(statuses[0].identity_name.as_deref(), Some("pool-1"));
        assert_eq!(statuses[1].identity_name, None, "a client that is not there has no identity");
    }

    #[test]
    fn elapsed_time_is_measured_from_an_rfc3339_timestamp() {
        assert!(seconds_since(Some(&now())) <= 1);
        assert_eq!(seconds_since(None), 0);
        assert!(seconds_since(Some("2020-01-01T00:00:00Z")) > 1_000_000);
    }
}
