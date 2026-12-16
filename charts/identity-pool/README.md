# identity-pool

Deploys an `IdentityPool` of the hoprd-operator with its password `Secret` and its `IdentityHoprd` resources, all in the
namespace of the release. The operator only looks for the identities and the secret in the namespace of the pool, so they
always go together. Whatever uses the identities (a `GnosisVPNClient`, a `Hoprd`) must be in that namespace too.

The pool is named like the release.

## Use

```yaml
# values.yaml
network: piz-palu-prod
identityPassword: <password of the identities>
identities:
  piz-palu-prod-node-1:
    identityFile: <base64 of the .hopr-id file>
    nodeAddress: "0x..."
    safeAddress: "0x..."
    moduleAddress: "0x..."
```

```
helm install piz-palu-prod ./charts/identity-pool -n gvpn-e2e --create-namespace -f values.yaml
```

`values-staging.yaml` is a complete example.

## Parameters

### Identity pool

| Name                         | Description                                                                                            | Value       |
| ---------------------------- | ------------------------------------------------------------------------------------------------------ | ----------- |
| `network`                    | Network of the identity pool, e.g. rotsee, dufour, piz-palu-prod                                       | `""`        |
| `identityPassword`           | Password of all the identities of the pool. Required                                                   | `""`        |
| `funding.enabled`            | Enable the auto-funding of the identities                                                              | `false`     |
| `funding.deployerPrivateKey` | Private key of the wallet that funds the identities                                                    | `""`        |
| `funding.schedule`           | Cron schedule of the auto-funding job                                                                  | `0 1 * * 1` |
| `funding.nativeAmount`       | xDai to fund each identity with                                                                        | `0.01`      |
| `identities`                 | Identities of the pool, by name. Each one has identityFile, nodeAddress, safeAddress and moduleAddress | `{}`        |
