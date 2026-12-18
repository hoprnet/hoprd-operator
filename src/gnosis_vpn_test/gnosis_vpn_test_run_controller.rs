use crate::gnosis_vpn_client::gnosis_vpn_client_guest_agent::{self, GuestRunState};
use crate::gnosis_vpn_client::gnosis_vpn_client_resource::{GnosisVPNClient, GnosisVpnClientPhaseEnum, GnosisVpnClientTestSpec};
use crate::gnosis_vpn_client::gnosis_vpn_client_vm;
use crate::gnosis_vpn_test::gnosis_vpn_test_run_resource::{GnosisVPNTestRun, GnosisVpnTestRunPhaseEnum, GnosisVpnTestRunStatus, TestRunClientStatus};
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
    /// `None` while the guest does not answer (no pod yet, booting)
    pub guest: Option<GuestRunState>,
}

/// Seconds a run may take
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Limits {
    /// Until all the clients are installed
    pub install_seconds: i64,
    /// Until the run has ended
    pub test_run_seconds: i64,
}

#[derive(Debug, Clone, PartialEq)]
pub struct Verdict {
    pub phase: GnosisVpnTestRunPhaseEnum,
    pub message: Option<String>,
}

fn guest_phase_is_installed(phase: &str) -> bool {
    matches!(phase, "warming-up" | "checking-out" | "testing" | "succeeded")
}

/// The phase of a run that has started provisioning, from what its clients report
pub fn evaluate(observations: &[ClientObservation], replicas: usize, elapsed_seconds: i64, limits: &Limits) -> Verdict {
    let failed = |message: String| Verdict {
        phase: GnosisVpnTestRunPhaseEnum::Failed,
        message: Some(message),
    };
    if let Some(observation) = observations.iter().find(|observation| observation.client_failure.is_some()) {
        return failed(format!("Client {} failed: {}", observation.name, observation.client_failure.as_deref().unwrap_or_default()));
    }
    for observation in observations {
        if let Some(guest) = observation.guest.as_ref().filter(|guest| guest.phase == "failed") {
            let code = guest.exit_code.map_or_else(|| "unknown".to_owned(), |code| code.to_string());
            return failed(format!(
                "Client {} failed in {} (exit code {code})",
                observation.name,
                guest.failed_phase.as_deref().unwrap_or("an unknown phase")
            ));
        }
    }
    let all_present = observations.len() == replicas;
    let guest_phases: Vec<Option<&str>> = observations.iter().map(|observation| observation.guest.as_ref().map(|guest| guest.phase.as_str())).collect();
    if all_present && guest_phases.iter().all(|phase| *phase == Some("succeeded")) {
        return Verdict {
            phase: GnosisVpnTestRunPhaseEnum::Succeeded,
            message: None,
        };
    }
    if all_present && guest_phases.iter().all(|phase| phase.is_some_and(guest_phase_is_installed)) {
        if elapsed_seconds > limits.test_run_seconds {
            return failed(format!("The run did not end after {} minutes", limits.test_run_seconds / 60));
        }
        return Verdict {
            phase: GnosisVpnTestRunPhaseEnum::Running,
            message: None,
        };
    }
    if elapsed_seconds > limits.install_seconds {
        return failed(format!("The clients are not installed after {} minutes", limits.install_seconds / 60));
    }
    let installed = guest_phases.iter().filter(|phase| phase.is_some_and(guest_phase_is_installed)).count();
    Verdict {
        phase: GnosisVpnTestRunPhaseEnum::Provisioning,
        message: Some(format!("{installed} of {replicas} clients installed")),
    }
}

