use crate::gnosis_vpn_client::gnosis_vpn_client_cloud_init::GVPN_VM_PATH;
use crate::model::Error;
use base64::{engine::general_purpose, Engine as _};
use k8s_openapi::api::core::v1::Pod;
use kube::api::{Api, AttachParams};
use kube::Client;
use serde::Deserialize;
use serde_json::{json, Value};
use std::time::Duration;
use tokio::io::AsyncReadExt;
use tracing::debug;

/// Name of the container of the virt-launcher pod that runs libvirt and the VM process
const COMPUTE_CONTAINER: &str = "compute";
/// Seconds that libvirt waits for the guest agent to answer one command
const AGENT_COMMAND_TIMEOUT_SECONDS: &str = "10";
/// Seconds that a command run in the guest can take before it is given up
const GUEST_EXEC_TIMEOUT_SECONDS: u64 = 30;
/// Exit code of the readiness script when the installation of the client has failed
const READY_EXIT_INSTALL_FAILED: i64 = 3;

/// Output of a command run in the guest
#[derive(Debug, PartialEq, Clone)]
pub struct GuestExecOutput {
    pub exit_code: i64,
    pub stdout: String,
    pub stderr: String,
}

/// State of the guest as reported by the readiness script
#[derive(Debug, PartialEq, Clone)]
pub enum GuestReadiness {
    /// The client is installed, running and reports exit nodes
    Ready,
    /// The installation or the client are not there yet. The reason is for the logs and the status
    NotReady(String),
    /// The installation of the client has failed, so waiting longer is pointless
    InstallFailed,
}

/// State of the run in the guest, as `gvpn-vm status` prints it
#[derive(Debug, PartialEq, Clone, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct GuestRunState {
    /// downloading, installing, ready, warming-up, checking-out, testing, succeeded or failed
    pub phase: String,
    pub exit_code: Option<i64>,
    /// Phase in which the run failed
    pub failed_phase: Option<String>,
}

/// Name that libvirt gives to the domain of a VirtualMachineInstance
pub fn domain_name(namespace: &str, vm_name: &str) -> String {
    format!("{namespace}_{vm_name}")
}

fn exec_request(program: &str, args: &[&str]) -> String {
    json!({ "execute": "guest-exec", "arguments": { "path": program, "arg": args, "capture-output": true } }).to_string()
}

fn exec_status_request(pid: i64) -> String {
    json!({ "execute": "guest-exec-status", "arguments": { "pid": pid } }).to_string()
}

fn parse_return(answer: &str) -> Result<Value, Error> {
    let value: Value = serde_json::from_str(answer.trim())?;
    if let Some(error) = value.get("error") {
        return Err(Error::GuestAgentError(format!("The guest agent returned an error: {error}")));
    }
    value
        .get("return")
        .cloned()
        .ok_or_else(|| Error::GuestAgentError(format!("Unexpected answer of the guest agent: {}", answer.trim())))
}

fn parse_exec_pid(answer: &str) -> Result<i64, Error> {
    parse_return(answer)?
        .get("pid")
        .and_then(Value::as_i64)
        .ok_or_else(|| Error::GuestAgentError(format!("The guest agent did not return the pid of the command: {}", answer.trim())))
}

fn decode_output(value: &Value, key: &str) -> String {
    value
        .get(key)
        .and_then(Value::as_str)
        .and_then(|data| general_purpose::STANDARD.decode(data).ok())
        .map(|bytes| String::from_utf8_lossy(&bytes).into_owned())
        .unwrap_or_default()
}

/// `None` while the command is still running
fn parse_exec_status(answer: &str) -> Result<Option<GuestExecOutput>, Error> {
    let status = parse_return(answer)?;
    if !status.get("exited").and_then(Value::as_bool).unwrap_or(false) {
        return Ok(None);
    }
    Ok(Some(GuestExecOutput {
        // A command killed by a signal has no exit code
        exit_code: status.get("exitcode").and_then(Value::as_i64).unwrap_or(-1),
        stdout: decode_output(&status, "out-data"),
        stderr: decode_output(&status, "err-data"),
    }))
}

