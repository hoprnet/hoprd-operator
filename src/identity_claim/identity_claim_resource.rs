use crate::events::{IdentityClaimEventEnum, IdentityHoprdEventEnum, IdentityPoolEventEnum};
use crate::identity_hoprd::identity_hoprd_resource::{IdentityHoprd, IdentityHoprdPhaseEnum};
use crate::identity_pool::identity_pool_resource::{IdentityPool, IdentityPoolPhaseEnum};
use crate::model::Error;
use crate::utils::{self, OptionExt, ResourceIdentity};
use crate::{constants, context_data::ContextData, resource_generics};
use base64::{engine::general_purpose, Engine as _};
use k8s_openapi::api::core::v1::Secret;
use k8s_openapi::ByteString;
use kube::core::ObjectMeta;
use kube::{api::ListParams, client::Client, runtime::controller::Action, Api, CustomResource, Resource, ResourceExt};
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;
use std::fmt::{Display, Formatter};
use std::sync::Arc;
use std::time::Duration;
use tracing::{error, info, warn};

/// Specification (`spec`) of the `IdentityClaim` resource: a request, made by any workload that is not a `Hoprd` node,
/// to borrow a `Ready` identity of an `IdentityPool` for a limited amount of time.
#[derive(CustomResource, Serialize, Deserialize, Debug, PartialEq, Clone, JsonSchema, Default)]
#[kube(group = "hoprnet.org", version = "v1alpha3", kind = "IdentityClaim", plural = "identityclaims", derive = "PartialEq", namespaced)]
#[kube(status = "IdentityClaimStatus", shortname = "identityclaim")]
#[serde(rename_all = "camelCase")]
pub struct IdentityClaimSpec {
    /// Name of the `IdentityPool`, in the same namespace, the identity is claimed from
    pub identity_pool_name: String,
    /// How long the claim lives, e.g. `90m`, `24h` or `2d`. It cannot exceed the maximum configured in the operator
    pub lifetime: String,
    /// How many identities are claimed at once. They are all bound together or none is. It cannot exceed the maximum configured in the operator
    #[serde(default = "default_amount")]
    pub amount: u32,
}

fn default_amount() -> u32 {
    1
}

/// The status object of `IdentityClaim`
#[derive(Serialize, Deserialize, Debug, PartialEq, Clone, JsonSchema, Default)]
#[serde(rename_all = "camelCase")]
pub struct IdentityClaimStatus {
    pub phase: IdentityClaimPhaseEnum,
    pub observed_generation: i64,
    /// Names of the `IdentityHoprd` resources that are bound to this claim
    #[serde(default)]
    pub identity_names: Vec<String>,
    /// Name of the `Secret` that holds the identity data
    pub secret_name: Option<String>,
    /// Moment (RFC 3339) when the claim expires and the identity is released
    pub expires_at: Option<String>,
    /// Human readable explanation of the current phase
    pub message: Option<String>,
}

#[derive(Serialize, Deserialize, Debug, PartialEq, Clone, JsonSchema, Copy, Default)]
pub enum IdentityClaimPhaseEnum {
    /// The claim is waiting for a `Ready` identity
    #[default]
    Pending,
    /// An identity has been bound to the claim and its data is available in the `Secret`
    Bound,
    /// The lifetime of the claim has elapsed and the identity has been released
    Expired,
    /// The claim is invalid and will never be bound
    Failed,
}

impl Display for IdentityClaimPhaseEnum {
    fn fmt(&self, f: &mut Formatter) -> std::fmt::Result {
        match self {
            IdentityClaimPhaseEnum::Pending => write!(f, "Pending"),
            IdentityClaimPhaseEnum::Bound => write!(f, "Bound"),
            IdentityClaimPhaseEnum::Expired => write!(f, "Expired"),
            IdentityClaimPhaseEnum::Failed => write!(f, "Failed"),
        }
    }
}

impl Default for IdentityClaim {
    fn default() -> Self {
        Self {
            metadata: ObjectMeta::default(),
            spec: IdentityClaimSpec::default(),
            status: Some(IdentityClaimStatus::default()),
        }
    }
}

