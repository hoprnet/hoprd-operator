use crate::gnosis_vpn_client::gnosis_vpn_client_resource::{GnosisVPNClient, GnosisVpnClientSpec, GnosisVpnClientVmSpec, IngressPort, KeepRunning};
use crate::model::Error;
use kube::CustomResource;
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;

/// Most clients (virtual machines) a test may ask for
pub const MAX_REPLICAS: u32 = 50;
/// Longest a test may run, in seconds (one day)
pub const MAX_TIMEOUT_SECONDS: u64 = 86_400;
/// Longest the warmup may take, in seconds
pub const MAX_WARMUP_SECONDS: u32 = 3_600;
/// Most arguments a test may get, and the longest one
pub const MAX_ARGS: usize = 64;
pub const MAX_ARG_LENGTH: usize = 1024;

pub const DEFAULT_REPLICAS: u32 = 1;
pub const DEFAULT_TIMEOUT_SECONDS: u64 = 3_600;
pub const DEFAULT_WARMUP_SECONDS: u32 = 15;
pub const DEFAULT_TTL_SECONDS_AFTER_FINISHED: u64 = 3_600;

/// Specification (`spec`) of the `GnosisVPNTestScenario` resource: the scenario of an end to end test of the Gnosis VPN client. Like a Job template, it
/// runs nothing by itself: each `GnosisVPNTestRun` that names it is one execution.
///
/// The scenario holds what does not change between executions. The version of the client, the revision of the repository and the number of
/// clients are set by each run.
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
    /// Name of the `IdentityPool`, in the same namespace, the identities are taken from. It also sets the network of the clients
    pub identity_pool_name: String,
    /// The Gnosis VPN client of each virtual machine (its identity is picked by the operator). All its fields are optional
    #[serde(default)]
    pub client: ScenarioClientSpec,
    /// What is run in every client: the repository, the warmup and the command
    pub test_spec: ScenarioTestSpec,
    /// Seconds after which a finished `GnosisVPNTestRun` is deleted (and with it its clients, if any is left). Defaults to 3600
    pub ttl_seconds_after_finished: Option<u64>,
}

/// What of a `GnosisVPNClient` a scenario sets: all but the identity, which the operator picks, and the version, which each run sets
#[derive(Serialize, Deserialize, Debug, PartialEq, Clone, JsonSchema, Default)]
#[serde(rename_all = "camelCase")]
pub struct ScenarioClientSpec {
    /// Memory limit of the Gnosis VPN client service inside the guest, e.g. `2G`. No limit when it is not set
    pub client_memory_max: Option<String>,
    /// Size and image of the virtual machine
    pub vm: Option<GnosisVpnClientVmSpec>,
    /// Ports that accept ingress traffic from anywhere
    pub ingress_ports: Option<Vec<IngressPort>>,
    /// Whether the virtual machine keeps running after the test has ended (`Never`, `OnFailure` or `Always`), so a developer can still send commands to
    /// the guest. Defaults to `Never`: it is powered off, and its pod stays `Completed` with its logs. The run can set it as well
    pub keep_running: Option<KeepRunning>,
    /// Environment variables of the Gnosis VPN client service, such as `OTEL_EXPORTER_OTLP_ENDPOINT` to make it export its metrics. Every run of the
    /// scenario gets them
    pub env_vars: Option<BTreeMap<String, String>>,
}

/// The test of a scenario
#[derive(Serialize, Deserialize, Debug, PartialEq, Clone, JsonSchema)]
#[serde(rename_all = "camelCase")]
pub struct ScenarioTestSpec {
    /// Git repository of the test, an `https://` URL. The revision (`ref`) is set by each run
    pub repository: String,
    /// Time given to the clients to settle after they are Ready and before the test starts. Defaults to waiting 15 seconds
    pub warmup: Option<WarmupSpec>,
    /// What is run, as a list like the `command` of a container: the first element is an executable of the repository (a path with a `/`,
    /// relative to its root, such as `scripts/test.sh`) or a command of the guest (`nix`), and the rest are its first arguments, such as
    /// `["nix", "develop", "-c", "just", "run-e2e"]`
    pub command: Vec<String>,
    /// Arguments added after the command. The arguments of the run are added after them
    pub args: Option<Vec<String>>,
    /// Seconds the command may take in each client before it is cut. Defaults to 3600
    pub timeout_seconds: Option<u64>,
}