/// Runs `virsh qemu-agent-command` in the virt-launcher pod and returns what it prints.
///
/// The guest agent talks to the hypervisor through a virtio device, not through the network of the guest, so this keeps
/// working while the VPN killswitch of the guest drops all its traffic.
async fn agent_command(client: &Client, namespace: &str, pod_name: &str, domain: &str, command: &str) -> Result<String, Error> {
    let pods: Api<Pod> = Api::namespaced(client.clone(), namespace);
    let params = AttachParams::default().container(COMPUTE_CONTAINER).stdin(false).stdout(true).stderr(true);
    let argv = ["virsh", "qemu-agent-command", "--timeout", AGENT_COMMAND_TIMEOUT_SECONDS, domain, command];
    let mut attached = pods.exec(pod_name, argv, &params).await?;
    let missing = |stream: &str| Error::GuestAgentError(format!("Could not attach to the {stream} of the virt-launcher pod {pod_name}"));
    let mut stdout_reader = attached.stdout().ok_or_else(|| missing("stdout"))?;
    let mut stderr_reader = attached.stderr().ok_or_else(|| missing("stderr"))?;
    let status = attached.take_status();
    let (mut stdout, mut stderr) = (String::new(), String::new());
    let (stdout_result, stderr_result) = tokio::join!(stdout_reader.read_to_string(&mut stdout), stderr_reader.read_to_string(&mut stderr));
    stdout_result.map_err(|error| Error::GuestAgentError(format!("Could not read the output of virsh: {error}")))?;
    stderr_result.map_err(|error| Error::GuestAgentError(format!("Could not read the errors of virsh: {error}")))?;
    let status = match status {
        Some(status) => status.await,
        None => None,
    };
    attached
        .join()
        .await
        .map_err(|error| Error::GuestAgentError(format!("virsh did not finish in pod {pod_name}: {error}")))?;
    if status.is_some_and(|status| status.status.as_deref() == Some("Failure")) {
        return Err(Error::GuestAgentError(format!("virsh qemu-agent-command failed in pod {pod_name}: {}", stderr.trim())));
    }
    Ok(stdout)
}

/// Runs a program in the guest through the QEMU guest agent and waits for it to finish
pub async fn guest_exec(client: &Client, namespace: &str, pod_name: &str, domain: &str, program: &str, args: &[&str]) -> Result<GuestExecOutput, Error> {
    let pid = parse_exec_pid(&agent_command(client, namespace, pod_name, domain, &exec_request(program, args)).await?)?;
    let deadline = tokio::time::Instant::now() + Duration::from_secs(GUEST_EXEC_TIMEOUT_SECONDS);
    loop {
        let answer = agent_command(client, namespace, pod_name, domain, &exec_status_request(pid)).await?;
        if let Some(output) = parse_exec_status(&answer)? {
            return Ok(output);
        }
        if tokio::time::Instant::now() >= deadline {
            return Err(Error::GuestAgentError(format!("Timeout waiting for {program} to finish in the guest {domain}")));
        }
        tokio::time::sleep(Duration::from_secs(1)).await;
    }
}

fn readiness_from(output: GuestExecOutput) -> GuestReadiness {
    match output.exit_code {
        0 => GuestReadiness::Ready,
        READY_EXIT_INSTALL_FAILED => GuestReadiness::InstallFailed,
        _ => GuestReadiness::NotReady(output.stderr.trim().to_owned()),
    }
}

/// Runs the readiness script of the guest. A guest that does not answer yet (it is booting, or its agent is not running) is not ready.
pub async fn check_ready(client: &Client, namespace: &str, pod_name: &str, vm_name: &str) -> GuestReadiness {
    let domain = domain_name(namespace, vm_name);
    match guest_exec(client, namespace, pod_name, &domain, "/bin/bash", &[GVPN_VM_PATH, "ready"]).await {
        Ok(output) => readiness_from(output),
        Err(error) => {
            debug!("The guest {domain} does not answer yet: {error}");
            GuestReadiness::NotReady(error.to_string())
        }
    }
}

pub fn parse_run_state(output: &GuestExecOutput) -> Result<GuestRunState, Error> {
    if output.exit_code != 0 {
        return Err(Error::GuestAgentError(format!("gvpn-vm status exited with {}: {}", output.exit_code, output.stderr.trim())));
    }
    Ok(serde_json::from_str(output.stdout.trim())?)
}