/// The `GnosisVPNClient` of one replica of a run
pub fn build_client(test_run: &GnosisVPNTestRun, scenario: &GnosisVPNTestScenario, index: u32) -> GnosisVPNClient {
    let test_run_name = test_run.name_any();
    let mut spec = scenario.spec.client_spec(&scenario.spec.identity_pool_name, &test_run.spec.client.version);
    let env = BTreeMap::from([
        ("GVPN_TEST_RUN".to_owned(), test_run_name.clone()),
        ("GVPN_CLIENT_INDEX".to_owned(), index.to_string()),
        ("GVPN_NUM_CLIENTS".to_owned(), test_run.spec.replicas().to_string()),
    ]);
    spec.test = Some(GnosisVpnClientTestSpec {
        repository: scenario.spec.test_spec.repository.clone(),
        git_ref: test_run.spec.test_spec.git_ref.clone(),
        command: scenario.spec.test_spec.command.clone(),
        args: Some(scenario.spec.test_spec.args.iter().chain(test_run.spec.test_spec.args.iter()).flatten().cloned().collect()),
        timeout_seconds: Some(test_run.spec.test_spec.timeout_seconds.unwrap_or_else(|| scenario.spec.timeout_seconds())),
        warmup_seconds: Some(scenario.spec.warmup_seconds()),
        env: Some(env),
        keep_running: test_run.spec.client.keep_running.or(scenario.spec.client.keep_running),
    });
    let mut client = GnosisVPNClient::new(&client_name(&test_run_name, index), spec);
    client.metadata.namespace = test_run.namespace();
    client.metadata.labels = Some(BTreeMap::from([
        (constants::LABEL_TEST_RUN.to_owned(), test_run_name),
        (constants::LABEL_TEST_SCENARIO.to_owned(), scenario.name_any()),
    ]));
    // The client is owned by the run: deleting the run deletes its clients, and the clients release their identities
    client.metadata.owner_references = test_run.controller_owner_ref(&()).map(|owner| vec![owner]);
    client
}

/// The limits of a run: installing, the warmup, the command and a margin
pub fn limits_of(test_run: &GnosisVPNTestRun, scenario: &GnosisVPNTestScenario) -> Limits {
    let script_seconds = i64::try_from(test_run.spec.test_spec.timeout_seconds.unwrap_or_else(|| scenario.spec.timeout_seconds())).unwrap_or(i64::MAX / 4);
    Limits {
        install_seconds: constants::GNOSIS_VPN_INSTALL_TIMEOUT_SECONDS,
        test_run_seconds: constants::GNOSIS_VPN_INSTALL_TIMEOUT_SECONDS + i64::from(scenario.spec.warmup_seconds()) + script_seconds + constants::GNOSIS_VPN_TEST_RUN_MARGIN_SECONDS,
    }
}

fn index_of(client_name: &str) -> u32 {
    client_name.rsplit('-').next().and_then(|index| index.parse().ok()).unwrap_or(u32::MAX)
}

fn seconds_since(timestamp: Option<&str>) -> i64 {
    timestamp
        .and_then(|timestamp| timestamp.parse::<Timestamp>().ok())
        .map_or(0, |timestamp| Timestamp::now().as_second() - timestamp.as_second())
}

fn now() -> String {
    Timestamp::now().to_string()
}

