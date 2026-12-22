# Two small Kubernetes nodes behind a load balancer

How `main` reaches two Oracle Cloud Always Free machines (1/8 OCPU, 1 GB each), and how their load balancer gets its certificate. The machines, the load balancer and the IAM users are made by hand; this page covers what the repository automates and what it expects to find.

## Layout

```
client -> load balancer :443 (TLS) -> node 1 :80 -> Envoy -> user, board
                                   -> node 2 :80 -> Envoy -> user, board
```

- Each node is its own single-node k3s cluster with Envoy Gateway and the same Helm release (`deploy/helm/blueprint` with `deploy/oracle-k3s/values.yaml`). They share the database, Redis and the event broker.
- Two clusters instead of one: a 1 GB machine has no room for a highly available control plane, and a broken node must not take the other one down.
- **Compromise (cost)**: a node has no memory for a second pod, so a service is down on its node while it changes (`strategy: Recreate`). The load balancer sends traffic to the other node meanwhile.
- Rate limits count per Envoy, so the effective limit is up to twice the configured one.

What differs between the nodes is in `/opt/mbr-deploy/node.yaml`, a values file on each node: the outbound ports of its Secrets (`networkPolicy.externalEgressPorts`), on node 2 `services.user.jobs.purge-withdrawn.enabled: false`, because one nightly run is enough, and the secret of a trusted front end (`gateway.trustedClient.secret`, [deploy-k8s.md](deploy-k8s.md)). Only root can read it.

## What the load balancer needs

| Setting | Value |
|---|---|
| Backend set `rust` | Both nodes, port 80, round robin. Health check `GET /.well-known/jwks.json` = 200 every 10 s, timeout 5 s, 3 retries |
| Backend set `acme` | Both nodes, port 8888. Health check: TCP port 80, since nothing listens on 8888 between renewals |
| Listener 80 | Redirects to HTTPS. Let's Encrypt follows the redirect |
| Listener 443 | TLS, default backend set `rust`, routing policy: paths that start with `/.well-known/acme-challenge/` go to `acme` |
| Network | Outbound from the load balancer to both nodes on 80 and 8888. The nodes accept neither from the internet |

Envoy trusts `X-Forwarded-For` only from the load balancer's subnet (`gateway.xffTrustedCIDRs`).

## Deploy

The `micro` workflow (`.github/workflows/micro.yml`) runs on every change of `main` that reaches the nodes.