/// Parses a lifetime made of a positive integer followed by a unit: `s` (seconds), `m` (minutes), `h` (hours) or `d` (days)
pub fn parse_lifetime(text: &str) -> Result<Duration, String> {
    let text = text.trim();
    let unit_seconds: u64 = match text.chars().last() {
        Some('s') => 1,
        Some('m') => 60,
        Some('h') => 3600,
        Some('d') => 86400,
        _ => return Err(format!("lifetime '{text}' must end with a unit: s, m, h or d (e.g. 48h)")),
    };
    let amount: u64 = text[..text.len() - 1]
        .parse()
        .map_err(|_| format!("lifetime '{text}' must be a positive integer followed by a unit (e.g. 48h)"))?;
    if amount == 0 {
        return Err("lifetime must be greater than zero".to_owned());
    }
    amount.checked_mul(unit_seconds).map(Duration::from_secs).ok_or_else(|| format!("lifetime '{text}' is too large"))
}

/// Checks that the lifetime is well formed and does not exceed the maximum allowed by the operator
pub fn validate_lifetime(text: &str, max_lifetime: Duration) -> Result<Duration, String> {
    let lifetime = parse_lifetime(text)?;
    if lifetime > max_lifetime {
        return Err(format!("lifetime '{text}' exceeds the maximum allowed by the operator ({}h)", max_lifetime.as_secs() / 3600));
    }
    Ok(lifetime)
}

/// Checks that the amount of identities is at least one and does not exceed the maximum allowed by the operator
pub fn validate_amount(amount: u32, max_amount: u32) -> Result<u32, String> {
    if amount == 0 {
        return Err("amount must be greater than zero".to_owned());
    }
    if amount > max_amount {
        return Err(format!("amount {amount} exceeds the maximum allowed by the operator ({max_amount})"));
    }
    Ok(amount)
}

/// Environment variables of the Hoprd node, one `KEY=value` per line, ready to be sourced or loaded as an env file
fn env_vars_content(password: &str, identity: &IdentityHoprd) -> String {
    format!(
        "{}={}\n{}={}\n{}={}\n{}={}\n{}={}\n",
        constants::HOPRD_PASSWORD,
        password,
        constants::HOPRD_NODE_ADDRESS,
        identity.spec.node_address,
        constants::HOPRD_SAFE_ADDRESS,
        identity.spec.safe_address,
        constants::HOPRD_MODULE_ADDRESS,
        identity.spec.module_address,
        constants::OTEL_SERVICE_NAME,
        identity.name_any()
    )
}

/// Content of the `identities.json` entry stored in the claim `Secret`: one element per bound identity under `nodes`.
/// The identity file is kept as the base64 text stored in the `IdentityHoprd`, which is safe for any content.
/// `env_vars` is the base64 of the environment variables file of the node, as `identity_file` is the base64 of the identity file.
fn identities_file_content(password: &str, identities: &[IdentityHoprd]) -> String {
    let nodes: Vec<serde_json::Value> = identities
        .iter()
        .map(|identity| {
            serde_json::json!({
                "name": identity.name_any(),
                "identity_file": identity.spec.identity_file.trim(),
                "env_vars": general_purpose::STANDARD.encode(env_vars_content(password, identity)),
            })
        })
        .collect();
    serde_json::json!({ "nodes": nodes }).to_string()
}

impl IdentityClaim {
    /// Name stored in `IdentityHoprd.status.hoprdNodeName` while the identity is held by this claim.
    /// The prefix contains a `/`, which a Hoprd node name can never have, so it cannot collide with a node.
    pub fn holder_name(&self) -> String {
        format!("{}{}", constants::IDENTITY_CLAIM_HOLDER_PREFIX, self.name_any())
    }

    pub fn max_lifetime(context_data: &ContextData) -> Duration {
        Duration::from_secs(context_data.config.identity_claim.max_lifetime_hours.saturating_mul(3600))
    }