/// The warmup phase. For now it only waits; later it will run a probe of the client.
#[derive(Serialize, Deserialize, Debug, PartialEq, Clone, JsonSchema, Default)]
#[serde(rename_all = "camelCase")]
pub struct WarmupSpec {
    /// Seconds to wait. Defaults to 15, `0` skips the warmup
    pub seconds: Option<u32>,
}

/// A git repository URL: `https://`, a host and a path, and nothing that could carry a credential or be read as an option
pub fn validate_repository(repository: &str) -> Result<(), Error> {
    let rest = repository.strip_prefix("https://").unwrap_or("");
    let valid_characters = repository.chars().all(|c| c.is_ascii_alphanumeric() || "-._~/:".contains(c));
    let (host, path) = rest.split_once('/').unwrap_or((rest, ""));
    if !valid_characters || host.is_empty() || host.contains('@') || path.is_empty() || repository.len() > 200 || repository.contains("..") {
        return Err(Error::UserInputError(format!(
            "Invalid spec.testSpec.repository '{repository}': use an https:// URL with a host and a path, no credentials"
        )));
    }
    Ok(())
}

/// A branch, tag or commit name. It cannot start with `-` (it would be an option of git) and has no `..`
pub fn validate_git_ref(git_ref: &str) -> Result<(), Error> {
    let valid_characters = git_ref.chars().all(|c| c.is_ascii_alphanumeric() || "._/-+".contains(c));
    if git_ref.is_empty() || git_ref.len() > 200 || !valid_characters || git_ref.starts_with('-') || git_ref.contains("..") {
        return Err(Error::UserInputError(format!(
            "Invalid git ref '{git_ref}': letters, digits and . _ / - +, not starting with '-' and without '..'"
        )));
    }
    Ok(())
}

/// The command of a test: not empty. Its first element is a repository path or a guest command, and the rest are arguments
pub fn validate_command(command: &[String]) -> Result<(), Error> {
    let Some((executable, arguments)) = command.split_first() else {
        return Err(Error::UserInputError("Invalid spec.testSpec.command: it needs at least the executable".to_owned()));
    };
    validate_executable(executable)?;
    validate_args(arguments)
}

/// A repository path or a guest command: relative, without `..`, and plain characters
fn validate_executable(command: &str) -> Result<(), Error> {
    let valid_characters = command.chars().all(|c| c.is_ascii_alphanumeric() || "._/-".contains(c));
    let escapes = command.split('/').any(|part| part == ".." || part.is_empty());
    if command.is_empty() || command.len() > 200 || !valid_characters || command.starts_with('-') || escapes {
        return Err(Error::UserInputError(format!(
            "Invalid spec.testSpec.command '{command}': the first element is a repository path or a command name, with letters, digits and . _ / -"
        )));
    }
    Ok(())
}

pub fn validate_args(args: &[String]) -> Result<(), Error> {
    if args.len() > MAX_ARGS {
        return Err(Error::UserInputError(format!("Too many arguments ({}): at most {MAX_ARGS}", args.len())));
    }
    for arg in args {
        if arg.len() > MAX_ARG_LENGTH || arg.contains('\0') {
            return Err(Error::UserInputError(format!("An argument is longer than {MAX_ARG_LENGTH} bytes or has a NUL character")));
        }
    }
    Ok(())
}

