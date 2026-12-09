# Kubernetes 표준 아키텍처 점검 (2027 기준)

> 상태(2026-12-09): 2절의 차트 보강은 반영했다. 그 뒤 게이트웨이 논의에서 A안이 채택돼 Gateway API 전환(3~5절)도 반영했다. 실제 구성은 [deploy-k8s.md](deploy-k8s.md), 결정 과정은 [decisions.md](decisions.md) D1·D2. 이 문서는 당시 검토 기록으로 남긴다.

작성 2026-12-09. 현재 Helm 차트(`deploy/helm/blueprint`)를 2027년 기준 표준과 비교하고 전환안을 정리한다. 이 문서는 검토용이고, 구현은 확인 후 진행한다.

## 1. 결론

- **Ingress를 Gateway API로 바꾼다.** 커뮤니티 ingress-nginx는 2026년 3월에 유지보수가 끝났다(출처 1). 새 구성의 표준은 Gateway API(`gateway.networking.k8s.io/v1`)이고, 현재 최신은 v1.7.0이다(출처 2).
- **구현체는 Envoy Gateway(v1.10.0)를 쓴다.** CNCF Envoy 프로젝트의 공식 Gateway API 구현이다. Helm 한 줄로 CRD까지 설치되고 CNI나 서비스 메시에 묶이지 않는다(출처 3).
- **나머지 차트는 대부분 이미 표준에 맞다.** 비루트, 읽기 전용 루트, seccomp, 프로브, 리소스 요청이 갖춰져 있다. 추가할 것은 PDB, HPA, 네임스페이스 Pod Security 라벨, NetworkPolicy, 토폴로지 분산이다.

## 2. 현재 차트와 권장 구성 비교

| 항목 | 현재 | 2027 권장 | 우선순위 |
|---|---|---|---|
| 외부 진입 | `Ingress` + minikube ingress 애드온(ingress-nginx) | `Gateway` + `HTTPRoute` (Envoy Gateway) | 높음 |
| 내부 gRPC(auth → user) | Service DNS 직접 호출, `appProtocol: kubernetes.io/h2c` | 유지. 외부로 gRPC를 노출할 때만 `GRPCRoute` | 유지 |
| 보안 컨텍스트 | runAsNonRoot(65532), readOnlyRootFilesystem, drop ALL, seccomp RuntimeDefault | 유지 | 완료 |
| 네임스페이스 보안 | 없음 | Pod Security Admission `restricted` 라벨 | 중간 |
| 네트워크 격리 | 없음(모든 Pod 간 통신 허용) | NetworkPolicy 기본 거부 + 필요한 경로만 허용 | 중간 |
| 가용성 | replicas 1, PDB 없음 | PodDisruptionBudget(`maxUnavailable: 1`) | 중간 |
| 확장 | 고정 replicas | HorizontalPodAutoscaler(`autoscaling/v2`, CPU 기준), 학습용 기본 off | 낮음 |
| 분산 배치 | 없음 | `topologySpreadConstraints`(노드 기준) | 낮음(minikube는 노드 1개) |
| 프로브 | startup, liveness, readiness | 유지 | 완료 |
| 리소스 | CPU request, 메모리 request/limit, CPU limit 없음 | 유지(CPU limit은 스로틀링 때문에 두지 않는 쪽이 일반적) | 완료 |
| 종료 | terminationGracePeriodSeconds 40, 앱이 SIGTERM에 drain | 유지 | 완료 |
| 시크릿 | `kubectl create secret`(스크립트) | 공용 클러스터는 External Secrets Operator 또는 Sealed Secrets | 낮음(로컬 학습용은 현행 유지) |
| 마이그레이션 | Helm pre-install/pre-upgrade 훅 Job | 유지. Argo CD는 이 훅을 PreSync로 처리한다 | 완료 |
| 이미지 | 커밋 해시 태그 | 운영은 digest 고정(`image@sha256:`) | 낮음 |

## 3. Ingress → Gateway API 전환안

### 3-1. 역할 분리

Gateway API는 리소스를 역할별로 나눈다. Ingress에는 없던 개념이라 학습 포인트가 된다.