    pub fn max_amount(context_data: &ContextData) -> u32 {
        context_data.config.identity_claim.max_amount
    }

    /// Validates the lifetime and the amount of the claim against the limits of the operator, returning the lifetime
    fn validate(&self, context_data: &ContextData) -> Result<Duration, String> {
        validate_amount(self.spec.amount, Self::max_amount(context_data))?;
        validate_lifetime(&self.spec.lifetime, Self::max_lifetime(context_data))
    }

    /// Handle the creation of the IdentityClaim resource
    pub async fn create(&self, context_data: Arc<ContextData>) -> Result<Action, Error> {
        let client = context_data.client.clone();
        resource_generics::add_finalizer(client.clone(), self).await;
        match self.validate(&context_data) {
            Ok(_) => {
                context_data.send_event(self, IdentityClaimEventEnum::Initialized, None).await;
                self.update_status(client, IdentityClaimPhaseEnum::Pending, vec![], None, None, None).await?;
            }
            Err(message) => self.fail(&context_data, message).await?,
        }
        Ok(Action::requeue(Duration::from_secs(constants::RECONCILE_SHORT_FREQUENCY)))
    }

    /// Tries to bind a `Ready` identity of the pool to this claim
    pub async fn bind(&self, context_data: Arc<ContextData>) -> Result<Action, Error> {
        let client = context_data.client.clone();
        let namespace = self.require_namespace()?;
        let lifetime = match self.validate(&context_data) {
            Ok(lifetime) => lifetime,
            Err(message) => {
                self.fail(&context_data, message).await?;
                return Ok(Action::await_change());
            }
        };
        let pool_api: Api<IdentityPool> = Api::namespaced(client.clone(), &namespace);
        let Some(identity_pool) = pool_api.get_opt(&self.spec.identity_pool_name).await? else {
            self.wait(&context_data, format!("IdentityPool {} not found in namespace {namespace}", self.spec.identity_pool_name))
                .await?;
            return Ok(Action::requeue(Duration::from_secs(constants::RECONCILE_LONG_FREQUENCY)));
        };
        // Everything that can fail is checked before locking, so a failure does not need to roll back a lock
        let password = self.read_password(&client, &identity_pool).await?;
        self.check_secret_is_free(&client).await?;

        let identities = match self.lock_identities(&context_data).await? {
            Ok(identities) => identities,
            Err(message) => {
                self.wait(&context_data, message).await?;
                return Ok(Action::requeue(Duration::from_secs(constants::RECONCILE_SHORT_FREQUENCY)));
            }
        };
        let identity_names: Vec<String> = identities.iter().map(|identity| identity.name_any()).collect();
        if let Err(error) = self.create_secret(&client, &identities, &password).await {
            error!("Could not create the secret of IdentityClaim {}, releasing identities {identity_names:?}: {error}", self.name_any());
            self.release(&context_data).await?;
            return Err(error);
        }
        let expires_at = chrono::Utc::now() + chrono::Duration::from_std(lifetime).map_err(|e| Error::UserInputError(e.to_string()))?;
        self.update_status(
            client.clone(),
            IdentityClaimPhaseEnum::Bound,
            identity_names.clone(),
            Some(self.name_any()),
            Some(expires_at.to_rfc3339()),
            None,
        )
        .await?;
        for identity in &identities {
            context_data.send_event(&identity_pool, IdentityPoolEventEnum::Locked, Some(self.holder_name())).await;
            context_data.send_event(identity, IdentityHoprdEventEnum::InUse, Some(self.holder_name())).await;
        }
        context_data.send_event(self, IdentityClaimEventEnum::Bound, Some(identity_names.join(", "))).await;
        info!("IdentityClaim {} in namespace {namespace} bound to identities {identity_names:?} until {expires_at}", self.name_any());
        Ok(Action::requeue(Duration::from_secs(constants::RECONCILE_SHORT_FREQUENCY)))
    }