impl GnosisVpnTestScenarioSpec {
    pub fn warmup_seconds(&self) -> u32 {
        self.test_spec.warmup.as_ref().and_then(|warmup| warmup.seconds).unwrap_or(DEFAULT_WARMUP_SECONDS)
    }

    pub fn timeout_seconds(&self) -> u64 {
        self.test_spec.timeout_seconds.unwrap_or(DEFAULT_TIMEOUT_SECONDS)
    }

    pub fn ttl_seconds_after_finished(&self) -> u64 {
        self.ttl_seconds_after_finished.unwrap_or(DEFAULT_TTL_SECONDS_AFTER_FINISHED)
    }

    /// Checks the fields that the schema of the CRD cannot check
    pub fn validate(&self) -> Result<(), Error> {
        validate_repository(&self.test_spec.repository)?;
        validate_command(&self.test_spec.command)?;
        validate_args(self.test_spec.args.as_deref().unwrap_or_default())?;
        if !(1..=MAX_TIMEOUT_SECONDS).contains(&self.timeout_seconds()) {
            return Err(Error::UserInputError(format!("spec.testSpec.timeoutSeconds must be between 1 and {MAX_TIMEOUT_SECONDS}")));
        }
        if self.warmup_seconds() > MAX_WARMUP_SECONDS {
            return Err(Error::UserInputError(format!("spec.testSpec.warmup.seconds must be at most {MAX_WARMUP_SECONDS}")));
        }
        // The rest of the client (memory, ports) is checked as a client: it is the same data. The version is the run's, any valid one does here
        GnosisVPNClient::new("validation", self.client_spec("pool", "snapshot")).validate()
    }

