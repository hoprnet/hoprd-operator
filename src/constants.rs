// Operator Constants
pub const RECONCILE_SHORT_FREQUENCY: u64 = 10;
pub const RECONCILE_LONG_FREQUENCY: u64 = 30;
pub const OPERATOR_ENVIRONMENT: &str = "OPERATOR_ENVIRONMENT";
pub const OPERATOR_FINALIZER: &str = "hoprds.hoprnet.org/finalizer";
pub const OPERATOR_JOB_TIMEOUT: u64 = 300;
// This value `OPERATOR_NODE_SYNC_TIMEOUT` should be lower than 295
pub const OPERATOR_NODE_SYNC_TIMEOUT: u32 = 290;
pub const IDENTITY_POOL_WALLET_DEPLOYER_PRIVATE_KEY_REF_KEY: &str = "DEPLOYER_PRIVATE_KEY";
pub const IDENTITY_POOL_WALLET_PRIVATE_KEY_REF_KEY: &str = "PRIVATE_KEY";
pub const IDENTITY_POOL_IDENTITY_PASSWORD_REF_KEY: &str = "IDENTITY_PASSWORD";

// Identity claims
/// Prefix of the holder name stored in `IdentityHoprd.status.hoprdNodeName` while a claim holds the identity
pub const IDENTITY_CLAIM_HOLDER_PREFIX: &str = "claim/";
/// Single key of the `Secret` created for a bound claim: a JSON with one element per identity under `nodes`
pub const IDENTITY_CLAIM_SECRET_IDENTITIES_FILE: &str = "identities.json";

// Gnosis VPN clients
/// Prefix of the holder name stored in `IdentityHoprd.status.hoprdNodeName` while a `GnosisVPNClient` holds the identity.
/// It contains a `/`, which a Hoprd node name can never have, so it cannot collide with a node
pub const GNOSIS_VPN_CLIENT_HOLDER_PREFIX: &str = "gvpn-client/";
/// Value of the `app.kubernetes.io/component` label of the resources of a `GnosisVPNClient`
pub const GNOSIS_VPN_CLIENT_COMPONENT: &str = "gnosis-vpn-client";
/// Seconds the guest has to finish the installation and get its exit nodes before the client is marked as `Failed`
pub const GNOSIS_VPN_INSTALL_TIMEOUT_SECONDS: i64 = 900;
/// Label of the `GnosisVPNClient`s of a `GnosisVPNTestRun`, with the name of the run as value
pub const LABEL_TEST_RUN: &str = "hoprnet.org/test-run";
pub const LABEL_TEST_SCENARIO: &str = "hoprnet.org/test-scenario";
/// Labels of the `GnosisVPNClient`s of a run with the test case they run and the environment they run in
pub const LABEL_TEST_CASE: &str = "hoprnet.org/test-case";
pub const LABEL_TEST_ENVIRONMENT: &str = "hoprnet.org/test-environment";
/// The OTLP collector only accepts the traffic of the pods with this label (its NetworkPolicy `hoprnet-collector-allow-otlp-senders`)
pub const LABEL_OPENTELEMETRY_ACCESS: &str = "network-policy.hoprnet.org/opentelemetry";
/// Extra seconds that a run is given on top of the install and script limits before it is failed
pub const GNOSIS_VPN_TEST_RUN_MARGIN_SECONDS: i64 = 300;
/// User of the guest that runs the Gnosis VPN client. The client refuses to run as root
pub const GNOSIS_VPN_GUEST_USER: &str = "ubuntu";

// Annotations
pub const ANNOTATION_LAST_CONFIGURATION: &str = "kubectl.kubernetes.io/last-applied-configuration";
pub const ANNOTATION_IDENTITY_POOL_DELETION_ACCOUNTED: &str = "hoprds.hoprnet.org/identity-pool-deletion-accounted";

// Labels
pub const LABEL_KUBERNETES_NAME: &str = "app.kubernetes.io/name";
pub const LABEL_KUBERNETES_INSTANCE: &str = "app.kubernetes.io/instance";
pub const LABEL_KUBERNETES_COMPONENT: &str = "app.kubernetes.io/component";

pub const LABEL_KUBERNETES_IDENTITY_POOL: &str = "hoprds.hoprnet.org/identitypool";
pub const LABEL_NODE_ADDRESS: &str = "hoprds.hoprnet.org/nodeAddress";
pub const LABEL_NODE_SAFE_ADDRESS: &str = "hoprds.hoprnet.org/safeAddress";
pub const LABEL_NODE_MODULE_ADDRESS: &str = "hoprds.hoprnet.org/moduleAddress";
pub const LABEL_NODE_NETWORK: &str = "hoprds.hoprnet.org/network";
pub const LABEL_NODE_CLUSTER: &str = "hoprds.hoprnet.org/cluster";

// Kubernetes Specs
pub const HOPR_DOCKER_REGISTRY: &str = "europe-west3-docker.pkg.dev";
pub const HOPR_DOCKER_IMAGE_NAME: &str = "hoprassociation/docker-images/hoprd";

// Image used by the init container and by the job that deletes the database of the nodes.
// It uses a floating tag on purpose, so it keeps receiving the security patches of alpine
pub const ALPINE_IMAGE: &str = "alpine:latest";

// HOPRD Arguments
pub const HOPRD_IDENTITY_FILE: &str = "HOPRD_IDENTITY_FILE";
pub const HOPRD_CONFIGURATION: &str = "HOPRD_CONFIGURATION";
pub const HOPRD_PASSWORD: &str = "HOPRD_PASSWORD";
pub const HOPRD_NODE_ADDRESS: &str = "HOPRD_NODE_ADDRESS";
pub const HOPRD_SAFE_ADDRESS: &str = "HOPRD_SAFE_ADDRESS";
pub const HOPRD_MODULE_ADDRESS: &str = "HOPRD_MODULE_ADDRESS";
pub const HOPRD_HOST: &str = "HOPRD_HOST";
pub const HOPRD_API: &str = "HOPRD_API";
/// Port of the hoprd API container, exposed by the `<name>-api` Service and reached through the Gateway
pub const API_PORT: i32 = 3001;
pub const OTEL_SERVICE_NAME: &str = "OTEL_SERVICE_NAME";
pub const HOPRD_OTLP_ENDPOINT: &str = "HOPRD_OTLP_ENDPOINT";
pub const HOPRD_OTEL_SIGNALS: &str = "HOPRD_OTEL_SIGNALS";
pub const HOPRD_METRIC_EXPORT_INTERVAL: &str = "HOPRD_METRIC_EXPORT_INTERVAL";
pub const HOPRD_OTEL_EXPORT_LABELS: &str = "HOPRD_OTEL_EXPORT_LABELS";

/// The OTLP collector the clients send their metrics to: its namespace, the value of its label `app.kubernetes.io/instance` and its ports
pub const OTLP_COLLECTOR_NAMESPACE: &str = "opentelemetry";
pub const OTLP_COLLECTOR_INSTANCE: &str = "opentelemetry.opentelemetry-kube-stack-hoprnet";
pub const OTLP_GRPC_PORT: i32 = 4317;
pub const OTLP_HTTP_PORT: i32 = 4318;