    /// Releases the identity once the lifetime has elapsed, otherwise schedules the next check
    pub async fn check_expiration(&self, context_data: Arc<ContextData>) -> Result<Action, Error> {
        let expires_at = self
            .status
            .as_ref()
            .and_then(|status| status.expires_at.as_deref())
            .and_then(|text| chrono::DateTime::parse_from_rfc3339(text).ok())
            .or_missing("status.expiresAt")?;
        let remaining = expires_at.signed_duration_since(chrono::Utc::now());
        if remaining > chrono::Duration::zero() {
            let wait = u64::try_from(remaining.num_seconds()).unwrap_or(0).saturating_add(1).min(constants::RECONCILE_LONG_FREQUENCY);
            return Ok(Action::requeue(Duration::from_secs(wait)));
        }
        let client = context_data.client.clone();
        self.release(&context_data).await?;
        self.update_status(client, IdentityClaimPhaseEnum::Expired, vec![], None, None, Some("The lifetime of the claim has elapsed".to_owned()))
            .await?;
        context_data.send_event(self, IdentityClaimEventEnum::Expired, None).await;
        info!("IdentityClaim {} in namespace {} expired", self.name_any(), self.require_namespace()?);
        Ok(Action::await_change())
    }

    /// Handle the deletion of the IdentityClaim resource: the identity returns to the pool
    pub async fn delete(&self, context_data: Arc<ContextData>) -> Result<Action, Error> {
        context_data.send_event(self, IdentityClaimEventEnum::Deleting, None).await;
        self.release(&context_data).await?;
        resource_generics::delete_finalizer(context_data.client.clone(), self).await?;
        info!("IdentityClaim {} in namespace {} deleted", self.name_any(), self.require_namespace()?);
        Ok(Action::await_change())
    }

    /// Unlocks the identities held by this claim and deletes its `Secret`. It is idempotent, so it can be retried
    async fn release(&self, context_data: &Arc<ContextData>) -> Result<(), Error> {
        let client = context_data.client.clone();
        let namespace = self.require_namespace()?;
        let holder = self.holder_name();
        let identity_api: Api<IdentityHoprd> = Api::namespaced(client.clone(), &namespace);
        // Looked up by holder instead of by `status.identityNames`, so a lock that was never recorded in the status is released too
        for identity in identity_api.list(&ListParams::default()).await? {
            let held = identity
                .status
                .as_ref()
                .is_some_and(|status| status.phase == IdentityHoprdPhaseEnum::InUse && status.hoprd_node_name.as_deref() == Some(holder.as_str()));
            if held && identity.spec.identity_pool_name == self.spec.identity_pool_name {
                identity.unlock(context_data.clone()).await?;
            }
        }
        let secret_api: Api<Secret> = Api::namespaced(client, &namespace);
        if let Some(secret) = secret_api.get_opt(&self.name_any()).await? {
            if self.owns(&secret) {
                utils::delete_and_wait(secret_api, &self.name_any()).await?;
            }
        }
        Ok(())
    }

