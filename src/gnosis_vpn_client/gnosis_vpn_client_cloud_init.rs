use crate::constants;
use crate::gnosis_vpn_test::gnosis_vpn_test_case_resource::{validate_args, validate_command, validate_git_ref, validate_repository};
use crate::model::Error;
use serde_json::{json, Value};

/// Single entrypoint of the guest, baked in the VM image (images/gnosis-vpn-client-vm): `run`, `ready` and `status`
pub const GVPN_VM_PATH: &str = "/opt/gnosisvpn/gvpn-vm";
/// Inputs of the entrypoint, written by the user-data: the installation and, when the client has a test, the test
pub const VM_ENV_PATH: &str = "/etc/gnosisvpn/vm.env";
/// `NAME=value` lines for the environment of the client service (`spec.envVars`). It is the operator's own file: the package owns
/// `gnosisvpn.env` and `gnosisvpn-dynamic.env`, and its postinstall rewrites the second one
pub const CLIENT_ENV_PATH: &str = "/etc/gnosisvpn/client.env";
/// Drop-in of the service unit that loads `CLIENT_ENV_PATH`. A drop-in is read after the unit file, so its variables win over those of the
/// `EnvironmentFile` lines of the package, and nothing has to be merged into them
pub const CLIENT_ENV_DROP_IN_PATH: &str = "/etc/systemd/system/gnosisvpn.service.d/10-client-env.conf";
/// Starts the entrypoint as a transient systemd unit instead of running it in the `runcmd` itself. Why:
/// - cloud-init finishes in seconds. A direct call keeps `cloud-final.service` (and `cloud-init status --wait`) busy for the whole install and test, up to hours
/// - the run has its own cgroup, so it and its children (the log forwarder) do not depend on the lifetime of the cloud-init stage
/// - `systemctl status gvpn-vm` and `journalctl -u gvpn-vm` show the run, and the output goes to the serial console (the log of the virt-launcher pod)
/// - the image needs no unit file: the whole behaviour is in `gvpn-vm`
///
/// `--no-block` is needed because the unit is ordered after `cloud-final.service`, the stage that this command belongs to
const START_COMMAND: &str = "systemd-run --no-block --unit=gvpn-vm --property=After=cloud-final.service --property=After=network-online.target --property=Wants=network-online.target --property=StandardOutput=journal+console --property=StandardError=inherit /opt/gnosisvpn/gvpn-vm run";

/// Everything the guest needs to install the Gnosis VPN client and to run it with the identity
pub struct CloudInitParams<'a> {
    /// Network of the identity pool. It is `GNOSISVPN_NETWORK` and the name of the folders of the client state
    pub network: &'a str,
    /// `snapshot`, `experimental` or a release of the package
    pub version: &'a str,
    pub client_memory_max: Option<&'a str>,
    /// Content of the `.hopr-id` file of the identity, base64 encoded as it is stored in the `IdentityHoprd`
    pub identity_file: &'a str,
    pub identity_password: &'a str,
    /// A test to clone into the guest. The operator starts it later
    pub test: Option<TestParams<'a>>,
    /// Password of the guest user, to log in on the serial console (`virtctl console`). The guest has no password, and no way in other than
    /// the guest agent, when it is not set
    pub console_password: Option<&'a str>,
    /// Environment variables of the Gnosis VPN client service (name and value), such as `RUST_LOG`
    pub client_env: &'a [(String, String)],
    /// The metrics of the client that the guest forwards to an OTLP collector
    pub telemetry: Option<&'a TelemetryParams>,
}

/// The arguments of `gnosis_vpn-telemetry`, the process of the guest that forwards the metrics of the client
pub struct TelemetryParams {
    /// Base URL of the OTLP/HTTP collector
    pub endpoint: String,
    /// `service.name` of the metrics
    pub service_name: String,
    /// Time between two pushes, such as `15s`
    pub interval: String,
    /// Labels of the metrics (name and value)
    pub labels: Vec<(String, String)>,
}

pub const MAX_TELEMETRY_LABELS: usize = 32;

