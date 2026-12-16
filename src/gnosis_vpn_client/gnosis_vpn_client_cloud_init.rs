use crate::constants;
use crate::model::Error;
use serde_json::{json, Value};

/// Path of the readiness script in the guest. It is baked in the VM image (images/gnosis-vpn-client-vm)
pub const READY_SCRIPT_PATH: &str = "/usr/local/bin/gnosis_vpn-ready";
/// Unit baked in the VM image that runs the installation of the package. The operator starts it once the inputs are written
const INSTALL_UNIT: &str = "gnosisvpn-install.service";
const INSTALL_ENV_PATH: &str = "/etc/gnosisvpn/install.env";

/// Everything the guest needs to install the Gnosis VPN client and to run it with the identity
pub struct CloudInitParams<'a> {
    /// Network of the identity pool. It is `GNOSISVPN_NETWORK` and the name of the folders of the client state
    pub network: &'a str,
    /// `snapshot`, `experimental` or a release of the package
    pub version: &'a str,
    pub blokli_url: Option<&'a str>,
    pub log_level: &'a str,
    pub client_memory_max: Option<&'a str>,
    /// Content of the `.hopr-id` file of the identity, base64 encoded as it is stored in the `IdentityHoprd`
    pub identity_file: &'a str,
    pub identity_password: &'a str,
}

/// Rejects the values that cannot be safely written to the guest. They end up in an env file that is sourced by bash
/// and in the path of the identity, so only plain characters are accepted
pub fn validate_param(name: &str, value: &str, extra_allowed: &str) -> Result<(), Error> {
    if value.is_empty() || !value.chars().all(|c| c.is_ascii_alphanumeric() || extra_allowed.contains(c)) {
        return Err(Error::UserInputError(format!("Invalid {name} '{value}': only letters, digits and '{extra_allowed}' are allowed")));
    }
    Ok(())
}

pub fn validate_params(params: &CloudInitParams) -> Result<(), Error> {
    validate_param("network", params.network, "-")?;
    validate_param("version", params.version, ".-_+")?;
    validate_param("logLevel", params.log_level, ",=_:")?;
    if let Some(url) = params.blokli_url {
        validate_param("blokliUrl", url, ":/.-_")?;
        if !(url.starts_with("https://") || url.starts_with("http://")) {
            return Err(Error::UserInputError(format!("Invalid blokliUrl '{url}': it must start with http:// or https://")));
        }
    }
    if let Some(client_memory_max) = params.client_memory_max {
        validate_param("clientMemoryMax", client_memory_max, "")?;
    }
    if params.identity_file.is_empty() || !params.identity_file.chars().all(|c| c.is_ascii_alphanumeric() || "+/=".contains(c)) {
        return Err(Error::IdentityIssue("The identity file is empty or is not base64".to_owned()));
    }
    Ok(())
}

/// Inputs of `install-tools.sh`, as `KEY='value'` lines. The values are validated, so the quotes cannot be broken
fn install_env(params: &CloudInitParams) -> String {
    [
        Some(("GNOSISVPN_USER", constants::GNOSIS_VPN_GUEST_USER)),
        Some(("GNOSISVPN_VERSION", params.version)),
        Some(("GNOSISVPN_NETWORK", params.network)),
        Some(("GNOSISVPN_LOG_LEVEL", params.log_level)),
        params.blokli_url.map(|url| ("GNOSISVPN_HOPR_BLOKLI_URL", url)),
        params.client_memory_max.map(|max| ("GNOSISVPN_CLIENT_MEMORY_MAX", max)),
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
    let write_files = vec![
        file(INSTALL_ENV_PATH, "0644", &install_env(params), None, None),
        file(&format!("{state_dir}/hopr.id"), "0600", params.identity_file, Some(&owner), Some("b64")),
        file(&format!("{state_dir}/hopr.pass"), "0600", params.identity_password, Some(&owner), None),
    ];
    let cloud_config = json!({
        "package_update": false,
        "package_upgrade": false,
        "write_files": write_files,
        // The unit runs after cloud-final, so --no-block avoids waiting on the stage that this command belongs to
        "runcmd": [format!("systemctl start --no-block {INSTALL_UNIT}")],
    });
    Ok(format!("#cloud-config\n{}", serde_yml::to_string(&cloud_config)?))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn params() -> CloudInitParams<'static> {
        CloudInitParams {
            network: "piz-palu-prod",
            version: "snapshot",
            blokli_url: Some("https://blokli.piz-palu.gnosisvpn.io"),
            log_level: "info",
            client_memory_max: None,
            identity_file: "aGVsbG8=",
            identity_password: "s3cret pass: with 'quotes' and #hash",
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
    fn the_install_env_carries_the_network_and_the_optional_values() {
        let env = content_of(&parsed(&params()), INSTALL_ENV_PATH);
        assert!(env.contains("GNOSISVPN_NETWORK='piz-palu-prod'"));
        assert!(env.contains("GNOSISVPN_VERSION='snapshot'"));
        assert!(env.contains("GNOSISVPN_HOPR_BLOKLI_URL='https://blokli.piz-palu.gnosisvpn.io'"));
        let mut without_blokli = params();
        without_blokli.blokli_url = None;
        let env = content_of(&parsed(&without_blokli), INSTALL_ENV_PATH);
        assert!(!env.contains("BLOKLI"));
    }

    #[test]
    fn client_memory_max_is_only_set_when_requested() {
        let env = content_of(&parsed(&params()), INSTALL_ENV_PATH);
        assert!(!env.contains("MEMORY_MAX"));
        let mut capped = params();
        capped.client_memory_max = Some("2G");
        assert!(content_of(&parsed(&capped), INSTALL_ENV_PATH).contains("GNOSISVPN_CLIENT_MEMORY_MAX='2G'"));
    }

    #[test]
    fn the_log_level_goes_in_the_install_env() {
        assert!(content_of(&parsed(&params()), INSTALL_ENV_PATH).contains("GNOSISVPN_LOG_LEVEL='info'"));
    }

    #[test]
    fn the_baked_installation_is_started_after_the_files_are_written() {
        let config = parsed(&params());
        assert_eq!(config["runcmd"].as_array().map(Vec::len), Some(1));
        assert_eq!(config["runcmd"][0], "systemctl start --no-block gnosisvpn-install.service");
        // Nothing that the image already provides is shipped in the user-data
        let user_data = build_user_data(&params()).expect("valid user data");
        assert!(!user_data.contains("install-tools.sh"));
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
        p.blokli_url = Some("ftp://x");
        assert!(build_user_data(&p).is_err());
        let mut p = params();
        p.blokli_url = Some("https://x'; rm -rf /");
        assert!(build_user_data(&p).is_err());
        let mut p = params();
        p.identity_file = "not base64!";
        assert!(build_user_data(&p).is_err());
    }
}