    /// Locks `spec.amount` identities of the pool, all together or none. The inner `Err` is the reason why they cannot be locked yet.
    /// The pool lock is shared with the `Hoprd` nodes, so an identity is never handed out twice.
    /// Identities already held by this claim are returned again, which makes the binding retryable.
    async fn lock_identities(&self, context_data: &Arc<ContextData>) -> Result<Result<Vec<IdentityHoprd>, String>, Error> {
        let client = context_data.client.clone();
        let holder = self.holder_name();
        let amount = usize::try_from(self.spec.amount).unwrap_or(usize::MAX);
        let mut state = context_data.state.write().await;
        let Some(mut identity_pool_arc) = state.get_identity_pool(&self.require_namespace()?, &self.spec.identity_pool_name) else {
            return Ok(Err(format!("IdentityPool {} is not known yet by the operator", self.spec.identity_pool_name)));
        };
        let identity_pool: &mut IdentityPool = Arc::<IdentityPool>::make_mut(&mut identity_pool_arc);
        let mut identities = identity_pool.get_pool_identities(client.clone()).await?;
        identities.sort_by_key(|identity| identity.name_any());
        let phase_of = |identity: &IdentityHoprd| identity.status.as_ref().map(|status| (status.phase, status.hoprd_node_name.clone()));
        let mine: Vec<&IdentityHoprd> = identities
            .iter()
            .filter(|identity| phase_of(identity).is_some_and(|(phase, node)| phase == IdentityHoprdPhaseEnum::InUse && node.as_deref() == Some(holder.as_str())))
            .collect();
        let ready: Vec<&IdentityHoprd> = identities
            .iter()
            .filter(|identity| phase_of(identity).is_some_and(|(phase, _)| phase == IdentityHoprdPhaseEnum::Ready))
            .collect();
        let missing = amount.saturating_sub(mine.len());
        if ready.len() < missing {
            return Ok(Err(format!(
                "Only {} Ready identities available in IdentityPool {}, {} requested",
                mine.len() + ready.len(),
                self.spec.identity_pool_name,
                amount
            )));
        }
        let mut locked: Vec<IdentityHoprd> = mine.into_iter().take(amount).cloned().collect();
        let mut failure: Option<Error> = None;
        for identity in ready.into_iter().take(missing) {
            if let Err(error) = identity.update_phase(client.clone(), IdentityHoprdPhaseEnum::InUse, Some(holder.clone())).await {
                failure = Some(error);
                break;
            }
            if let Err(error) = identity_pool.update_status(client.clone(), IdentityPoolPhaseEnum::Locked).await {
                failure = Some(error);
                break;
            }
            locked.push(identity.clone());
        }
        // The cache is updated even after a failure, as the locks done so far are already counted in the pool status
        state.update_identity_pool(identity_pool.to_owned());
        match failure {
            Some(error) => Err(error),
            None => Ok(Ok(locked)),
        }
    }

    /// Reads the identity password from the `Secret` referenced by the pool
    async fn read_password(&self, client: &Client, identity_pool: &IdentityPool) -> Result<String, Error> {
        let api: Api<Secret> = Api::namespaced(client.clone(), &self.require_namespace()?);
        let secret = api
            .get_opt(&identity_pool.spec.secret_name)
            .await?
            .ok_or_else(|| Error::IdentityIssue(format!("Secret {} of IdentityPool {} not found", identity_pool.spec.secret_name, identity_pool.name_any())))?;
        let password = secret
            .data
            .and_then(|data| data.get(constants::IDENTITY_POOL_IDENTITY_PASSWORD_REF_KEY).cloned())
            .ok_or_else(|| Error::IdentityIssue(format!("Secret {} has no {} key", identity_pool.spec.secret_name, constants::IDENTITY_POOL_IDENTITY_PASSWORD_REF_KEY)))?;
        String::from_utf8(password.0).map_err(|_| Error::IdentityIssue("The identity password is not valid UTF-8".to_owned()))
    }

    /// Whether the `Secret` was created for this claim, by comparing the owner reference
    fn owns(&self, secret: &Secret) -> bool {
        let uid = self.uid();
        uid.is_some() && secret.owner_references().iter().any(|owner| Some(&owner.uid) == uid.as_ref())
    }

    /// The claim `Secret` has the name of the claim, so a pre-existing `Secret` of someone else must never be overwritten
    async fn check_secret_is_free(&self, client: &Client) -> Result<(), Error> {
        let api: Api<Secret> = Api::namespaced(client.clone(), &self.require_namespace()?);
        match api.get_opt(&self.name_any()).await? {
            Some(secret) if !self.owns(&secret) => Err(Error::UserInputError(format!(
                "A Secret named {} that is not owned by this IdentityClaim already exists",
                self.name_any()
            ))),
            _ => Ok(()),
        }
    }