/// The endpoint is `http(s)://` and plain characters, the interval a number with `ms`, `s`, `m` or `h`, and the names and values of the labels plain
/// characters too: they end up in the env file of the guest, which bash sources, and in the arguments of a command
pub fn validate_telemetry_spec<'a>(endpoint: Option<&str>, service_name: Option<&str>, interval: Option<&str>, labels: impl Iterator<Item = (&'a String, &'a String)>) -> Result<(), Error> {
    if let Some(endpoint) = endpoint {
        let rest = endpoint.strip_prefix("http://").or_else(|| endpoint.strip_prefix("https://"));
        match rest {
            Some(rest) => validate_param("spec.telemetry.endpoint", rest, "._~:/-")?,
            None => return Err(Error::UserInputError(format!("Invalid spec.telemetry.endpoint '{endpoint}': it is an http:// or https:// URL"))),
        }
    }
    if let Some(service_name) = service_name {
        validate_param("spec.telemetry.serviceName", service_name, "._-")?;
    }
    if let Some(interval) = interval {
        let digits = interval.trim_end_matches(|c: char| c.is_ascii_alphabetic());
        let unit = &interval[digits.len()..];
        if digits.is_empty() || !digits.chars().all(|c| c.is_ascii_digit()) || !["ms", "s", "m", "h"].contains(&unit) {
            return Err(Error::UserInputError(format!("Invalid spec.telemetry.interval '{interval}': use <number>s, m, h or ms, such as 15s")));
        }
    }
    let labels: Vec<_> = labels.collect();
    if labels.len() > MAX_TELEMETRY_LABELS {
        return Err(Error::UserInputError(format!(
            "spec.telemetry.labels has {} labels, at most {MAX_TELEMETRY_LABELS} are accepted",
            labels.len()
        )));
    }
    for (name, value) in labels {
        validate_param("spec.telemetry.labels name", name, "._-")?;
        validate_param(&format!("spec.telemetry.labels value of {name}"), value, "._:/-")?;
    }
    Ok(())
}

pub fn validate_telemetry(telemetry: &TelemetryParams) -> Result<(), Error> {
    validate_telemetry_spec(
        Some(&telemetry.endpoint),
        Some(&telemetry.service_name),
        Some(&telemetry.interval),
        telemetry.labels.iter().map(|(name, value)| (name, value)),
    )
}

/// The test that a client carries: a command of a git repository, cloned and run by the entrypoint
pub struct TestParams<'a> {
    pub repository: &'a str,
    /// Branch, tag or commit
    pub git_ref: &'a str,
    /// The first element is an executable of the repository (a path with a `/`) or a command of the guest, such as `nix`. The rest are its arguments
    pub command: &'a [String],
    pub args: &'a [String],
    pub timeout_seconds: u64,
    /// Extra variables of the command, such as `GVPN_CLIENT_INDEX`: name and value
    pub env: &'a [(String, String)],
}

/// `value` as one word of bash: in single quotes, and a quote inside closes them, is escaped and opens them again
pub fn shell_quote(value: &str) -> String {
    format!("'{}'", value.replace('\'', r"'\''"))
}

/// Rejects the values that cannot be safely written to the guest. They end up in an env file that is sourced by bash
/// and in the path of the identity, so only plain characters are accepted
pub fn validate_param(name: &str, value: &str, extra_allowed: &str) -> Result<(), Error> {
    if value.is_empty() || !value.chars().all(|c| c.is_ascii_alphanumeric() || extra_allowed.contains(c)) {
        return Err(Error::UserInputError(format!("Invalid {name} '{value}': only letters, digits and '{extra_allowed}' are allowed")));
    }
    Ok(())
}

pub const MAX_CLIENT_ENV_VARS: usize = 64;
const MAX_CLIENT_ENV_VALUE: usize = 1024;

/// The variables end up in an `EnvironmentFile` of systemd, which reads quotes and backslashes in its own way, so the values are plain printable
/// ASCII without them. Nothing is evaluated by a shell
pub fn validate_client_env(env: &[(String, String)]) -> Result<(), Error> {
    if env.len() > MAX_CLIENT_ENV_VARS {
        return Err(Error::UserInputError(format!("spec.envVars has {} variables, at most {MAX_CLIENT_ENV_VARS} are accepted", env.len())));
    }
    for (name, value) in env {
        let valid_name = name.starts_with(|c: char| c.is_ascii_alphabetic() || c == '_') && name.chars().all(|c| c.is_ascii_alphanumeric() || c == '_');
        if !valid_name {
            return Err(Error::UserInputError(format!(
                "Invalid spec.envVars name '{name}': letters, digits and '_', and it does not start with a digit"
            )));
        }
        let valid_value = !value.is_empty() && value.len() <= MAX_CLIENT_ENV_VALUE && value.chars().all(|c| (' '..='~').contains(&c) && !"\"'\\".contains(c));
        if !valid_value {
            return Err(Error::UserInputError(format!(
                "Invalid spec.envVars value of '{name}': 1 to {MAX_CLIENT_ENV_VALUE} printable ASCII characters, without quotes or backslashes"
            )));
        }
    }
    Ok(())
}