| 리소스 | 누가 관리 | 이 저장소에서 |
|---|---|---|
| `GatewayClass` | 클러스터 운영자 | Envoy Gateway 설치 시 한 번 만든다(차트 밖) |
| `Gateway` | 플랫폼 팀 | 차트가 만든다. 리스너 80(HTTP), 로컬은 TLS 없음 |
| `HTTPRoute` | 서비스 팀 | 차트가 만든다. `/` → gateway Service |

경로 분배(`/api/v1/users` → user 등)는 지금처럼 앱 gateway 서비스가 한다. Gateway API는 클러스터 진입점만 맡는다. JWT 검증과 `x-user-id` 처리가 앱 코드에 있어 fly와 K8s가 같은 동작을 한다.

### 3-2. 차트 변경 내용

`templates/ingress.yaml`을 지우고 `templates/gateway.yaml`을 추가한다.

```yaml
apiVersion: gateway.networking.k8s.io/v1
kind: Gateway
metadata:
  name: blueprint
spec:
  gatewayClassName: {{ .Values.gateway.className }}   # 기본 "eg"
  listeners:
    - name: http
      protocol: HTTP
      port: 80
      hostname: {{ .Values.gateway.host | quote }}     # 기본 blueprint.local
      allowedRoutes:
        namespaces:
          from: Same
---
apiVersion: gateway.networking.k8s.io/v1
kind: HTTPRoute
metadata:
  name: blueprint
spec:
  parentRefs:
    - name: blueprint
  hostnames: [{{ .Values.gateway.host | quote }}]
  rules:
    - matches:
        - path: { type: PathPrefix, value: / }
      backendRefs:
        - name: gateway
          port: 8080
```

`values.yaml`의 `ingress:` 블록은 `gateway: { enabled, className: eg, host: blueprint.local }`로 바꾼다. 운영 환경은 `listeners`에 HTTPS(443, `certificateRefs`)를 추가하고 cert-manager로 인증서를 발급한다.

### 3-3. 추가 리소스 (같은 변경에 포함)

- `templates/pdb.yaml`: 서비스마다 `PodDisruptionBudget`(`maxUnavailable: 1`). replicas가 1이면 드레인 때 대기가 생기므로 `values`에서 끌 수 있게 한다.
- `templates/hpa.yaml`: `autoscaling/v2` HPA, `services.<name>.autoscaling.enabled` 기본 false. 켜면 metrics-server가 필요하다(`minikube addons enable metrics-server`).
- `templates/networkpolicy.yaml`: 네임스페이스 기본 거부 후 다음만 허용한다.
  - Envoy Gateway → gateway:8080
  - gateway → auth:8081, user:8082, board:8083
  - auth → user:50051
  - 전체 → DNS(53), 외부 DB·Redis(egress)
- 네임스페이스 라벨 `pod-security.kubernetes.io/enforce: restricted`. 차트가 아니라 `scripts/k8s/deploy.sh`의 네임스페이스 생성 단계에서 붙인다.

## 4. 구현체 선택

| 후보 | 장점 | 이 저장소에 맞지 않는 점 |
|---|---|---|
| **Envoy Gateway** (선택) | CNCF Envoy 공식 구현, Gateway API 전용, Helm 한 줄 설치, GRPCRoute 지원 | 없음 |
| Istio | Gateway API 지원이 성숙, 메시까지 확장 | 메시 없이 진입점만 쓰기에는 무겁다 |
| Cilium | CNI와 통합, NetworkPolicy까지 한 번에 | CNI 교체가 필요해 minikube 설정이 바뀐다 |
| NGINX Gateway Fabric | ingress-nginx 사용자에게 익숙 | 학습 자료와 생태계가 Envoy 쪽이 더 넓다(판단) |
| Traefik, kgateway | 가볍다 | 이 저장소의 선택 기준(공식성, 범용성)에서 Envoy가 앞선다(판단) |

AWS로 옮길 때는 같은 Envoy Gateway를 EKS에 설치하고 Envoy Service를 NLB로 노출한다. AWS Load Balancer Controller도 2026-03-06에 Gateway API를 GA로 지원하기 시작했다. ALB가 `HTTPRoute`·`GRPCRoute`(L7)를, NLB가 `TCPRoute`·`UDPRoute`(L4)를 맡는다. 이 경우 Envoy 없이 ALB가 곧 게이트웨이다. 다만 공지에는 JWT 검증 기능이 언급되지 않는다. 인증은 `ListenerRuleConfiguration`의 Cognito·OIDC 연동으로 안내돼 있어, 지금처럼 자체 JWT를 검증하려면 Envoy Gateway on EKS가 더 맞다(공지 기준 판단). VPC Lattice용 AWS Gateway API Controller는 별개 제품이다. 어느 쪽이든 `HTTPRoute`는 그대로 쓰고 `gatewayClassName`만 바꾼다. 이것이 Gateway API로 전환하는 실익이다.

