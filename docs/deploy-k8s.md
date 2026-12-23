# Local Kubernetes (minikube) deployment runbook

One Helm chart, `deploy/helm/blueprint`, deploys user, board and the entry point (Gateway API resources). The services are the `services:` map in `values.yaml`, and each key is the Kubernetes Service name. A service's entry also declares what the edge sends to it (`routes`): the templates name no service.

The entry point is the Envoy that Envoy Gateway creates. It does the same job as the Envoy on fly and locally (`deploy/envoy`): routing, JWT verification then `x-user-id` injection, removal of a client-sent `x-user-id`, CORS, and 404 for internal paths. For why Gateway API instead of Ingress, see the [Kubernetes docs](https://kubernetes.io/docs/concepts/services-networking/gateway/).

## Chart layout

| Template | Contents |
|---|---|
| `services.yaml` | A Deployment + Service per service. Probes `/health/live`, `/health/ready`. Non-root (65532), read-only root filesystem, capabilities dropped |
| `migrations.yaml` | A Helm `pre-install,pre-upgrade` hook Job. The Flyway image applies the SQL from the ConfigMap `<service>-migrations` |
| `gateway.yaml` | From `services.<name>.routes`: Gateway (`blueprint.local`:80), two HTTPRoutes (`-public`: token optional, `-members`: token required) with one rule per service, an HTTPRoute and a BackendTrafficPolicy per route with `perMinute`, two SecurityPolicies that cover all of them (`-public`, `-members`: JWT, claims `sub` -> `x-user-id` and `role` -> `x-user-role`, CORS), ClientTrafficPolicy (early `x-user-id` and `x-user-role` removal), HTTPRouteFilter (404 for internal paths) |
| `jobs.yaml` | A CronJob `<service>-<job>` per `services.<name>.jobs` entry: the service's image run with the job's name as its command |
| `networkpolicy.yaml` | Deny by default, then allow only the needed paths. Ingress: Envoy Gateway namespace -> user, board HTTP. Egress: DNS, service to service, and external database, Redis, AMQP, 443 and 587 (SMTP) only |
| `pdb.yaml` | A PodDisruptionBudget (`minAvailable: 1`) for services with two or more replicas. One keeps answering during a node drain or upgrade |
| `hpa.yaml` | An HPA (`autoscaling/v2`, CPU 70%) only when `autoscaling.enabled=true`. Off by default. Needs metrics-server |

Route settings (`values.yaml` lists them): a route without `public: true` needs a valid token, and a route without `perMinute` has no limit. The chart refuses to render a wrong entry: an unknown key in a route or job, a match declared twice, an internal path or one with a trailing slash, a `perMinute` below 1, not exactly one `jwks: true`, or the former `gateway.publicPaths`, `gateway.rateLimit` and `jobs`. Gateway API allows 16 rules in an HTTPRoute, so the shared `-public` route holds up to 15 services.

Values for small or stalled nodes; the defaults keep the usual behavior: `probes.timeoutSeconds` and `probes.startupFailureThreshold` (every service), `strategy` (Deployment strategy, e.g. `{type: Recreate}` without memory for a second pod), `gateway.envoyProxy` (the whole spec of an EnvoyProxy for this Gateway; it replaces the one of the GatewayClass) and `gateway.xffTrustedCIDRs` (networks whose `X-Forwarded-For` counts, instead of `gateway.xffNumTrustedHops`). Example: `deploy/oracle-k3s/values.yaml`.

## Security and availability defaults

The defaults follow the configurations the official Kubernetes docs recommend ([Pod Security Standards](https://kubernetes.io/docs/concepts/security/pod-security-standards/), [NetworkPolicy](https://kubernetes.io/docs/concepts/services-networking/network-policies/), [PodDisruptionBudget](https://kubernetes.io/docs/tasks/run-application/configure-pdb/)).

- **Pod Security Admission `restricted`**: `scripts/k8s/deploy.sh` labels the namespace `pod-security.kubernetes.io/enforce=restricted` (Argo CD uses `managedNamespaceMetadata`). Pods that break the rules are rejected. Services and the Flyway Job are all non-root (65532), with no privilege escalation, capabilities dropped, seccomp `RuntimeDefault` and a read-only root filesystem. The Flyway image runs as root by default, so the Job sets the UID and opens only `/tmp` as an `emptyDir`.
- **NetworkPolicy**: the CNI enforces policies. minikube's default CNI does not, so create the cluster with `--cni=calico` for them to actually block. `deploy.sh` takes the outbound ports from the database, Redis and AMQP URLs in `.env.k8s` (Redis Cloud uses a different port per database). With Argo CD, write them in `networkPolicy.externalEgressPorts` in `deploy/argocd/application.yaml`.
- **Two replicas + PDB + topologySpread**: each service runs two pods spread across nodes and zones. minikube has one node, so `ScheduleAnyway` is the default; on a real multi-zone cluster, switch to `topologySpread.whenUnsatisfiable=DoNotSchedule`. The replicas consume the same queue (`board.events.user-service`), so more replicas share the messages.
- **HPA**: off by default. When on, the HPA owns the replica count and the Deployment's `replicas` is not rendered. Run `minikube addons enable metrics-server`, then `--set autoscaling.enabled=true`.

Secrets do not go into values, with one exception ([trusted client address](#trusted-client-address)). Each service reads an existing Secret (`<service>-secrets`) through `envFrom`. On AWS, if External Secrets Operator creates a Secret with the same name from Secrets Manager, the chart works unchanged.

## Trusted client address

`gateway.trustedClient.secret` lets a front end name the user each rate limit counts (what it does, how to check and rotate it: [runbook](runbook.md)). `scripts/k8s/deploy.sh` takes it from `EDGE_CLIENT_SECRET` in `.env.k8s`.

- Any other `helm upgrade`: keep the value in a values file outside Git that only the deploying user can read, and pass that file with `-f` on every upgrade. A value set once with `--set-string` is gone after the next upgrade without it, and the limits are then shared again without an error.
- Argo CD: add the parameter to the Application in the cluster, not to `deploy/argocd/application.yaml` in Git. Applying that file again drops the parameter, so add it again afterwards. Editing the BackendTrafficPolicy by hand does not last: `selfHeal` puts it back.
- COMPROMISE: Envoy Gateway matches headers against literal values and cannot read a Secret, so the value is plain text in the BackendTrafficPolicies and in the Helm release. Limit who may read those in the namespace.

## Prerequisites

```sh
brew install helm            # assumes minikube, kubectl and docker are installed
minikube start --cni=calico  # enforces NetworkPolicy. Recreate an existing cluster after minikube delete
minikube addons enable registry
# Envoy Gateway (with the Gateway API CRDs) and the GatewayClass, once per cluster
helm install eg oci://docker.io/envoyproxy/gateway-helm --version v1.10.1 -n envoy-gateway-system --create-namespace
kubectl apply -f deploy/k8s/gatewayclass.yaml
# relay the Docker daemon's localhost:5000 to the minikube registry (runbook 4-1)
docker run -d --name mbr-registry-relay --network=host alpine:3.25 \
  sh -c "apk add --no-cache socat && socat TCP-LISTEN:5000,reuseaddr,fork TCP:$(minikube ip):5000"
cat .env.prod.sample deploy/minikube/env.sample > .env.k8s  # the shared settings with the compose URLs; the JWT key is made in .keys/
```

Use the compose database, RabbitMQ and Redis on the host through `host.minikube.internal`, or the same Supabase, CloudAMQP and Redis Cloud as fly (CloudAMQP also needs `APP__EVENTS__AMQP__QUEUE_TYPE=classic`).

## Deploy

```sh
scripts/k8s/deploy.sh          # build/push images -> Secret, ConfigMap -> helm upgrade --install
minikube tunnel                # separate terminal; exposes Envoy's LoadBalancer Service
echo "127.0.0.1 blueprint.local" | sudo tee -a /etc/hosts
curl http://blueprint.local/api/v1/posts
```

The image tag is the current commit hash. On Apple Silicon the images are arm64, and so is minikube, so they run as is.

## How it was verified

Deployed to minikube (`--cni=calico`, arm64) following runbook section 4, and passed 21 E2E checks (header forgery, tokens, internal paths, CORS, withdrawn members and more) through Envoy Gateway. Also confirmed that the NetworkPolicy blocks a direct call to user from the same namespace.

## Further work

- Log collection: logs go to stdout today. Collecting them with a Grafana Alloy or Fluent Bit DaemonSet is the K8s best practice ([observability.md](observability.md)).
- Argo CD: with this chart as an Application source, a Git commit becomes a deploy (Jenkins builds images and updates the tag).