    /// Creates the `Secret` with the single `identities.json` entry that the requester mounts
    async fn create_secret(&self, client: &Client, identities: &[IdentityHoprd], password: &str) -> Result<(), Error> {
        for identity in identities {
            general_purpose::STANDARD
                .decode(identity.spec.identity_file.trim())
                .map_err(|e| Error::IdentityIssue(format!("The identity file of {} is not valid base64: {e}", identity.name_any())))?;
        }
        let mut data: BTreeMap<String, ByteString> = BTreeMap::new();
        data.insert(
            constants::IDENTITY_CLAIM_SECRET_IDENTITIES_FILE.to_owned(),
            ByteString(identities_file_content(password, identities).into_bytes()),
        );
        let mut labels = utils::common_lables(self.name_any(), None, None);
        labels.insert(constants::LABEL_KUBERNETES_IDENTITY_POOL.to_owned(), self.spec.identity_pool_name.clone());
        let secret = Secret {
            metadata: ObjectMeta {
                name: Some(self.name_any()),
                namespace: Some(self.require_namespace()?),
                labels: Some(labels),
                owner_references: Some(vec![self.controller_owner_ref(&()).or_missing("controller owner reference")?]),
                ..ObjectMeta::default()
            },
            data: Some(data),
            type_: Some("Opaque".to_owned()),
            ..Secret::default()
        };
        let api: Api<Secret> = Api::namespaced(client.clone(), &self.require_namespace()?);
        utils::apply(&api, &self.name_any(), &secret).await?;
        Ok(())
    }

    /// Reports that the claim keeps waiting, avoiding a status write (and its event) on every retry
    async fn wait(&self, context_data: &Arc<ContextData>, message: String) -> Result<(), Error> {
        warn!("IdentityClaim {} is pending: {message}", self.name_any());
        let already_reported = self
            .status
            .as_ref()
            .is_some_and(|status| status.phase == IdentityClaimPhaseEnum::Pending && status.message.as_deref() == Some(message.as_str()));
        if !already_reported {
            self.update_status(context_data.client.clone(), IdentityClaimPhaseEnum::Pending, vec![], None, None, Some(message))
                .await?;
        }
        Ok(())
    }

    async fn fail(&self, context_data: &Arc<ContextData>, message: String) -> Result<(), Error> {
        error!("IdentityClaim {} is invalid: {message}", self.name_any());
        context_data.send_event(self, IdentityClaimEventEnum::Failed, Some(message.clone())).await;
        self.update_status(context_data.client.clone(), IdentityClaimPhaseEnum::Failed, vec![], None, None, Some(message)).await
    }

