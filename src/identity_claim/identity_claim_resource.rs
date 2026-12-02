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
}

/// The status object of `IdentityClaim`
#[derive(Serialize, Deserialize, Debug, PartialEq, Clone, JsonSchema, Default)]
#[serde(rename_all = "camelCase")]
pub struct IdentityClaimStatus {
    pub phase: IdentityClaimPhaseEnum,
    pub observed_generation: i64,
    /// Name of the `IdentityHoprd` that is bound to this claim
    pub identity_name: Option<String>,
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

/// Content of the `.env-hoprd` file stored in the claim `Secret`
fn env_file_content(password: &str, identity: &IdentityHoprd) -> String {
    format!(
        "{}={}\n{}={}\n{}={}\n",
        constants::HOPRD_PASSWORD,
        password,
        constants::HOPRD_SAFE_ADDRESS,
        identity.spec.safe_address,
        constants::HOPRD_MODULE_ADDRESS,
        identity.spec.module_address
    )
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

    /// Handle the creation of the IdentityClaim resource
    pub async fn create(&self, context_data: Arc<ContextData>) -> Result<Action, Error> {
        let client = context_data.client.clone();
        resource_generics::add_finalizer(client.clone(), self).await;
        match validate_lifetime(&self.spec.lifetime, Self::max_lifetime(&context_data)) {
            Ok(_) => {
                context_data.send_event(self, IdentityClaimEventEnum::Initialized, None).await;
                self.update_status(client, IdentityClaimPhaseEnum::Pending, None, None, None, None).await?;
            }
            Err(message) => self.fail(&context_data, message).await?,
        }
        Ok(Action::requeue(Duration::from_secs(constants::RECONCILE_SHORT_FREQUENCY)))
    }

    /// Tries to bind a `Ready` identity of the pool to this claim
    pub async fn bind(&self, context_data: Arc<ContextData>) -> Result<Action, Error> {
        let client = context_data.client.clone();
        let namespace = self.require_namespace()?;
        let lifetime = match validate_lifetime(&self.spec.lifetime, Self::max_lifetime(&context_data)) {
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

        let Some(identity) = self.lock_identity(&context_data).await? else {
            self.wait(&context_data, format!("No Ready identity available in IdentityPool {}", self.spec.identity_pool_name))
                .await?;
            return Ok(Action::requeue(Duration::from_secs(constants::RECONCILE_SHORT_FREQUENCY)));
        };
        let identity_name = identity.name_any();
        if let Err(error) = self.create_secret(&client, &identity, &password).await {
            error!("Could not create the secret of IdentityClaim {}, releasing identity {identity_name}: {error}", self.name_any());
            self.release(&context_data).await?;
            return Err(error);
        }
        let expires_at = chrono::Utc::now() + chrono::Duration::from_std(lifetime).map_err(|e| Error::UserInputError(e.to_string()))?;
        self.update_status(
            client.clone(),
            IdentityClaimPhaseEnum::Bound,
            Some(identity_name.clone()),
            Some(self.name_any()),
            Some(expires_at.to_rfc3339()),
            None,
        )
        .await?;
        context_data.send_event(&identity_pool, IdentityPoolEventEnum::Locked, Some(self.holder_name())).await;
        context_data.send_event(&identity, IdentityHoprdEventEnum::InUse, Some(self.holder_name())).await;
        context_data.send_event(self, IdentityClaimEventEnum::Bound, Some(identity_name.clone())).await;
        info!("IdentityClaim {} in namespace {namespace} bound to identity {identity_name} until {expires_at}", self.name_any());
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
        self.update_status(client, IdentityClaimPhaseEnum::Expired, None, None, None, Some("The lifetime of the claim has elapsed".to_owned()))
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
        // Looked up by holder instead of by `status.identityName`, so a lock that was never recorded in the status is released too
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

    /// Locks a `Ready` identity of the pool. The pool lock is shared with the `Hoprd` nodes, so an identity is never handed out twice.
    /// An identity already held by this claim is returned again, which makes the binding retryable.
    async fn lock_identity(&self, context_data: &Arc<ContextData>) -> Result<Option<IdentityHoprd>, Error> {
        let client = context_data.client.clone();
        let holder = self.holder_name();
        let mut state = context_data.state.write().await;
        let Some(mut identity_pool_arc) = state.get_identity_pool(&self.require_namespace()?, &self.spec.identity_pool_name) else {
            warn!("IdentityPool {} is not known yet by the operator", self.spec.identity_pool_name);
            return Ok(None);
        };
        let identity_pool: &mut IdentityPool = Arc::<IdentityPool>::make_mut(&mut identity_pool_arc);
        let mut identities = identity_pool.get_pool_identities(client.clone()).await?;
        identities.sort_by_key(|identity| identity.name_any());
        let phase_of = |identity: &IdentityHoprd| identity.status.as_ref().map(|status| (status.phase, status.hoprd_node_name.clone()));
        let already_mine = identities
            .iter()
            .find(|identity| phase_of(identity).is_some_and(|(phase, node)| phase == IdentityHoprdPhaseEnum::InUse && node.as_deref() == Some(holder.as_str())));
        let ready = identities.iter().find(|identity| phase_of(identity).is_some_and(|(phase, _)| phase == IdentityHoprdPhaseEnum::Ready));
        if let Some(identity) = already_mine {
            return Ok(Some(identity.clone()));
        }
        let Some(identity) = ready else {
            return Ok(None);
        };
        identity.update_phase(client.clone(), IdentityHoprdPhaseEnum::InUse, Some(holder)).await?;
        identity_pool.update_status(client, IdentityPoolPhaseEnum::Locked).await?;
        state.update_identity_pool(identity_pool.to_owned());
        Ok(Some(identity.clone()))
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

    /// Creates the `Secret` with the files that the requester mounts: `.hopr.id` and `.env-hoprd`
    async fn create_secret(&self, client: &Client, identity: &IdentityHoprd, password: &str) -> Result<(), Error> {
        let identity_file = general_purpose::STANDARD
            .decode(identity.spec.identity_file.trim())
            .map_err(|e| Error::IdentityIssue(format!("The identity file of {} is not valid base64: {e}", identity.name_any())))?;
        let mut data: BTreeMap<String, ByteString> = BTreeMap::new();
        data.insert(constants::IDENTITY_CLAIM_SECRET_IDENTITY_FILE.to_owned(), ByteString(identity_file));
        data.insert(constants::IDENTITY_CLAIM_SECRET_ENV_FILE.to_owned(), ByteString(env_file_content(password, identity).into_bytes()));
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
            self.update_status(context_data.client.clone(), IdentityClaimPhaseEnum::Pending, None, None, None, Some(message))
                .await?;
        }
        Ok(())
    }

    async fn fail(&self, context_data: &Arc<ContextData>, message: String) -> Result<(), Error> {
        error!("IdentityClaim {} is invalid: {message}", self.name_any());
        context_data.send_event(self, IdentityClaimEventEnum::Failed, Some(message.clone())).await;
        self.update_status(context_data.client.clone(), IdentityClaimPhaseEnum::Failed, None, None, None, Some(message)).await
    }

    pub async fn update_status(
        &self,
        client: Client,
        phase: IdentityClaimPhaseEnum,
        identity_name: Option<String>,
        secret_name: Option<String>,
        expires_at: Option<String>,
        message: Option<String>,
    ) -> Result<(), Error> {
        let api: Api<IdentityClaim> = Api::namespaced(client, &self.require_namespace()?);
        let status = IdentityClaimStatus {
            phase,
            observed_generation: self.metadata.generation.unwrap_or(0),
            identity_name,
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

    #[test]
    fn env_file_has_the_three_variables() {
        let identity = IdentityHoprd {
            spec: IdentityHoprdSpec {
                safe_address: "0xsafe".to_owned(),
                module_address: "0xmodule".to_owned(),
                ..IdentityHoprdSpec::default()
            },
            ..IdentityHoprd::default()
        };
        assert_eq!(
            env_file_content("secret", &identity),
            "HOPRD_PASSWORD=secret\nHOPRD_SAFE_ADDRESS=0xsafe\nHOPRD_MODULE_ADDRESS=0xmodule\n"
        );
    }

    #[test]
    fn phase_is_displayed_by_name() {
        assert_eq!(IdentityClaimPhaseEnum::Bound.to_string(), "Bound");
        assert_eq!(IdentityClaimStatus::default().phase, IdentityClaimPhaseEnum::Pending);
    }
}