/// Asks the guest for the state of its run (`gvpn-vm status`)
pub async fn run_state(client: &Client, namespace: &str, pod_name: &str, vm_name: &str) -> Result<GuestRunState, Error> {
    let domain = domain_name(namespace, vm_name);
    parse_run_state(&guest_exec(client, namespace, pod_name, &domain, "/bin/bash", &[GVPN_VM_PATH, "status"]).await?)
}

/// Powers the guest off. The command only queues the shutdown, so it returns before the guest is down
pub async fn power_off(client: &Client, namespace: &str, pod_name: &str, vm_name: &str) -> Result<(), Error> {
    let domain = domain_name(namespace, vm_name);
    let output = guest_exec(client, namespace, pod_name, &domain, "/bin/systemctl", &["poweroff"]).await?;
    if output.exit_code != 0 {
        return Err(Error::GuestAgentError(format!("systemctl poweroff exited with {}: {}", output.exit_code, output.stderr.trim())));
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn output(exit_code: i64, stdout: &str) -> GuestExecOutput {
        GuestExecOutput {
            exit_code,
            stdout: stdout.to_owned(),
            stderr: "boom".to_owned(),
        }
    }

    #[test]
    fn the_state_of_the_guest_is_parsed() {
        let state = parse_run_state(&output(0, "{\"phase\":\"failed\",\"exitCode\":7,\"failedPhase\":\"testing\"}\n")).expect("valid");
        assert_eq!(
            state,
            GuestRunState {
                phase: "failed".to_owned(),
                exit_code: Some(7),
                failed_phase: Some("testing".to_owned())
            }
        );
        let running = parse_run_state(&output(0, "{\"phase\":\"testing\",\"exitCode\":null,\"failedPhase\":null}")).expect("valid");
        assert_eq!((running.phase.as_str(), running.exit_code), ("testing", None));
    }

    #[test]
    fn a_failing_or_garbled_status_is_an_error() {
        assert!(parse_run_state(&output(1, "")).is_err());
        assert!(parse_run_state(&output(0, "not json")).is_err());
    }

    #[test]
    fn the_domain_is_named_after_the_namespace_and_the_vm() {
        assert_eq!(domain_name("ns", "client-1"), "ns_client-1");
    }

    #[test]
    fn the_exec_request_captures_the_output() {
        let request: Value = serde_json::from_str(&exec_request("/bin/bash", &["/usr/local/bin/x"])).expect("json");
        assert_eq!(request["execute"], "guest-exec");
        assert_eq!(request["arguments"]["path"], "/bin/bash");
        assert_eq!(request["arguments"]["arg"], json!(["/usr/local/bin/x"]));
        assert_eq!(request["arguments"]["capture-output"], true);
    }

    #[test]
    fn the_pid_is_read_from_the_answer() {
        assert_eq!(parse_exec_pid(r#"{"return":{"pid":42}}"#).ok(), Some(42));
        assert!(parse_exec_pid(r#"{"error":{"class":"CommandNotFound","desc":"blocked"}}"#).is_err());
        assert!(parse_exec_pid("not json").is_err());
    }

    #[test]
    fn a_running_command_has_no_status_yet() {
        assert_eq!(parse_exec_status(r#"{"return":{"exited":false}}"#).ok(), Some(None));
    }

    #[test]
    fn a_finished_command_returns_its_exit_code_and_decoded_output() {
        let answer = r#"{"return":{"exited":true,"exitcode":1,"out-data":"b2s=","err-data":"bm90IHJlYWR5Cg=="}}"#;
        let output = parse_exec_status(answer).ok().flatten().expect("finished");
        assert_eq!(
            output,
            GuestExecOutput {
                exit_code: 1,
                stdout: "ok".to_owned(),
                stderr: "not ready\n".to_owned()
            }
        );
    }

    #[test]
    fn readiness_follows_the_exit_code_of_the_script() {
        let output = |exit_code, stderr: &str| GuestExecOutput {
            exit_code,
            stdout: String::new(),
            stderr: stderr.to_owned(),
        };
        assert_eq!(readiness_from(output(0, "")), GuestReadiness::Ready);
        assert_eq!(readiness_from(output(3, "install failed")), GuestReadiness::InstallFailed);
        assert_eq!(readiness_from(output(1, "install not finished\n")), GuestReadiness::NotReady("install not finished".to_owned()));
    }
}
