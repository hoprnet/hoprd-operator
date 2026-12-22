use crate::model::Error;
use kube::CustomResource;
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};

/// Longest a test may run, in seconds (one day)
pub const MAX_TIMEOUT_SECONDS: u64 = 86_400;
/// Most arguments a test may get, and the longest one
pub const MAX_ARGS: usize = 64;
pub const MAX_ARG_LENGTH: usize = 1024;

pub const DEFAULT_TIMEOUT_SECONDS: u64 = 3_600;

/// Specification (`spec`) of the `GnosisVPNTestCase` resource: what one end user does on one client, for how long, and how it is run.
///
/// A test case is a parametrized sequence of test steps that fulfils one business goal and emulates a role of an end user (a persona). The steps
/// themselves live in the repository: the operator clones it in the virtual machine and runs the command. Its exit code is the result: `0` passes,
/// `3` is inconclusive (the environment failed, the test could not run) and any other code fails.
///
/// A test case runs nothing by itself: a `GnosisVPNTestScenario` lists it, in a `GnosisVPNTestEnvironment`, and each `GnosisVPNTestRun` of the
/// scenario runs it.
#[derive(CustomResource, Serialize, Deserialize, Debug, PartialEq, Clone, JsonSchema)]
#[kube(group = "hoprnet.org", version = "v1alpha1", kind = "GnosisVPNTestCase", plural = "gnosisvpntestcases", derive = "PartialEq", namespaced)]
#[kube(shortname = "gvpntestcase")]
#[serde(rename_all = "camelCase")]
pub struct GnosisVpnTestCaseSpec {
    /// Git repository of the test, an `https://` URL
    pub repository: String,
    /// Branch, tag or commit of the repository
    #[serde(rename = "ref")]
    pub git_ref: String,
    /// What is run, as a list like the `command` of a container: the first element is an executable of the repository (a path with a `/`,
    /// relative to its root, such as `scripts/test.sh`) or a command of the guest (`nix`), and the rest are its first arguments, such as
    /// `["nix", "develop", "-c", "just", "run-e2e"]`
    pub command: Vec<String>,
    /// Arguments added after the command: the persona and the duration, for example
    pub args: Option<Vec<String>>,
    /// Seconds the command may take in each client before it is cut. Defaults to 3600
    pub timeout_seconds: Option<u64>,
}

/// A git repository URL: `https://`, a host and a path, and nothing that could carry a credential or be read as an option
pub fn validate_repository(repository: &str) -> Result<(), Error> {
    let rest = repository.strip_prefix("https://").unwrap_or("");
    let valid_characters = repository.chars().all(|c| c.is_ascii_alphanumeric() || "-._~/:".contains(c));
    let (host, path) = rest.split_once('/').unwrap_or((rest, ""));
    if !valid_characters || host.is_empty() || host.contains('@') || path.is_empty() || repository.len() > 200 || repository.contains("..") {
        return Err(Error::UserInputError(format!(
            "Invalid spec.repository '{repository}': use an https:// URL with a host and a path, no credentials"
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
        return Err(Error::UserInputError("Invalid spec.command: it needs at least the executable".to_owned()));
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
            "Invalid spec.command '{command}': the first element is a repository path or a command name, with letters, digits and . _ / -"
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

impl GnosisVpnTestCaseSpec {
    pub fn timeout_seconds(&self) -> u64 {
        self.timeout_seconds.unwrap_or(DEFAULT_TIMEOUT_SECONDS)
    }

    /// Checks the fields that the schema of the CRD cannot check
    pub fn validate(&self) -> Result<(), Error> {
        validate_repository(&self.repository)?;
        validate_git_ref(&self.git_ref)?;
        validate_command(&self.command)?;
        validate_args(self.args.as_deref().unwrap_or_default())?;
        if !(1..=MAX_TIMEOUT_SECONDS).contains(&self.timeout_seconds()) {
            return Err(Error::UserInputError(format!("spec.timeoutSeconds must be between 1 and {MAX_TIMEOUT_SECONDS}")));
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn spec() -> GnosisVpnTestCaseSpec {
        GnosisVpnTestCaseSpec {
            repository: "https://github.com/gnosis/gnosis_vpn-testenv.git".to_owned(),
            git_ref: "main".to_owned(),
            command: vec!["scripts/gvpn-e2e/persona-run.sh".to_owned()],
            args: Some(vec!["--persona".to_owned(), "tourist".to_owned()]),
            timeout_seconds: None,
        }
    }

    #[test]
    fn a_valid_test_case_passes() {
        assert!(spec().validate().is_ok());
    }

    #[test]
    fn the_default_timeout_is_one_hour() {
        let spec = spec();
        assert_eq!(spec.timeout_seconds(), 3600);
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
        let mut case = spec();
        case.git_ref = "--upload-pack=x".to_owned();
        assert!(case.validate().is_err(), "the ref of the test case is checked");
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
    fn timeout_is_bounded() {
        let mut case = spec();
        case.timeout_seconds = Some(0);
        assert!(case.validate().is_err());
        case.timeout_seconds = Some(MAX_TIMEOUT_SECONDS + 1);
        assert!(case.validate().is_err());
    }

    #[test]
    fn the_ref_is_called_ref_in_the_yaml() {
        assert!(serde_yml::to_string(&spec()).unwrap_or_default().contains("ref: main"));
    }
}