## 5. minikube 적용 절차 (전환 후 runbook 4절이 바뀌는 부분)

```sh
minikube start --cni=calico            # NetworkPolicy를 실제로 적용하려면 지원 CNI 필요
minikube addons enable registry
minikube addons enable metrics-server  # HPA를 켤 때만

# Envoy Gateway (Gateway API CRD 포함)
helm install eg oci://docker.io/envoyproxy/gateway-helm --version v1.10.0 \
  -n envoy-gateway-system --create-namespace
kubectl -n envoy-gateway-system wait --for=condition=Available deploy/envoy-gateway --timeout=5m

# GatewayClass (클러스터에 한 번)
kubectl apply -f - <<'EOF'
apiVersion: gateway.networking.k8s.io/v1
kind: GatewayClass
metadata:
  name: eg
spec:
  controllerName: gateway.envoyproxy.io/gatewayclass-controller
EOF

scripts/k8s/deploy.sh                  # 차트 설치(Gateway, HTTPRoute 포함)

# 확인
kubectl -n blueprint get gateway,httproute
# PROGRAMMED=True, ACCEPTED 확인

# 접속: minikube tunnel 또는 port-forward
minikube tunnel                        # 별도 터미널. Gateway에 EXTERNAL-IP가 붙는다
curl -s -H 'Host: blueprint.local' http://<EXTERNAL-IP>/health/ready
```

minikube addon `ingress`는 더 이상 켜지 않는다.

## 6. 바뀌지 않는 것

- fly.io 구성. fly는 Fly Proxy가 진입점이라 Gateway API와 무관하다.
- 앱 코드와 설정 프로필. gateway 서비스의 라우팅, JWT 검증, 헤더 처리는 그대로다.
- Argo CD Application. 차트 경로가 같아서 동기화 대상만 늘어난다.

## 7. 다음 단계 (확인 후)

1. 차트: ingress → gateway 템플릿, PDB, HPA(기본 off), NetworkPolicy
2. `scripts/k8s/deploy.sh`: 네임스페이스 PSA 라벨, Envoy Gateway 설치 여부 점검
3. runbook 4절, `deploy-k8s.md` 갱신
4. `helm lint --strict`, `helm template` 결과를 kubeconform으로 스키마 검증(Gateway API CRD 스키마 포함)

## 출처

1. Kubernetes Blog, "Ingress NGINX Retirement: What You Need to Know" (2025-11-11): https://kubernetes.io/blog/2025/11/11/ingress-nginx-retirement/
2. kubernetes-sigs/gateway-api 릴리스 태그 v1.7.0 (`git ls-remote`로 확인, 2026-12-09): https://github.com/kubernetes-sigs/gateway-api/releases
3. Envoy Gateway Quickstart (Helm 설치, CRD 포함): https://gateway.envoyproxy.io/docs/tasks/quickstart/ , 릴리스 태그 v1.10.0 (`git ls-remote`로 확인)
4. GRPCRoute GA (Gateway API v1.1): https://kubernetes.io/blog/2024/05/09/gateway-api-v1-1/
5. BackendTLSPolicy Standard 승격 (Gateway API v1.4): https://kubernetes.io/blog/2025/11/06/gateway-api-v1-4/
6. TCPRoute, UDPRoute Standard 승격 (Gateway API v1.6): https://kubernetes.io/blog/2026/08/03/gateway-api-v1-6-release/
7. Kubernetes 안정 버전 v1.37.4, minikube v1.39.0 (`dl.k8s.io/release/stable.txt`, `git ls-remote`로 확인, 2026-12-09)
8. AWS Load Balancer Controller adds general availability support for Kubernetes Gateway API (2026-03-06): https://aws.amazon.com/blogs/networking-and-content-delivery/aws-load-balancer-controller-adds-general-availability-support-for-kubernetes-gateway-api