fn client_statuses(observations: &[ClientObservation]) -> Vec<TestRunClientStatus> {
    let mut statuses: Vec<TestRunClientStatus> = observations
        .iter()
        .map(|observation| TestRunClientStatus {
            name: observation.name.clone(),
            identity_name: observation.identity_name.clone(),
            phase: observation.guest.as_ref().map(|guest| guest.phase.clone()),
            exit_code: observation.guest.as_ref().and_then(|guest| guest.exit_code),
        })
        .collect();
    statuses.sort_by_key(|status| index_of(&status.name));
    statuses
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
async fn ensure_clients(context: &Arc<ContextData>, test_run: &GnosisVPNTestRun, scenario: &GnosisVPNTestScenario) -> Result<(), Error> {
    let api: Api<GnosisVPNClient> = Api::namespaced(context.client.clone(), &namespace_of(test_run)?);
    let existing: BTreeSet<String> = list_clients(context, test_run).await?.iter().map(ResourceExt::name_any).collect();
    for index in 0..test_run.spec.replicas() {
        if existing.contains(&client_name(&test_run.name_any(), index)) {
            continue;
        }
        match api.create(&PostParams::default(), &build_client(test_run, scenario, index)).await {
            Ok(_) => info!("Created client {} of GnosisVPNTestRun {}", client_name(&test_run.name_any(), index), test_run.name_any()),
            Err(kube::Error::Api(response)) if response.code == 409 => {}
            Err(error) => return Err(error.into()),
        }
    }
    Ok(())
}

async fn observe_clients(context: &Arc<ContextData>, namespace: &str, clients: &[GnosisVPNClient]) -> Vec<ClientObservation> {
    let observations = clients.iter().map(|client| async move {
        let name = client.name_any();
        let failed = client.status.as_ref().filter(|status| status.phase == GnosisVpnClientPhaseEnum::Failed);
        let client_failure = failed.map(|status| status.message.clone().unwrap_or_else(|| "no message".to_owned()));
        let guest = if client_failure.is_some() {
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
        }
    });
    futures::future::join_all(observations).await
}

async fn get_scenario(context: &Arc<ContextData>, test_run: &GnosisVPNTestRun) -> Result<Option<GnosisVPNTestScenario>, Error> {
    let api: Api<GnosisVPNTestScenario> = Api::namespaced(context.client.clone(), &namespace_of(test_run)?);
    Ok(api.get_opt(&test_run.spec.scenario_name).await?)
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
    let pool_name = scenario.spec.identity_pool_name.clone();
    let replicas = test_run.spec.replicas() as usize;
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
        status.start_time = Some(now());
        patch_status(context, test_run, &status).await?;
    }
    ensure_clients(context, test_run, &scenario).await?;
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
    let Some(scenario) = get_scenario(context, test_run).await? else {
        return fail(
            context,
            test_run,
            format!("The GnosisVPNTestScenario {} was deleted while the run was starting", test_run.spec.scenario_name),
        )
        .await;
    };
    ensure_clients(context, test_run, &scenario).await?;
    let clients = list_clients(context, test_run).await?;
    let observations = observe_clients(context, &namespace, &clients).await;
    let verdict = evaluate(
        &observations,
        test_run.spec.replicas() as usize,
        seconds_since(current.start_time.as_deref()),
        &limits_of(test_run, &scenario),
    );
    let mut status = base_status(test_run);
    status.phase = verdict.phase;
    status.message = verdict.message;
    status.clients = client_statuses(&observations);
    if verdict.phase.is_finished() && status.completion_time.is_none() {
        status.completion_time = Some(now());
        info!("GnosisVPNTestRun {} ended: {}", test_run.name_any(), verdict.phase);
    }
    // Every status patch triggers a new reconciliation, so it is only patched when it changes
    if status != *current {
        patch_status(context, test_run, &status).await?;
    }
    Ok(Action::requeue(Duration::from_secs(constants::RECONCILE_SHORT_FREQUENCY)))
}

