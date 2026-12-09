# 로컬 Kubernetes(minikube) 배포 런북

Helm 차트 `deploy/helm/blueprint` 하나가 user, board와 진입점(Gateway API 리소스)을 배포한다. 서비스 목록은 `values.yaml`의 `services:` 맵이고, 키가 곧 Kubernetes Service 이름이다. board는 이 이름으로 user를 부른다(`http://user:50051`).

진입점은 Envoy Gateway가 만든 Envoy다. fly·로컬의 Envoy(`deploy/envoy`)와 같은 일을 한다. 라우팅, JWT 검증 후 `x-user-id` 주입, 클라이언트가 보낸 `x-user-id` 제거, CORS, 내부 경로 404다. Ingress 대신 Gateway API를 쓰는 이유는 [Kubernetes 문서](https://kubernetes.io/docs/concepts/services-networking/gateway/)를 본다.

## 차트 구성

| 템플릿 | 내용 |
|---|---|
| `services.yaml` | 서비스마다 Deployment + Service. 프로브 `/health/live`, `/health/ready`. 비루트(65532), 읽기 전용 루트 파일시스템, capabilities 제거 |
| `migrations.yaml` | Helm `pre-install,pre-upgrade` 훅 Job. Flyway 이미지가 ConfigMap `<서비스>-migrations`의 SQL을 적용 |
| `gateway.yaml` | Gateway(`blueprint.local`:80), HTTPRoute(경로 → user, board), SecurityPolicy(JWT `optional`, claim `sub` → `x-user-id`, CORS), ClientTrafficPolicy(`x-user-id` 조기 제거), HTTPRouteFilter(내부 경로 404) |
| `networkpolicy.yaml` | 기본 차단 후 필요한 경로만 허용. 진입은 Envoy Gateway 네임스페이스 → user, board HTTP, board → user gRPC. 나가는 쪽은 DNS, 서비스끼리, 외부 DB·Redis·443 포트만 |
| `pdb.yaml` | 복제본 2개 이상인 서비스에 PodDisruptionBudget(`minAvailable: 1`). 노드 drain이나 업그레이드 중에도 1개는 응답 |
| `hpa.yaml` | `autoscaling.enabled=true`일 때만 HPA(`autoscaling/v2`, CPU 70%). 기본은 꺼짐. metrics-server 필요 |

## 보안과 가용성 기본값

Kubernetes 공식 문서의 권장 구성을 기본값으로 둔다([Pod Security Standards](https://kubernetes.io/docs/concepts/security/pod-security-standards/), [NetworkPolicy](https://kubernetes.io/docs/concepts/services-networking/network-policies/), [PodDisruptionBudget](https://kubernetes.io/docs/tasks/run-application/configure-pdb/)).

- **Pod Security Admission `restricted`**: `scripts/k8s/deploy.sh`가 네임스페이스에 `pod-security.kubernetes.io/enforce=restricted` 라벨을 붙인다(Argo CD는 `managedNamespaceMetadata`). 규칙을 어기는 pod는 생성이 거부된다. 서비스와 Flyway Job 모두 비루트(65532), 권한 상승 금지, capabilities 제거, seccomp `RuntimeDefault`, 읽기 전용 루트 파일시스템이다. Flyway 이미지는 기본이 root라 Job에서 UID를 지정하고 `/tmp`만 `emptyDir`로 연다.
- **NetworkPolicy**: 정책은 CNI가 집행한다. minikube 기본 CNI는 집행하지 않으므로 `--cni=calico`로 클러스터를 만들어야 실제로 막힌다. 외부로 나가는 포트는 `deploy.sh`가 `.env.k8s`의 DB, Redis URL에서 뽑아 넣는다(Redis Cloud는 DB마다 포트가 다르다). Argo CD로 배포할 때는 `deploy/argocd/application.yaml`의 `networkPolicy.externalEgressPorts`에 직접 적는다.
- **복제본 2개 + PDB + topologySpread**: 서비스마다 2개를 띄우고 노드와 존에 고르게 흩는다. minikube 노드는 1개라 `ScheduleAnyway`가 기본이고, 여러 존이 있는 실제 클러스터에서는 `topologySpread.whenUnsatisfiable=DoNotSchedule`로 바꾼다. Redis Streams 소비자는 인스턴스마다 이름이 달라 복제본이 늘어도 메시지를 나눠 받는다.
- **HPA**: 끄는 것이 기본이다. 켜면 HPA가 복제본 수를 정하고 Deployment의 `replicas`는 렌더링되지 않는다. `minikube addons enable metrics-server` 후 `--set autoscaling.enabled=true`.

시크릿은 values에 넣지 않는다. 각 서비스는 기존 Secret(`<서비스>-secrets`)을 `envFrom`으로 읽는다. AWS로 옮길 때는 External Secrets Operator가 Secrets Manager 값으로 같은 이름의 Secret을 만들면 차트는 그대로 쓴다.

## 사전 준비

```sh
brew install helm            # minikube, kubectl, docker는 이미 있다고 가정
minikube start --cni=calico  # NetworkPolicy 집행. 기존 클러스터는 minikube delete 후 다시 만든다
minikube addons enable registry
# Envoy Gateway(Gateway API CRD 포함)와 GatewayClass, 클러스터에 한 번
helm install eg oci://docker.io/envoyproxy/gateway-helm --version v1.10.0 -n envoy-gateway-system --create-namespace
kubectl apply -f deploy/k8s/gatewayclass.yaml
# Docker 데몬 쪽 localhost:5000 -> minikube 레지스트리 중계(runbook 4-1)
docker run -d --name mbr-registry-relay --network=host alpine:3.22 \
  sh -c "apk add --no-cache socat && socat TCP-LISTEN:5000,reuseaddr,fork TCP:$(minikube ip):5000"
cp .env.k8s.sample .env.k8s  # DB, Redis URL 채우기
```

DB와 Redis는 호스트에서 돌리는 것을 `host.minikube.internal`로 쓰거나, fly와 같은 Supabase, Redis Cloud를 써도 된다.

## 배포

```sh
scripts/k8s/deploy.sh          # 이미지 빌드/푸시 -> Secret, ConfigMap -> helm upgrade --install
minikube tunnel                # 별도 터미널, Envoy의 LoadBalancer Service 노출
echo "127.0.0.1 blueprint.local" | sudo tee -a /etc/hosts
curl http://blueprint.local/api/v1/posts
```

이미지 태그는 현재 커밋 해시다. Apple Silicon에서는 arm64 이미지가 만들어지고 minikube도 arm64라 그대로 돈다.

## 검증 방법

runbook 4절 순서대로 minikube(`--cni=calico`, arm64)에 배포해 E2E 21개 항목(헤더 위조, 토큰, 내부 경로, CORS, 탈퇴 회원 등)을 Envoy Gateway 경유로 통과했다. NetworkPolicy가 같은 네임스페이스에서 user를 직접 부르는 요청을 막는 것도 확인했다.

## 학습 과제

- 로그 수집: 지금은 stdout. Grafana Alloy나 Fluent Bit DaemonSet으로 수집해 보내는 구성이 K8s 모범이다([observability.md](observability.md)).
- Argo CD: 이 차트를 Application의 source로 지정하면 Git 커밋이 곧 배포가 된다(Jenkins는 이미지 빌드와 태그 갱신 담당).