    /// The `GnosisVPNClient` spec of one replica, with the version of the run. The client picks its own identity
    pub fn client_spec(&self, identity_pool_name: &str, version: &str) -> GnosisVpnClientSpec {
        GnosisVpnClientSpec {
            identity_pool_name: identity_pool_name.to_owned(),
            identity_name: None,
            version: version.to_owned(),
            client_memory_max: self.client.client_memory_max.clone(),
            vm: self.client.vm.clone(),
            ingress_ports: self.client.ingress_ports.clone(),
            test: None,
            env_vars: self.client.env_vars.clone(),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn spec() -> GnosisVpnTestScenarioSpec {
        GnosisVpnTestScenarioSpec {
            identity_pool_name: "piz-palu-prod".to_owned(),
            client: ScenarioClientSpec::default(),
            test_spec: ScenarioTestSpec {
                repository: "https://github.com/gnosis/gnosis_vpn-testenv.git".to_owned(),
                warmup: None,
                command: vec!["scripts/gvpn-e2e/persona-run.sh".to_owned()],
                args: Some(vec!["--persona".to_owned(), "tourist".to_owned()]),
                timeout_seconds: None,
            },
            ttl_seconds_after_finished: None,
        }
    }

    #[test]
    fn a_valid_test_passes() {
        assert!(spec().validate().is_ok());
    }

    #[test]
    fn the_defaults_are_one_replica_a_15_second_warmup_one_hour_and_one_hour_of_ttl() {
        let spec = spec();
        assert_eq!((spec.warmup_seconds(), spec.timeout_seconds(), spec.ttl_seconds_after_finished()), (15, 3600, 3600));
    }

    #[test]
    fn a_warmup_of_zero_seconds_is_allowed_and_means_no_wait() {
        let mut spec = spec();
        spec.test_spec.warmup = Some(WarmupSpec { seconds: Some(0) });
        assert!(spec.validate().is_ok());
        assert_eq!(spec.warmup_seconds(), 0);
    }

    #[test]
    fn the_repository_is_an_https_url_without_credentials() {
        for bad in [
            "http://github.com/a/b",
            "git@github.com:a/b.git",
            "https://user:pw@github.com/a/b",
            "https://github.com",
            "https:///a/b",
            "https://github.com/a/../b",
            "https://github.com/a b",
            "--upload-pack=x",
            "",
        ] {
            assert!(validate_repository(bad).is_err(), "{bad} should be refused");
        }
        assert!(validate_repository("https://github.com/gnosis/gnosis_vpn-testenv.git").is_ok());
    }

    #[test]
    fn a_ref_cannot_be_an_option_of_git() {
        for bad in ["", "-x", "--upload-pack=x", "a..b", "a b", "a;b", "$(id)"] {
            assert!(validate_git_ref(bad).is_err(), "{bad} should be refused");
        }
        for good in ["main", "feat/x-1", "v1.2.3", "1.4.2+pr.12", "0123456789abcdef0123456789abcdef01234567"] {
            assert!(validate_git_ref(good).is_ok(), "{good} should pass");
        }
    }

    #[test]
    fn the_command_stays_inside_the_repository() {
        for bad in ["", "/etc/passwd", "../x.sh", "a/../x.sh", "a//x.sh", "a/", "-x.sh", "a b.sh", "a;b.sh"] {
            assert!(validate_command(&[bad.to_owned()]).is_err(), "{bad} should be refused");
        }
        assert!(validate_command(&["scripts/gvpn-e2e/persona-run.sh".to_owned()]).is_ok());
    }

    #[test]
    fn the_command_is_an_executable_followed_by_arguments() {
        let words = |words: &[&str]| words.iter().map(|word| (*word).to_owned()).collect::<Vec<_>>();
        assert!(validate_command(&words(&["nix", "develop", "-c", "just", "run-e2e"])).is_ok());
        assert!(validate_command(&[]).is_err(), "an empty command is refused");
        assert!(validate_command(&words(&["-c", "nix"])).is_err(), "the first element is the executable, not an option");
        assert!(validate_command(&words(&["nix", "a\0b"])).is_err(), "the arguments are checked like the args");
    }

    #[test]
    fn arguments_are_limited_in_number_and_size() {
        assert!(validate_args(&vec!["x".to_owned(); MAX_ARGS]).is_ok());
        assert!(validate_args(&vec!["x".to_owned(); MAX_ARGS + 1]).is_err());
        assert!(validate_args(&["x".repeat(MAX_ARG_LENGTH + 1)]).is_err());
        assert!(validate_args(&["a\0b".to_owned()]).is_err());
    }

    #[test]
    fn timeout_and_warmup_are_bounded() {
        let mut test = spec();
        test.test_spec.timeout_seconds = Some(0);
        assert!(test.validate().is_err());
        test.test_spec.timeout_seconds = Some(MAX_TIMEOUT_SECONDS + 1);
        assert!(test.validate().is_err());
        test.test_spec.timeout_seconds = None;
        test.test_spec.warmup = Some(WarmupSpec {
            seconds: Some(MAX_WARMUP_SECONDS + 1),
        });
        assert!(test.validate().is_err());
    }

    #[test]
    fn the_client_is_validated_as_a_client() {
        let mut test = spec();
        test.client.vm = Some(GnosisVpnClientVmSpec {
            memory: Some("lots".to_owned()),
            ..Default::default()
        });
        assert!(test.validate().is_err());
    }

    #[test]
    fn the_client_spec_of_a_replica_has_the_pool_the_version_of_the_run_and_leaves_the_identity_to_the_client() {
        let mut test = spec();
        test.client.env_vars = Some(BTreeMap::from([("RUST_LOG".to_owned(), "debug".to_owned())]));
        let client = test.client_spec("piz-palu-prod", "1.4.2");
        assert_eq!(
            (client.identity_pool_name.as_str(), client.identity_name.as_deref(), client.version.as_str()),
            ("piz-palu-prod", None, "1.4.2")
        );
        assert_eq!(client.env_vars.as_ref().and_then(|env| env.get("RUST_LOG")).map(String::as_str), Some("debug"));
    }
}