    pub async fn update_status(
        &self,
        client: Client,
        phase: IdentityClaimPhaseEnum,
        identity_names: Vec<String>,
        secret_name: Option<String>,
        expires_at: Option<String>,
        message: Option<String>,
    ) -> Result<(), Error> {
        let api: Api<IdentityClaim> = Api::namespaced(client, &self.require_namespace()?);
        let status = IdentityClaimStatus {
            phase,
            observed_generation: self.metadata.generation.unwrap_or(0),
            identity_names,
            secret_name,
            expires_at,
            message,
        };
        utils::patch_status(&api, &self.require_name()?, &status).await?;
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::identity_hoprd::identity_hoprd_resource::IdentityHoprdSpec;

    const MAX: Duration = Duration::from_secs(48 * 3600);

    #[test]
    fn lifetimes_are_parsed_with_their_unit() {
        assert_eq!(parse_lifetime("30s"), Ok(Duration::from_secs(30)));
        assert_eq!(parse_lifetime("90m"), Ok(Duration::from_secs(5400)));
        assert_eq!(parse_lifetime("48h"), Ok(Duration::from_secs(172800)));
        assert_eq!(parse_lifetime(" 2d "), Ok(Duration::from_secs(172800)));
    }

    #[test]
    fn malformed_lifetimes_are_rejected() {
        for text in ["", "h", "10", "0h", "-1h", "1.5h", "abc", "1w", "99999999999999999999h", "18446744073709551615d"] {
            assert!(parse_lifetime(text).is_err(), "{text}");
        }
    }

    #[test]
    fn lifetime_cannot_exceed_the_maximum() {
        assert!(validate_lifetime("48h", MAX).is_ok());
        assert!(validate_lifetime("2d", MAX).is_ok());
        assert!(validate_lifetime("49h", MAX).is_err());
        assert!(validate_lifetime("3d", MAX).is_err());
    }

    #[test]
    fn holder_name_cannot_collide_with_a_node_name() {
        let claim = IdentityClaim {
            metadata: ObjectMeta {
                name: Some("my-claim".to_owned()),
                ..ObjectMeta::default()
            },
            ..IdentityClaim::default()
        };
        assert_eq!(claim.holder_name(), "claim/my-claim");
        assert!(claim.holder_name().contains('/'));
    }

    fn identity(name: &str, file: &str) -> IdentityHoprd {
        IdentityHoprd {
            metadata: ObjectMeta {
                name: Some(name.to_owned()),
                ..ObjectMeta::default()
            },
            spec: IdentityHoprdSpec {
                identity_file: file.to_owned(),
                node_address: format!("0xnode-{name}"),
                safe_address: format!("0xsafe-{name}"),
                module_address: format!("0xmodule-{name}"),
                ..IdentityHoprdSpec::default()
            },
            ..IdentityHoprd::default()
        }
    }

    #[test]
    fn identities_file_has_one_node_per_identity() {
        let identities = [identity("pool-1", "QUJD\n"), identity("pool-2", "REVG")];
        let json: serde_json::Value = serde_json::from_str(&identities_file_content("secret", &identities)).expect("it is valid JSON");
        let nodes = json["nodes"].as_array().expect("nodes is an array");
        assert_eq!(nodes.len(), 2);
        assert_eq!(json.as_object().map(|object| object.len()), Some(1));
        // The name is both a field of the node and the OTEL_SERVICE_NAME variable
        assert_eq!(nodes[0]["name"], "pool-1");
        assert_eq!(nodes[1]["name"], "pool-2");
        // The identity file is kept in base64, without surrounding whitespace
        assert_eq!(nodes[0]["identity_file"], "QUJD");
        // The variables are a base64 encoded env file, ready to be used once decoded
        let decode = |node: &serde_json::Value| {
            String::from_utf8(general_purpose::STANDARD.decode(node["env_vars"].as_str().expect("env_vars is a string")).expect("env_vars is base64")).expect("env_vars is text")
        };
        assert_eq!(
            decode(&nodes[0]),
            "HOPRD_PASSWORD=secret\nHOPRD_NODE_ADDRESS=0xnode-pool-1\nHOPRD_SAFE_ADDRESS=0xsafe-pool-1\nHOPRD_MODULE_ADDRESS=0xmodule-pool-1\nOTEL_SERVICE_NAME=pool-1\n"
        );
        assert_eq!(
            decode(&nodes[1]),
            "HOPRD_PASSWORD=secret\nHOPRD_NODE_ADDRESS=0xnode-pool-2\nHOPRD_SAFE_ADDRESS=0xsafe-pool-2\nHOPRD_MODULE_ADDRESS=0xmodule-pool-2\nOTEL_SERVICE_NAME=pool-2\n"
        );
        // The variables are only inside env_vars
        assert!(nodes[0].get("password").is_none() && nodes[0].get("safe_address").is_none() && nodes[0].get("node_address").is_none());
    }

    #[test]
    fn amount_is_between_one_and_the_maximum() {
        assert_eq!(validate_amount(1, 10), Ok(1));
        assert_eq!(validate_amount(10, 10), Ok(10));
        assert!(validate_amount(0, 10).is_err());
        assert!(validate_amount(11, 10).is_err());
    }

    #[test]
    fn amount_defaults_to_one() {
        let spec: IdentityClaimSpec = serde_json::from_str(r#"{"identityPoolName":"pool","lifetime":"1h"}"#).expect("the spec is parseable");
        assert_eq!(spec.amount, 1);
        assert_eq!(IdentityClaimStatus::default().identity_names, Vec::<String>::new());
    }

    #[test]
    fn phase_is_displayed_by_name() {
        assert_eq!(IdentityClaimPhaseEnum::Bound.to_string(), "Bound");
        assert_eq!(IdentityClaimStatus::default().phase, IdentityClaimPhaseEnum::Pending);
    }
}