1. Builds both images, runs the smoke test on them in 256 MB containers, and pushes the same images to GHCR with a build provenance and an SBOM attestation each ([Provenance](#provenance)). The packages must be public: the nodes pull without credentials.
2. Verifies both attestations of both images, then checks that both nodes are in service. If one is not, it stops here.
3. Applies the database migrations.
4. For each node: out of the load balancer, `helm upgrade` through OCI Run Command, back into the load balancer, and only then the next node (`scripts/micro/roll.sh`).
5. Runs the smoke test through the load balancer.

On a node, `scripts/micro/node.sh` accepts only commits of `main`. It stops the two apps first and keeps Helm slow: the API server of so small a node exits when an upgrade makes it miss its database deadlines. It waits for the pods, for Envoy when its settings changed, and for ten good answers in a row; otherwise it rolls back to the last Helm revision that was healthy on this node (`/opt/mbr-deploy/good`).

| Result on a node | Load balancer | Workflow |
|---|---|---|
| Deployed | Back in | Continues |
| Failed, previous release is healthy again | Back in | Stops, red |
| Failed, rollback failed too, or no answer | Stays out | Stops, red |

Run Command starts a command within about five minutes, so a deploy takes a while even when nothing goes wrong.

### Provenance

The `publish` job attests each pushed image by its digest with GitHub artifact attestations[^attest]: a SLSA build provenance (`actions/attest-build-provenance`) and an SPDX SBOM made by Syft (`anchore/sbom-action`, `actions/attest`). Both are stored with the image in GHCR and in the repository's attestations. The `deploy` job verifies them before it touches a node. Check an image by hand:

```sh
gh attestation verify oci://ghcr.io/paracosmos/mbr-user:<commit> --repo paracosmos/microservices-blueprint-rust \
  --signer-workflow paracosmos/microservices-blueprint-rust/.github/workflows/micro.yml --source-ref refs/heads/main
gh attestation verify oci://ghcr.io/paracosmos/mbr-user:<commit> --repo paracosmos/microservices-blueprint-rust \
  --predicate-type https://spdx.dev/Document/v2.3 --format json | jq '.[0].verificationResult.statement.predicate.packages | length'
```

The check in the same workflow shows that publishing worked; the check that protects a deployment is the one run by whoever pulls. **Compromise**: the nodes still pull by tag, not by digest: `node.sh` takes the commit as its only argument. A tag replaced between the check and the pull would go unnoticed; only this workflow pushes these tags. The fly.io images are not attested: `flyctl` pushes them to fly's registry.

### Migrations only add

During a deploy, and after a rollback, the old release runs on the new schema. So a migration may add, and removes only in a later release, when nothing uses the old form any more. `scripts/db/check-expand.sh` checks this on pull requests. A deliberate exception carries a line `-- contract: <reason>` in the SQL file.

### New settings and Secrets

Secrets are not part of a deploy. Before merging a change that needs a new required variable, add it on **both** nodes:

```sh
kubectl -n blueprint patch secret user-secrets --type merge -p "$(jq -n --arg v "$VALUE" '{stringData: {APP__NEW__KEY: $v}}')"
```

### Repair

A node that failed stays out of the load balancer, and the next automatic deploy stops at step 2. Then:

- **Deploy again**: fix the cause on `main`, run the `micro` workflow by hand and choose the node (`1` or `2`). Only the other node must be healthy.
- **Put it back as it is**: first make sure that no old command waits for the node, since it would deploy while the node serves. The scripts cancel theirs, but a killed job cannot. `oci instance-agent command-execution list --compartment-id <id> --instance-id <id>` shows no `ACCEPTED` or `IN_PROGRESS`; `oci instance-agent command cancel --command-id <id>` removes one. If the deploy stopped while the apps were down, start them: `kubectl -n blueprint scale deployment/user deployment/board --replicas=1`. Then, when all its pods are ready and it answers 200 ten times in a row on `/.well-known/jwks.json` and `/api/v1/posts`, set the backend online again:

  ```sh
  oci lb backend update --load-balancer-id "$LB_ID" --backend-set-name rust --backend-name <node ip>:80 \
    --weight 1 --backup false --drain false --offline false
  ```

When a node never takes a command, its agent may be waiting: after a refused request (for example before the IAM policy existed) it tries again only after up to two hours. `snap restart oracle-cloud-agent` on the node ends the wait.

A cancelled workflow can leave a node out as well; the same steps apply. GitHub keeps only one waiting run per concurrency group, so a newer run can replace a waiting deploy: run `micro` by hand if the latest commit was not deployed.

### Scripts on the nodes

`node.sh` and the responder are installed, not deployed: a deploy warns when the node's `node.sh` is not the one of the commit. Install both as root after a change:

```sh
install -d -m 700 /opt/mbr-deploy /opt/mbr-deploy/bin      # Helm goes to bin/helm
install -m 700 scripts/micro/node.sh /opt/mbr-deploy/node.sh
install -d -m 755 /usr/local/lib/mbr
install -m 644 scripts/micro/acme-responder.py /usr/local/lib/mbr/acme-responder.py
```

`/etc/sudoers.d/110-mbr-deploy` lets the Run Command user start these two commands as root and nothing else:

```
ocarun ALL=(root) NOPASSWD: /opt/mbr-deploy/node.sh ^deploy [0-9a-f]{40}$, /opt/mbr-deploy/node.sh ^acme [A-Za-z0-9_-]{43}$
```

### k3s on the nodes

k3s cleans its SQLite database every few minutes and exits when one pass takes longer than 5 seconds (`Transaction commit failed` in `journalctl -u k3s`). On so small a node a deploy can slow it down that much. Give it a minute, as root on each new node:

```sh
echo KINE_COMPACT_TIMEOUT=60s > /etc/default/k3s
systemctl restart k3s   # the pods keep running
```

On a node in service, take it out of the load balancer first. The k3s installer does not touch this file.

#### Secrets encryption

Kubernetes stores Secrets unencrypted in its datastore by default[^k8ssecrets]; k3s encrypts them with AES-CBC when the server runs with `secrets-encryption`. A new node gets it in `/etc/rancher/k3s/config.yaml` before k3s first starts:

```yaml
secrets-encryption: true
```

A node that runs without it follows k3s's procedure for an existing single server (k3s v1.33.10, v1.34.6, v1.35.3 or later)[^k3senc], out of the load balancer, as root. Copy the datastore first (`systemctl stop k3s`, copy `/var/lib/rancher/k3s/server/db`, `systemctl start k3s`); the copy holds the Secrets in plain text, so delete it once the node is back in service.

```sh
k3s secrets-encrypt status         # Encryption Status: Disabled
k3s secrets-encrypt enable
echo 'secrets-encryption: true' >> /etc/rancher/k3s/config.yaml
systemctl restart k3s
k3s secrets-encrypt status         # Current Rotation Stage: start
k3s secrets-encrypt rotate-keys    # encrypts the existing Secrets with a new key
systemctl restart k3s
k3s secrets-encrypt status         # Enabled, reencrypt_finished, All hashes match
```

The key is in `/var/lib/rancher/k3s/server/cred/encryption-config.json`. A copy of the datastore taken later can be read only with that key, so back up both together. A command that times out on a busy node may still have run: read `status` before repeating it.

### Oracle Cloud Agent and snapd

Run Command needs the Oracle Cloud Agent, which Ubuntu images carry as a snap. A snap is an xz-compressed squashfs image: when a node short of memory drops the agent's code from its page cache, the next access decompresses a whole 128 KB block again. On these nodes the agent and snapd spent more than twice the CPU of k3s on that, used up the CPU share of the machine (steal around 75 % for minutes) and left too little for k3s during a deploy.

So both run from an unpacked copy on the disk, bind-mounted over the snap's revision each time the service starts. The copy takes about 500 MB. Average over nine minutes without a deploy:

| | Steal before | Steal after | Idle before | Idle after |
|---|---|---|---|---|
| Node 1 (k3s restarted as well) | 44 % | 11 % | 39 % | 81 % |
| Node 2 | 44 % | 18 % | 40 % | 72 % |

**Compromise**: snapd checks the signature of the compressed image, not of the copy. Only root can write to the copy.

Install it out of the load balancer (`daemon-reload` can start a pending update, see [System updates](#system-updates)), as `/usr/local/lib/mbr/snap-unpack`, mode 755:

```sh
#!/bin/bash
# snap-unpack <snap>: bind-mounts an unpacked copy over the current revision. Does nothing when it is already there.
set -eu
name=$1; rev=$(readlink "/snap/$name/current"); at=/snap/$name/$rev; copy=/var/lib/mbr/snap/$name/$rev
exec 9>"/run/mbr-snap-$name.lock"; flock 9
[ "$(findmnt -n -o FSTYPE --mountpoint "$at" | tail -1)" = squashfs ] || exit 0
if [ ! -e "$copy.done" ]; then
  rm -rf "$copy"; mkdir -p "$copy"; cp -a "$at/." "$copy/"; touch "$copy.done"
fi
mount --bind "$copy" "$at"; mount -o remount,bind,ro,nodev "$at"
# Copies of revisions that snapd has removed.
for old in "/var/lib/mbr/snap/$name"/*.done; do old=${old%.done}; [ -e "/snap/$name/${old##*/}" ] || rm -rf "$old" "$old.done"; done
```

Then, as root:

```sh
A=snap.oracle-cloud-agent.oracle-cloud-agent
drop() { # unit, snap
  install -d "/etc/systemd/system/$1.d"
  printf '[Service]\nExecStartPre=-+/usr/local/lib/mbr/snap-unpack %s\nTimeoutStartSec=15min\nTimeoutStopSec=10min\n' "$2" > "/etc/systemd/system/$1.d/10-mbr-unpack.conf"
}
drop $A.service oracle-cloud-agent; drop $A-updater.service oracle-cloud-agent; drop snapd.service snapd
/usr/local/lib/mbr/snap-unpack oracle-cloud-agent; /usr/local/lib/mbr/snap-unpack snapd
systemctl daemon-reload
systemctl restart $A.service $A-updater.service
systemctl restart snapd.service
```

The long stop timeout matters: when systemd kills a slow snapd, `snapd.failure.service` puts the previous snapd revision back. A new revision of either snap gets its copy when its service starts. To undo it, remove the three `10-mbr-unpack.conf` files and `snap-unpack`, reboot, and delete `/var/lib/mbr/snap`.

### System updates

Ubuntu installs its updates on every server between 6:00 and 7:00 UTC, which slows both nodes down at the same time. Move node 2 by twelve hours.

Take the node out of the load balancer first: `daemon-reload` draws the random delay of every timer again, so a pending update can start at once and keep the node busy for half an hour. As root:

```sh
install -d /etc/systemd/system/apt-daily-upgrade.timer.d
printf '[Timer]\nOnCalendar=\nOnCalendar=*-*-* 18:00\n' > /etc/systemd/system/apt-daily-upgrade.timer.d/stagger.conf
systemctl daemon-reload
systemctl restart apt-daily-upgrade.timer
systemctl is-active apt-daily.service apt-daily-upgrade.service   # "activating": an update is running
```

Put the node back when both are `inactive` and it is healthy ([Repair](#repair)).

## Certificate

The `micro-cert` workflow checks the served certificate every week and renews it when 30 days or less are left (`scripts/micro/renew-cert.sh`).

1. `node.sh acme <thumbprint>` starts a small responder on both nodes for 30 minutes. The answer to an HTTP-01 challenge is the token plus the thumbprint of the account key, so the nodes get no secret.
2. The script asks Let's Encrypt only after every domain answered ten times in a row: failed validations are limited to five per hour.
3. It uploads the certificate with its new key, changes the listener and checks every domain. If that fails, the previous certificate goes back. The previous certificate stays on the load balancer.

Run by hand with `staging` to try everything except the listener, or with `force` for a new certificate now (Let's Encrypt allows five a week for the same names).

- GitHub mails the person who last changed the schedule when a scheduled run fails.
- GitHub switches scheduled workflows of a public repository off after 60 days without a commit. Check that `micro-cert` is enabled when the repository was quiet.
- **Without GitHub**: run `scripts/micro/renew-cert.sh renew` on any machine with lego, openssl, jq and the OCI CLI, with `LB_ID`, `NODES`, `COMPARTMENT_ID` and `ACME_ACCOUNT_KEY_FILE` set.

## Credentials

GitHub environment `micro`, `main` only (the key list is `deploy/oracle-k3s/env.sample`):

| Secret | What |
|---|---|
| `OCI_CLI_USER`, `OCI_CLI_TENANCY`, `OCI_CLI_FINGERPRINT`, `OCI_CLI_KEY_CONTENT`, `OCI_CLI_REGION` | A user for this workflow only. Policy: `use load-balancers`, `manage instance-agent-command-family`, `read instance-agent-command-execution-family`, `read instances` |
| `LB_ID` | The load balancer |
| `NODES` | `<instance id>=<private ip> <instance id>=<private ip>`, in deploy order |
| `ACME_ACCOUNT_KEY` | The key of the Let's Encrypt account (EC, PEM) |

The database URLs of the migration come from the repository secret `ENV_PROD`. With mail on, the smoke test needs the repository secret `SMOKE_EMAIL` ([runbook](runbook.md) 3-5k).

Whoever holds the API key can run commands on the nodes as the unprivileged Run Command user, and these two as root. If it leaks, delete the key of that user in OCI first, then make a new one and replace the two secrets.

## Tests

```sh
scripts/micro/test.sh          # Linux: the scripts against fake commands
scripts/db/check-expand-test.sh
```

It covers a full deploy, a rollback, a failed node, a node that is already out, late Envoy changes, and a certificate that is refused or does not work.

[^k8ssecrets]: Kubernetes, Good practices for Kubernetes Secrets: https://kubernetes.io/docs/concepts/security/secrets-good-practices/
[^k3senc]: k3s, secrets-encrypt: https://docs.k3s.io/cli/secrets-encrypt
[^attest]: GitHub Docs, Using artifact attestations to establish provenance for builds: https://docs.github.com/en/actions/security-for-github-actions/using-artifact-attestations/using-artifact-attestations-to-establish-provenance-for-builds