pub fn validate_params(params: &CloudInitParams) -> Result<(), Error> {
    validate_param("network", params.network, "-")?;
    validate_param("version", params.version, ".-_+")?;
    validate_client_env(params.client_env)?;
    if let Some(telemetry) = params.telemetry {
        validate_telemetry(telemetry)?;
    }
    if let Some(client_memory_max) = params.client_memory_max {
        validate_param("clientMemoryMax", client_memory_max, "")?;
    }
    if let Some(test) = &params.test {
        validate_test(test)?;
    }
    if let Some(password) = params.console_password {
        validate_param("console password", password, "")?;
    }
    if params.identity_file.is_empty() || !params.identity_file.chars().all(|c| c.is_ascii_alphanumeric() || "+/=".contains(c)) {
        return Err(Error::IdentityIssue("The identity file is empty or is not base64".to_owned()));
    }
    Ok(())
}

fn validate_test(test: &TestParams) -> Result<(), Error> {
    validate_repository(test.repository)?;
    validate_git_ref(test.git_ref)?;
    validate_command(test.command)?;
    validate_args(test.args)?;
    for (name, value) in test.env {
        let valid_name = name.starts_with(|c: char| c.is_ascii_uppercase()) && name.chars().all(|c| c.is_ascii_uppercase() || c.is_ascii_digit() || c == '_');
        if !valid_name {
            return Err(Error::UserInputError(format!("Invalid test environment variable name '{name}': capital letters, digits and '_'")));
        }
        validate_param(name, value, "._:/-")?;
    }
    Ok(())
}

/// Inputs of the test, to be sourced by bash. Everything is quoted, so no value can run anything
fn test_env(test: &TestParams) -> String {
    let command: Vec<String> = test.command.iter().map(|word| shell_quote(word)).collect();
    let args: Vec<String> = test.args.iter().map(|arg| shell_quote(arg)).collect();
    let mut env = format!(
        "TEST_REPOSITORY={}\nTEST_REF={}\nTEST_COMMAND=({})\nTEST_TIMEOUT_SECONDS={}\nTEST_ARGS=({})\n",
        shell_quote(test.repository),
        shell_quote(test.git_ref),
        command.join(" "),
        shell_quote(&test.timeout_seconds.to_string()),
        args.join(" ")
    );
    for (name, value) in test.env {
        env.push_str(&format!("export {name}={}\n", shell_quote(value)));
    }
    env
}

/// Inputs of the installation, as `KEY='value'` lines. The values are validated, so the quotes cannot be broken
fn install_env(params: &CloudInitParams) -> String {
    let labels = params
        .telemetry
        .map(|telemetry| telemetry.labels.iter().map(|(name, value)| format!("{name}={value}")).collect::<Vec<_>>().join(","));
    [
        Some(("GNOSISVPN_USER", constants::GNOSIS_VPN_GUEST_USER)),
        Some(("GNOSISVPN_VERSION", params.version)),
        Some(("GNOSISVPN_NETWORK", params.network)),
        params.client_memory_max.map(|max| ("GNOSISVPN_CLIENT_MEMORY_MAX", max)),
        params.telemetry.map(|telemetry| ("GNOSISVPN_TELEMETRY_ENDPOINT", telemetry.endpoint.as_str())),
        params.telemetry.map(|telemetry| ("GNOSISVPN_TELEMETRY_SERVICE_NAME", telemetry.service_name.as_str())),
        params.telemetry.map(|telemetry| ("GNOSISVPN_TELEMETRY_INTERVAL", telemetry.interval.as_str())),
        labels.as_deref().map(|labels| ("GNOSISVPN_TELEMETRY_LABELS", labels)),
    ]
    .into_iter()
    .flatten()
    .map(|(key, value)| format!("{key}='{value}'\n"))
    .collect()
}

