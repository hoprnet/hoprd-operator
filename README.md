# Hopr Kubernetes operator

A Kubernetes operator built on top of [kube-rs](https://github.com/clux/kube-rs) project to handle `hoprd` nodes

## Prerequisites

Keep in mind that in order for the wallet to work correctly, the wallet has be compliant with the following requirements:
- Hold a staked developer NFT for the specified network (`rotsee`, `dufour`) 
- Have enough funds in wxHOPR
- Have enough funds in xDAI

## Usage

This operator provides the following CRD:
- **IdentityPool**: This resource manages a pool of identities issued from the same wallet. This resources requires that a previous `Secret` is created holding the private key of the wallet. On the creation of a `IdentityPool` resource, the operator will create the corresponding service account and cronjob for auto-funding. 
Bellow is described the example of a secret holding the required information by the IdentityPool
````
apiVersion: v1
data:
  DEPLOYER_PRIVATE_KEY: ??????
  HOPRD_API_TOKEN: ??????
  IDENTITY_PASSWORD: ???????
kind: Secret
metadata:
  name: hoprd-core-rotsee-wallet
  namespace: core-team
type: Opaque
````
Bellow is described the contents of a sample IdentityPool which has 7 child IdentityHoprd defined, but only 5 of them are being used.
````
apiVersion: hoprnet.org/v1alpha2
kind: IdentityPool
metadata:
  finalizers:
  - hoprds.hoprnet.org/finalizer
  name: hoprd-core-rotsee
  namespace: core-team
spec:
  network: rotsee
  secretName: hoprd-core-rotsee-wallet
status:
  locked: 5
  phase: Ready
  size: 7
````
- **IdentityClaim**: This resource lets a workload that is not a `Hoprd` node (for example, any other pod) borrow `Ready` identities of an `IdentityPool` for a limited time. The `spec.lifetime` is compulsory (`30m`, `24h`, `2d`...) and cannot exceed the maximum configured in the operator (`hoprdOperator.identityClaim.maxLifetimeHours`, `48` by default). The `spec.amount` is the number of identities claimed at once (`1` by default, at most `hoprdOperator.identityClaim.maxAmount`, `30` in the Helm chart). The spec is immutable.
  The claim goes through the phases `Pending` (waiting for enough `Ready` identities, it is retried every few seconds), `Bound`, `Expired` and `Failed` (invalid lifetime or amount). The identities are bound all together or none is, so a claim never holds a partial set. On `Bound`, the operator locks the identities (`status.identityNames`) and creates a `Secret` with the same name as the claim, with a single entry `identities.json`: a JSON with one element per identity under `nodes`.
````
{
  "nodes": [
    {
      "name": "hoprd-core-rotsee-1",
      "identity_file": "<base64 of the identity file>",
      "env_vars": "<base64 of the environment variables file>"
    }
  ]
}
````
  The `identity_file` is kept in base64, as stored in the `IdentityHoprd`, so decode it before writing it as `.hopr-id`. `env_vars` is also base64: once decoded it is a file with one `KEY=value` per line (`HOPRD_PASSWORD`, `HOPRD_NODE_ADDRESS`, `HOPRD_SAFE_ADDRESS`, `HOPRD_MODULE_ADDRESS` and `OTEL_SERVICE_NAME`, set to the name of the identity, which is also the `name` of the node), ready to be used as an env file. The `Secret` value is the JSON itself: Kubernetes already base64-encodes it in `data`, so `kubectl get secret -o jsonpath='{.data.identities\.json}' | base64 -d` returns the JSON above.

  When the lifetime elapses (`status.expiresAt`), or the claim is deleted, the `Secret` is removed and all the identities return to the pool. The lifetime starts counting when the claim is bound, not when it is created.
````
apiVersion: hoprnet.org/v1alpha3
kind: IdentityClaim
metadata:
  name: my-pod-identity
  namespace: core-team
spec:
  identityPoolName: hoprd-core-rotsee
  lifetime: 24h
  amount: 3
````
  The requester only needs RBAC on `identityclaims` (create/get/watch/delete) and on the `Secret`s in its own namespace, and mounts the secret as a volume:
````
volumes:
  - name: hopr-identities
    secret:
      secretName: my-pod-identity
volumeMounts:
  - name: hopr-identities
    mountPath: /app/hoprd-identities
    readOnly: true
````
  Wait for it with `kubectl wait identityclaim/my-pod-identity --for=jsonpath='{.status.phase}'=Bound`. Note that the identities (and their password) are shared with whoever held them before, so the claim does not rotate keys.

- **IdentityHoprd**: This resource manages the identity of a Hoprd resource. A `IdentityHoprd` always belongs to a `IdentityPool`. This resource stores all the information that is needed to be able to run a Hoprd node. It contains the base64 encoded format of the identity file, the peerId, node address, safe address and module address. The only missing part to run the node is the identity password which is stored in the `Secret` referenced by the `IdentityPool` to which this resource belongs. On the creation of a `IdentityHoprd` resource, the operator will create the persistent volume claim. This means that the storage of the node is not linked to the `Hoprd` resource but to the `IdentityHoprd` resources, being able to remove the `Hoprd` resources or scale it down without loosing the database of the `IdentityHoprd`.
Bellow is described the contents of a sample IdentityHoprd which is in used by the HoprdNode named `hoprd-core-rotsee-1`.
````
apiVersion: hoprnet.org/v1alpha2
kind: IdentityHoprd
metadata:
  finalizers:
  - hoprds.hoprnet.org/finalizer
  name: hoprd-core-rotsee-1
  namespace: core-team
  ownerReferences:
  - apiVersion: hoprnet.org/v1alpha2
    controller: true
    kind: IdentityPool
    name: hoprd-core-rotsee
spec:
  identityFile: <ENCODED BAS64 identityFile>
  identityPoolName: hoprd-core-rotsee
  moduleAddress: 0x2031b4494500E7b112342741EFA5f61b2d8E6331
  nativeAddress: 0xa34e407d9ddbe25207f250c4193b42fef68ba903
  peerId: 12D3KooWLDer461CFi1fB5pwQKGT72PAvGFMAxH9ALNwNjG7A5ep
  safeAddress: 0x0CDecAFf277C296665f31aAC0957a3A3151B6159
status:
  hoprdNodeName: hoprd-core-rotsee-1
  phase: InUse
````
- **ClusterHoprd**: This resource manages a cluster of related hoprd nodes. See the [specifications](./charts/hoprd-operator/templates/crd-cluster-hoprd.yaml) for details about what can be configured on a cluster of nodes. On the creation of a `ClusterHoprd` resource, the operator will create a bunch of Hoprd resources with different names and using different `IdentityHoprd` from the same `IdentityPool`. Bellow is described the contents of a sample ClusterHoprd which defines 5 nodes and uses the `IdentityPool` _hoprd-core-rotsee_.
````
apiVersion: hoprnet.org/v1alpha2
kind: ClusterHoprd
metadata:
  finalizers:
  - hoprds.hoprnet.org/finalizer
  name: hoprd-core-rotsee
  namespace: core-team
spec:
  config: |
    hopr:
      chain:
        network: rotsee
        provider: http://gnosis-rpc-provider.rpc-provider.svc.cluster.local:8545
      strategy:
        on_fail_continue: true
        allow_recursive: false
        strategies: []
  deployment:
    resources: |
      limits:
        cpu: 2000m
        memory: 1Gi
      requests:
        cpu: 2000m
        memory: 1Gi
  enabled: true
  identityPoolName: hoprd-core-rotsee
  replicas: 5
  version: 2.1.0
status:
  currentNodes: 5
  phase: Ready
````
- **Hoprd**: This resource manages a single hoprd node. See the [specifications](./charts/hoprd-crds/templates/hoprd.yaml) for details about what can be configured on an specific hoprd node. On the creation of a `Hoprd` resource, the operator will create the corresponding deployment, services, a TLS certificate, and a `ListenerSet` with its routes (HTTPRoute, TCPRoute, UDPRoute) attached to an Envoy Gateway. Telemetry is sent by the nodes to the OTLP endpoint configured in the operator.
Bellow is described the contents of a sample `Hoprd` which belongs to the previously created cluster.
````
apiVersion: hoprnet.org/v1alpha2
kind: Hoprd
metadata:
  finalizers:
  - hoprds.hoprnet.org/finalizer
  name: hoprd-core-rotsee-1
  namespace: core-team
  ownerReferences:
  - apiVersion: hoprnet.org/v1alpha2
    controller: true
    kind: ClusterHoprd
    name: hoprd-core-rotsee
spec:
  config: |
    hopr:
      chain:
        network: rotsee
        provider: http://gnosis-rpc-provider.rpc-provider.svc.cluster.local:8545
      strategy:
        on_fail_continue: true
        allow_recursive: false
        strategies: []
  deleteDatabase: false
  deployment:
    resources: |
      limits:
        cpu: 2000m
        memory: 1Gi
      requests:
        cpu: 2000m
        memory: 1Gi
  enabled: true
  identityName: hoprd-core-rotsee-1
  identityPoolName: hoprd-core-rotsee
  version: 2.1.0
status:
  identityName: hoprd-core-rotsee-1
  phase: Running
````

Note: Keep in mind that the `network` attributes of a node cannot be modified.

- **GnosisVPNClient**: This resource runs a Gnosis VPN client in a [KubeVirt](https://kubevirt.io) virtual machine (KubeVirt must be installed in the cluster). It is independent of the `ClusterHoprd` resources: there is no cluster of clients. It locks an `IdentityHoprd` of an `IdentityPool`, like a `Hoprd` node does, and releases it when it is deleted. The network of the client is the one of the pool. See the [specifications](./charts/hoprd-crds/templates/gnosis-vpn-client.yaml) for the fields that can be configured.
Bellow is described the contents of a sample GnosisVPNClient:
````
apiVersion: hoprnet.org/v1alpha1
kind: GnosisVPNClient
metadata:
  name: gvpn-client-1
  namespace: core-team
spec:
  identityPoolName: hoprd-core-rotsee
  identityName: hoprd-core-rotsee-1
  version: snapshot        # snapshot, experimental, a release (1.3.0) or a published pre-release build (1.4.2+commit.1234f3e, 1.4.2+pr.1234)
  ingressPorts:            # VPN traffic allowed in from anywhere. Nothing is allowed in when it is not set
  - protocol: UDP
    port: 51820
````
On the creation, the operator creates a `Secret` with the cloud-init user-data, a `NetworkPolicy` and a `VirtualMachine` (`runStrategy: Always`, ephemeral root disk) that are owned by the resource. The virtual machine boots the image `gnosis-vpn-client-vm` (`images/gnosis-vpn-client-vm`, configured with `gnosis_vpn_client.image`), which already contains one entrypoint script (`/opt/gnosisvpn/gvpn-vm`), git, the guest agent and a 20 GB disk. The user-data only carries the data of the client: the installation inputs (including the log level), the optional `clientMemoryMax` (as an input, the script writes the systemd drop-in) and the identity (`hopr.id` and `hopr.pass`, written before anything is installed), and starts `gvpn-vm run` as a transient systemd unit (`systemd-run`): cloud-init finishes in seconds instead of staying busy for the whole test, the run has its own cgroup and its own `systemctl status`/`journalctl -u gvpn-vm`, and the image needs no unit file. It runs the phases `download`, `dependencies`, `install`, `warmup`, `checkout` and `test` (all but `download` and `install` only when the client has a `spec.test`) and records the state in `/var/lib/gnosisvpn/state.json` (`gvpn-vm status`). `download` fetches the `gnosis_vpn-client` Debian package from the Artifact Registry (or the `snapshot`/`experimental` channel), `dependencies` installs nix (with flakes) for the test, `test` runs the script as root (an executable of the repository, or a command such as `nix`) and `install` installs it and runs `gnosis_vpn-ctl start-client` once, which only bootstraps the client and does not connect to any destination. A change in the spec recreates the virtual machine.
The `status.phase` goes from `Initializing` to `Installing` once the virtual machine is created, and to `Ready` when the installation has finished and `gnosis_vpn-ctl status` reports the client running with exit nodes. It is `Failed` if the installation fails or the client is not ready 15 minutes after the virtual machine was created. The operator checks it by running a script in the guest through the QEMU guest agent (`virsh qemu-agent-command` in the `compute` container of the `virt-launcher` pod, which needs `pods/exec` permission). It uses the virtio channel instead of the network of the guest, so it keeps working when the VPN killswitch of the guest drops all its traffic.
The serial console of the guest, which includes the installation and the log of the client (`/var/log/gnosisvpn/gnosisvpn.log`), is the log of the `guest-console-log` container of the `virt-launcher` pod:
````
kubectl logs -n core-team -l kubevirt.io=virt-launcher,vm.kubevirt.io/name=gvpn-client-1 -c guest-console-log
````

## Development

1. Use `kubectl apply -f hoprds.hoprnet.org.yaml` to create the CustomResourceDefinition inside Kubernetes.
2. Build the project with `cargo build`. If the build fails, make sure `libssl-dev` is available.
3. Run the operator using `cargo run`. It will run outside of the Kubernetes cluster and connect to the Kubernetes REST API using the account inside the `KUBECONFIG` automatically.

Finally, a custom `Hoprd` resource can be created with `kubectl apply -f hoprd-node-1.yaml`. A new deployment with `Hoprd` node will be created. 


### CRD

Include a given CRD into the Rust code:
````
kopium certificates.cert-manager.io -A > src/certificate.rs
````

### Container
Build the hoprd-operator container using in the repo root:

```shell
docker build -t europe-west3-docker.pkg.dev/hoprassociation/docker-images/hoprd-operator:latest .
```