/// Whether a client of a finished run is kept running, as its test asked for
fn keeps_running(client: &GnosisVPNClient, run_failed: bool) -> bool {
    client.spec.test.as_ref().and_then(|test| test.keep_running).unwrap_or_default().keeps(run_failed)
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

/// Succeeded and Failed: powers off the virtual machines of the clients, except those that the run keeps running (they have to be stopped by hand),
/// and deletes the run after its TTL, and the clients with it
async fn finish(context: &Arc<ContextData>, test_run: &GnosisVPNTestRun, current: &GnosisVpnTestRunStatus) -> Result<Action, Error> {
    let namespace = namespace_of(test_run)?;
    let clients = list_clients(context, test_run).await?;
    let run_failed = current.phase == GnosisVpnTestRunPhaseEnum::Failed;
    let mut stopping = false;
    for client in clients.iter().filter(|client| client.metadata.deletion_timestamp.is_none() && !keeps_running(client, run_failed)) {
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
    use crate::gnosis_vpn_client::gnosis_vpn_client_resource::KeepRunning;
    use crate::gnosis_vpn_test::gnosis_vpn_test_run_resource::{GnosisVpnTestRunSpec, RunClientSpec, RunTestSpec};
    use crate::gnosis_vpn_test::gnosis_vpn_test_scenario_resource::{GnosisVpnTestScenarioSpec, ScenarioClientSpec, ScenarioTestSpec, WarmupSpec};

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
        }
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
            &[observation("r-0", guest("warming-up", None, None)), observation("r-1", guest("succeeded", Some(0), None))],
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
    fn one_failed_command_fails_the_run_with_its_exit_code() {
        let verdict = evaluate(
            &[observation("r-0", guest("testing", None, None)), observation("r-1", guest("failed", Some(7), Some("testing")))],
            2,
            60,
            &LIMITS,
        );
        assert_eq!(verdict.phase, GnosisVpnTestRunPhaseEnum::Failed);
        assert_eq!(verdict.message.as_deref(), Some("Client r-1 failed in testing (exit code 7)"));
    }

    #[test]
    fn a_failed_client_resource_fails_the_run() {
        let mut failed = observation("r-0", None);
        failed.client_failure = Some("The identity cannot be locked".to_owned());
        let verdict = evaluate(&[failed], 1, 60, &LIMITS);
        assert_eq!(verdict.phase, GnosisVpnTestRunPhaseEnum::Failed);
        assert!(verdict.message.is_some_and(|message| message.contains("cannot be locked")));
    }

    #[test]
    fn the_limits_fail_a_run_that_does_not_progress() {
        let installing = [observation("r-0", guest("installing", None, None))];
        assert_eq!(evaluate(&installing, 1, 901, &LIMITS).phase, GnosisVpnTestRunPhaseEnum::Failed);
        let testing = [observation("r-0", guest("testing", None, None))];
        assert_eq!(evaluate(&testing, 1, 901, &LIMITS).phase, GnosisVpnTestRunPhaseEnum::Running);
        assert_eq!(evaluate(&testing, 1, 5001, &LIMITS).phase, GnosisVpnTestRunPhaseEnum::Failed);
    }

    fn scenario() -> GnosisVPNTestScenario {
        let mut scenario = GnosisVPNTestScenario::new(
            "persona",
            GnosisVpnTestScenarioSpec {
                identity_pool_name: "piz-palu-prod".to_owned(),
                client: ScenarioClientSpec::default(),
                test_spec: ScenarioTestSpec {
                    repository: "https://github.com/gnosis/gnosis_vpn-testenv.git".to_owned(),
                    warmup: Some(WarmupSpec { seconds: Some(30) }),
                    command: vec!["scripts/persona.sh".to_owned()],
                    args: Some(vec!["--persona".to_owned(), "basic".to_owned()]),
                    timeout_seconds: Some(600),
                },
                ttl_seconds_after_finished: None,
            },
        );
        scenario.metadata.namespace = Some("core-team".to_owned());
        scenario
    }

    fn test_run(spec: GnosisVpnTestRunSpec) -> GnosisVPNTestRun {
        let mut test_run = GnosisVPNTestRun::new("run-1", spec);
        test_run.metadata.namespace = Some("core-team".to_owned());
        test_run.metadata.uid = Some("uid-1".to_owned());
        test_run
    }

    fn spec() -> GnosisVpnTestRunSpec {
        GnosisVpnTestRunSpec {
            scenario_name: "persona".to_owned(),
            test_spec: RunTestSpec {
                git_ref: "feat/x".to_owned(),
                args: None,
                timeout_seconds: None,
            },
            client: RunClientSpec {
                version: "1.4.2".to_owned(),
                replicas: Some(3),
                keep_running: None,
            },
        }
    }

    #[test]
    fn a_run_keeps_its_machines_running_as_the_run_or_else_the_scenario_says() {
        let mut scenario = scenario();
        let mut run_spec = spec();
        assert_eq!(build_client(&test_run(run_spec.clone()), &scenario, 0).spec.test.expect("test").keep_running, None);
        scenario.spec.client.keep_running = Some(KeepRunning::Always);
        assert_eq!(build_client(&test_run(run_spec.clone()), &scenario, 0).spec.test.expect("test").keep_running, Some(KeepRunning::Always));
        run_spec.client.keep_running = Some(KeepRunning::OnFailure);
        assert_eq!(build_client(&test_run(run_spec), &scenario, 0).spec.test.expect("test").keep_running, Some(KeepRunning::OnFailure));
    }

    #[test]
    fn a_machine_is_kept_running_only_when_asked_to() {
        assert!(!KeepRunning::default().keeps(true), "powered off by default, whatever the outcome");
        assert!(!KeepRunning::OnFailure.keeps(false));
        assert!(KeepRunning::OnFailure.keeps(true));
        assert!(KeepRunning::Always.keeps(false));
    }

    #[test]
    fn a_client_carries_the_scenario_the_ref_and_version_of_the_run_and_its_position() {
        let client = build_client(&test_run(spec()), &scenario(), 2);
        assert_eq!(client.name_any(), "run-1-2");
        assert_eq!(client.namespace().as_deref(), Some("core-team"));
        assert_eq!(client.spec.identity_name, None);
        assert_eq!((client.spec.identity_pool_name.as_str(), client.spec.version.as_str()), ("piz-palu-prod", "1.4.2"));
        let carried = client.spec.test.clone().expect("a test");
        assert_eq!((carried.git_ref.as_str(), carried.command.as_slice()), ("feat/x", ["scripts/persona.sh".to_owned()].as_slice()));
        assert_eq!(carried.args, Some(vec!["--persona".to_owned(), "basic".to_owned()]));
        assert_eq!((carried.timeout_seconds, carried.warmup_seconds), (Some(600), Some(30)));
        let env = carried.env.expect("env");
        assert_eq!(env.get("GVPN_TEST_RUN").map(String::as_str), Some("run-1"));
        assert_eq!(env.get("GVPN_CLIENT_INDEX").map(String::as_str), Some("2"));
        assert_eq!(env.get("GVPN_NUM_CLIENTS").map(String::as_str), Some("3"));
        assert_eq!(client.labels().get(constants::LABEL_TEST_RUN).map(String::as_str), Some("run-1"));
        assert_eq!(client.labels().get(constants::LABEL_TEST_SCENARIO).map(String::as_str), Some(scenario().name_any().as_str()));
    }

    #[test]
    fn the_arguments_of_the_run_follow_those_of_the_scenario_and_its_timeout_replaces_the_one_of_the_scenario() {
        let extended = GnosisVpnTestRunSpec {
            test_spec: RunTestSpec {
                git_ref: "feat/x".to_owned(),
                args: Some(vec!["--duration".to_owned(), "5m".to_owned()]),
                timeout_seconds: Some(60),
            },
            ..spec()
        };
        let carried = build_client(&test_run(extended), &scenario(), 0).spec.test.expect("a test");
        assert_eq!(carried.args, Some(["--persona", "basic", "--duration", "5m"].map(str::to_owned).to_vec()));
        assert_eq!(carried.timeout_seconds, Some(60));
    }

    #[test]
    fn the_client_is_owned_by_the_run() {
        let owners = build_client(&test_run(spec()), &scenario(), 0).metadata.owner_references.unwrap_or_default();
        assert_eq!(owners.len(), 1);
        assert_eq!((owners[0].kind.as_str(), owners[0].name.as_str(), owners[0].controller), ("GnosisVPNTestRun", "run-1", Some(true)));
    }

    #[test]
    fn the_limits_add_install_warmup_command_and_margin() {
        let limits = limits_of(&test_run(spec()), &scenario());
        assert_eq!(limits.install_seconds, 900);
        assert_eq!(limits.test_run_seconds, 900 + 30 + 600 + 300);
    }

    #[test]
    fn the_clients_are_listed_by_their_index_not_by_name() {
        let observations: Vec<ClientObservation> = ["r-10", "r-2", "r-0"].iter().map(|name| observation(name, None)).collect();
        let names: Vec<String> = client_statuses(&observations).into_iter().map(|status| status.name).collect();
        assert_eq!(names, vec!["r-0", "r-2", "r-10"]);
    }

    #[test]
    fn elapsed_time_is_measured_from_an_rfc3339_timestamp() {
        assert!(seconds_since(Some(&now())) <= 1);
        assert_eq!(seconds_since(None), 0);
        assert!(seconds_since(Some("2020-01-01T00:00:00Z")) > 1_000_000);
    }
}