/// A `write_files` entry. With an `owner` the file is written in the final stage (deferred), once that user and its home exist.
/// With an `encoding` (`b64`) the content is decoded by cloud-init before it is written.
fn file(path: &str, permissions: &str, content: &str, owner: Option<&str>, encoding: Option<&str>) -> Value {
    let mut entry = json!({ "path": path, "permissions": permissions, "content": content });
    if let Some(owner) = owner {
        entry["owner"] = json!(owner);
        entry["defer"] = json!(true);
    }
    if let Some(encoding) = encoding {
        entry["encoding"] = json!(encoding);
    }
    entry
}

/// Builds the cloud-init `user-data` of the guest. It is built as a data structure and serialized, so no value can break the YAML.
///
/// The VM image already contains the scripts, the units and the packages (images/gnosis-vpn-client-vm). The user-data only carries
/// the data of this client: the installation inputs (including the log level and the optional memory limit) and the identity. The identity must
/// be on disk before the installation starts, as the client creates its own when it finds none: `write_files` (deferred) runs
/// before `runcmd`, and the install script refuses to run without the identity files.
pub fn build_user_data(params: &CloudInitParams) -> Result<String, Error> {
    validate_params(params)?;
    let user = constants::GNOSIS_VPN_GUEST_USER;
    let state_dir = format!("/home/{user}/.local/share/gnosisvpn/networks/{}", params.network);
    let owner = format!("{user}:{user}");
    let mut vm_env = install_env(params);
    if let Some(test) = &params.test {
        vm_env.push_str(&test_env(test));
    }
    let mut write_files = vec![
        file(VM_ENV_PATH, "0644", &vm_env, None, None),
        file(&format!("{state_dir}/hopr.id"), "0600", params.identity_file, Some(&owner), Some("b64")),
        file(&format!("{state_dir}/hopr.pass"), "0600", params.identity_password, Some(&owner), None),
    ];
    if !params.client_env.is_empty() {
        // Only root reads the variables: the values can be secrets. The service unit loads them through the drop-in
        let content: String = params.client_env.iter().map(|(name, value)| format!("{name}={value}\n")).collect();
        write_files.push(file(CLIENT_ENV_PATH, "0600", &content, None, None));
        write_files.push(file(CLIENT_ENV_DROP_IN_PATH, "0644", &format!("[Service]\nEnvironmentFile={CLIENT_ENV_PATH}\n"), None, None));
    }
    // A transient unit, so the image needs no unit file. It starts after cloud-init has written the identity (the deferred files), and --no-block
    // keeps this command from waiting for a unit that waits for the stage it belongs to. The output reaches the serial console, the log of the virt-launcher pod
    let runcmd = vec![START_COMMAND.to_owned()];
    let mut cloud_config = json!({
        "package_update": false,
        "package_upgrade": false,
        "write_files": write_files,
        "runcmd": runcmd,
    });
    if let Some(password) = params.console_password {
        cloud_config["chpasswd"] = json!({ "expire": false, "users": [{ "name": user, "password": password, "type": "text" }] });
    }
    Ok(format!("#cloud-config\n{}", serde_yml::to_string(&cloud_config)?))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn params() -> CloudInitParams<'static> {
        CloudInitParams {
            network: "piz-palu-prod",
            version: "snapshot",
            client_memory_max: None,
            identity_file: "aGVsbG8=",
            identity_password: "s3cret pass: with 'quotes' and #hash",
            test: None,
            client_env: &[],
            telemetry: None,
            console_password: None,
        }
    }

    static COMMAND: std::sync::LazyLock<[String; 1]> = std::sync::LazyLock::new(|| ["scripts/gvpn-e2e/scenario-run.sh".to_owned()]);

    fn test_params() -> TestParams<'static> {
        TestParams {
            repository: "https://github.com/gnosis/gnosis_vpn-testenv.git",
            git_ref: "main",
            command: &*COMMAND,
            args: &[],
            timeout_seconds: 3600,
            env: &[],
        }
    }

    fn parsed(params: &CloudInitParams) -> Value {
        let user_data = build_user_data(params).expect("valid user data");
        assert!(user_data.starts_with("#cloud-config\n"));
        serde_yml::from_str(&user_data).expect("the user data is valid YAML")
    }

    fn content_of(config: &Value, path: &str) -> String {
        config["write_files"]
            .as_array()
            .and_then(|files| files.iter().find(|f| f["path"] == path))
            .and_then(|f| f["content"].as_str())
            .unwrap_or_else(|| panic!("{path} not written"))
            .to_owned()
    }

    #[test]
    fn the_identity_goes_to_the_client_paths_owned_by_the_user() {
        let config = parsed(&params());
        let id_path = "/home/ubuntu/.local/share/gnosisvpn/networks/piz-palu-prod/hopr.id";
        let id = config["write_files"].as_array().and_then(|files| files.iter().find(|f| f["path"] == id_path)).expect("hopr.id");
        assert_eq!(id["content"], "aGVsbG8=");
        assert_eq!(id["encoding"], "b64");
        assert_eq!(id["owner"], "ubuntu:ubuntu");
        assert_eq!(id["permissions"], "0600");
        assert_eq!(id["defer"], true);
        assert_eq!(
            content_of(&config, "/home/ubuntu/.local/share/gnosisvpn/networks/piz-palu-prod/hopr.pass"),
            "s3cret pass: with 'quotes' and #hash"
        );
    }

    #[test]
    fn hopr_safe_is_not_written() {
        let user_data = build_user_data(&params()).expect("valid user data");
        assert!(!user_data.contains("hopr.safe"));
    }

    #[test]
    fn the_install_env_carries_the_network_and_the_version_and_leaves_the_rest_to_the_package() {
        let env = content_of(&parsed(&params()), VM_ENV_PATH);
        assert!(env.contains("GNOSISVPN_NETWORK='piz-palu-prod'"));
        assert!(env.contains("GNOSISVPN_VERSION='snapshot'"));
        // The package derives the blokli URL from the network and ships the log level: a client sets them with spec.envVars
        assert!(!env.contains("BLOKLI") && !env.contains("LOG_LEVEL"), "{env}");
    }

    #[test]
    fn client_memory_max_is_only_set_when_requested() {
        let env = content_of(&parsed(&params()), VM_ENV_PATH);
        assert!(!env.contains("MEMORY_MAX"));
        let mut capped = params();
        capped.client_memory_max = Some("2G");
        assert!(content_of(&parsed(&capped), VM_ENV_PATH).contains("GNOSISVPN_CLIENT_MEMORY_MAX='2G'"));
    }

    #[test]
    fn the_client_environment_goes_to_its_own_root_only_file_and_only_when_there_is_one() {
        let written = |config: &Value, path: &str| config["write_files"].as_array().unwrap().iter().any(|f| f["path"] == path);
        let config = parsed(&params());
        assert!(!written(&config, CLIENT_ENV_PATH) && !written(&config, CLIENT_ENV_DROP_IN_PATH));

        let env = [
            ("OTEL_EXPORTER_OTLP_ENDPOINT".to_owned(), "http://collector:4318".to_owned()),
            ("OTEL_RESOURCE_ATTRIBUTES".to_owned(), "network=n,client=c-0".to_owned()),
        ];
        let mut with = params();
        with.client_env = &env;
        let config = parsed(&with);
        let file = config["write_files"].as_array().unwrap().iter().find(|f| f["path"] == CLIENT_ENV_PATH).expect("written");
        assert_eq!(file["permissions"], "0600");
        assert_eq!(
            content_of(&config, CLIENT_ENV_PATH),
            "OTEL_EXPORTER_OTLP_ENDPOINT=http://collector:4318\nOTEL_RESOURCE_ATTRIBUTES=network=n,client=c-0\n"
        );
        assert_eq!(content_of(&config, CLIENT_ENV_DROP_IN_PATH), "[Service]\nEnvironmentFile=/etc/gnosisvpn/client.env\n");
        assert!(!content_of(&config, VM_ENV_PATH).contains("OTEL"), "the install env stays free of it");
    }

    #[test]
    fn the_telemetry_is_given_to_the_guest_only_when_there_is_one() {
        assert!(!install_env(&params()).contains("TELEMETRY"));
        let telemetry = TelemetryParams {
            endpoint: "http://collector:4318".to_owned(),
            service_name: "gnosis_vpn".to_owned(),
            interval: "15s".to_owned(),
            labels: vec![("network".to_owned(), "n".to_owned()), ("service.instance.id".to_owned(), "c-0".to_owned())],
        };
        let mut with = params();
        with.telemetry = Some(&telemetry);
        let env = install_env(&with);
        for line in [
            "GNOSISVPN_TELEMETRY_ENDPOINT='http://collector:4318'",
            "GNOSISVPN_TELEMETRY_SERVICE_NAME='gnosis_vpn'",
            "GNOSISVPN_TELEMETRY_INTERVAL='15s'",
            "GNOSISVPN_TELEMETRY_LABELS='network=n,service.instance.id=c-0'",
        ] {
            assert!(env.lines().any(|l| l == line), "{line} in {env}");
        }
        assert!(build_user_data(&with).is_ok());
    }

    #[test]
    fn the_names_and_values_of_the_client_environment_are_checked() {
        let bad = [
            ("1BAD", "x"),
            ("BAD-NAME", "x"),
            ("", "x"),
            ("NAME", ""),
            ("NAME", "it's"),
            ("NAME", "a\"b"),
            ("NAME", "a\\b"),
            ("NAME", "line\nbreak"),
        ];
        for (name, value) in bad {
            let env = [(name.to_owned(), value.to_owned())];
            assert!(validate_client_env(&env).is_err(), "{name}={value:?}");
        }
        let good = [("OTEL_X".to_owned(), "http://c:4318/v1?a=b,c=d %20 $HOME".to_owned()), ("_lower1".to_owned(), "1".to_owned())];
        assert!(validate_client_env(&good).is_ok());
        let many: Vec<(String, String)> = (0..=MAX_CLIENT_ENV_VARS).map(|i| (format!("V{i}"), "1".to_owned())).collect();
        assert!(validate_client_env(&many).is_err());
    }

    #[test]
    fn the_entrypoint_of_the_image_is_the_only_command_and_starts_after_cloud_init() {
        let config = parsed(&params());
        assert_eq!(config["runcmd"].as_array().map(Vec::len), Some(1));
        let command = config["runcmd"][0].as_str().unwrap_or_default();
        assert!(command.starts_with("systemd-run --no-block") && command.ends_with("/opt/gnosisvpn/gvpn-vm run"), "{command}");
        assert!(command.contains("After=cloud-final.service") && command.contains("StandardOutput=journal+console"), "{command}");
        // Nothing that the image already provides is shipped in the user-data
        let user_data = build_user_data(&params()).expect("valid user data");
        assert!(!user_data.contains("#!/"));
        assert!(config.get("packages").is_none());
        assert!(config.get("users").is_none());
    }

    #[test]
    fn prerelease_versions_are_accepted() {
        for version in ["1.4.2+commit.1234f3e", "1.4.1-pr.1234", "1.4.2+pr.1234", "snapshot", "1.4.2"] {
            let mut p = params();
            p.version = version;
            assert!(build_user_data(&p).is_ok(), "version {version}");
        }
    }

    #[test]
    fn unsafe_values_are_rejected() {
        for bad in ["a'b", "a b", "a;b", "$(id)", ""] {
            let mut p = params();
            p.network = bad;
            assert!(build_user_data(&p).is_err(), "network {bad}");
            let mut p = params();
            p.version = bad;
            assert!(build_user_data(&p).is_err(), "version {bad}");
        }
        let mut p = params();
        p.identity_file = "not base64!";
        assert!(build_user_data(&p).is_err());
    }

    #[test]
    fn a_client_without_a_test_has_no_test_inputs() {
        let env = content_of(&parsed(&params()), VM_ENV_PATH);
        assert!(!env.contains("TEST_"), "{env}");
    }

    #[test]
    fn a_test_shares_the_one_env_file_and_the_one_command_of_the_installation() {
        let mut with_test = params();
        with_test.test = Some(test_params());
        let config = parsed(&with_test);
        assert_eq!(config["runcmd"].as_array().map(Vec::len), Some(1));
        let env = content_of(&config, VM_ENV_PATH);
        assert!(env.contains("GNOSISVPN_NETWORK='piz-palu-prod'") && env.contains("TEST_REPOSITORY="), "{env}");
    }

    #[test]
    fn the_test_env_names_the_repository_the_ref_the_command_and_the_timeout() {
        let mut with_test = params();
        with_test.test = Some(test_params());
        let env = content_of(&parsed(&with_test), VM_ENV_PATH);
        assert!(env.contains("TEST_REPOSITORY='https://github.com/gnosis/gnosis_vpn-testenv.git'"));
        assert!(env.contains("TEST_REF='main'"));
        assert!(env.contains("TEST_COMMAND=('scripts/gvpn-e2e/scenario-run.sh')"));
        assert!(env.contains("TEST_TIMEOUT_SECONDS='3600'"));
        assert!(env.contains("TEST_ARGS=()"));
    }

    #[test]
    fn the_command_is_a_bash_array_of_the_executable_and_its_first_arguments() {
        let command = ["nix", "develop", "-c", "just", "run-e2e"].map(str::to_owned);
        let mut with_test = params();
        with_test.test = Some(TestParams { command: &command, ..test_params() });
        let env = content_of(&parsed(&with_test), VM_ENV_PATH);
        assert!(env.contains("TEST_COMMAND=('nix' 'develop' '-c' 'just' 'run-e2e')"), "{env}");
        with_test.test = Some(TestParams { command: &[], ..test_params() });
        assert!(build_user_data(&with_test).is_err(), "a test needs a command");
    }

    #[test]
    fn the_arguments_are_a_bash_array_that_survives_quotes_and_spaces() {
        let args = ["--persona".to_owned(), "it's a test".to_owned(), "$(id)".to_owned()];
        let mut with_test = params();
        with_test.test = Some(TestParams { args: &args, ..test_params() });
        let env = content_of(&parsed(&with_test), VM_ENV_PATH);
        assert!(env.contains(r"TEST_ARGS=('--persona' 'it'\''s a test' '$(id)')"), "{env}");
    }

    #[test]
    fn the_extra_environment_goes_to_the_test_env_with_valid_names_only() {
        let env_vars = [("GVPN_TEST_RUN".to_owned(), "run-1".to_owned()), ("GVPN_CLIENT_INDEX".to_owned(), "2".to_owned())];
        let mut with_test = params();
        with_test.test = Some(TestParams { env: &env_vars, ..test_params() });
        let env = content_of(&parsed(&with_test), VM_ENV_PATH);
        assert!(env.contains("export GVPN_TEST_RUN='run-1'") && env.contains("export GVPN_CLIENT_INDEX='2'"), "{env}");
        let bad = [("lower".to_owned(), "x".to_owned())];
        with_test.test = Some(TestParams { env: &bad, ..test_params() });
        assert!(build_user_data(&with_test).is_err());
        let bad_value = [("GVPN_X".to_owned(), "a'b".to_owned())];
        with_test.test = Some(TestParams { env: &bad_value, ..test_params() });
        assert!(build_user_data(&with_test).is_err());
    }

    #[test]
    fn a_test_with_a_bad_repository_command_or_ref_is_refused() {
        for (repository, git_ref, command) in [("http://x/y", "main", "a.sh"), ("https://github.com/a/b", "--x", "a.sh"), ("https://github.com/a/b", "main", "../a.sh")] {
            let mut with_test = params();
            let command = [command.to_owned()];
            with_test.test = Some(TestParams {
                repository,
                git_ref,
                command: &command,
                ..test_params()
            });
            assert!(build_user_data(&with_test).is_err(), "{repository} {git_ref} {command:?}");
        }
    }

    #[test]
    fn shell_quote_closes_and_reopens_the_quotes_around_a_quote() {
        assert_eq!(shell_quote("plain"), "'plain'");
        assert_eq!(shell_quote("it's"), r"'it'\''s'");
    }

    #[test]
    fn the_console_password_is_only_set_when_given() {
        assert!(parsed(&params()).get("chpasswd").is_none());
        let with = CloudInitParams {
            console_password: Some("abc123"),
            ..params()
        };
        let chpasswd = &parsed(&with)["chpasswd"];
        assert_eq!(chpasswd["users"][0]["name"], "ubuntu");
        assert_eq!(chpasswd["users"][0]["password"], "abc123");
        assert_eq!(chpasswd["expire"], false);
    }

    #[test]
    fn a_console_password_with_special_characters_is_refused() {
        let bad = CloudInitParams {
            console_password: Some("a b"),
            ..params()
        };
        assert!(build_user_data(&bad).is_err());
    }
}
