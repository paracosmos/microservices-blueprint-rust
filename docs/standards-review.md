# 표준·모범사례 점검 (2026-12-09)

계획서와 저장소 전체를 업계 표준·공식 권장과 비교했다. 항목마다 **표준은 무엇이고 왜 그런지, 우리는 어떻게 다른지, 권장 방향**을 적었다. 근거는 각 항목의 출처 번호(문서 끝)이고, 출처로 확인하지 못한 판단은 **(추측)** 으로 표시했다.

분류

- **A. 반영함**: 답이 분명하고 구조를 바꾸지 않는 항목. 이번 커밋에 들어갔다.
- **B. 보류(게이트웨이 논의)**: 게이트웨이 구조 결정에 묶인 항목. 프레임 유지 결정에 따라 손대지 않았다.
- **C. 판단 필요(기획)**: 서비스 구성이나 외부 서비스 선택이 바뀌는 항목. 결정해 주면 반영한다.
- **D. 이미 표준에 맞음**: 확인만 했다.

---

## A. 반영함

### A1. Pod Security Admission `restricted`

- **표준**: 네임스페이스에 `pod-security.kubernetes.io/enforce=restricted` 라벨을 붙여 Pod Security Standards 최고 단계를 강제한다. 비루트, 권한 상승 금지, capabilities 제거, seccomp가 기준이다 [1][2].
- **이유**: 컨테이너가 탈취돼도 노드로 번지는 경로를 막는다. 라벨 하나로 클러스터가 규칙을 강제하므로 차트 실수도 잡힌다.
- **우리(이전)**: 서비스 pod는 이미 기준을 지켰다. 하지만 네임스페이스 강제가 없었고, Flyway Job은 root로 돌았다(이미지 기본값).
- **반영**: `scripts/k8s/deploy.sh`와 Argo CD `managedNamespaceMetadata`가 라벨을 붙인다. Flyway Job은 UID 65532, 읽기 전용 루트, `/tmp`만 `emptyDir`로 연다. Docker에서 비루트·읽기 전용으로 Flyway 13 마이그레이션이 성공하는 것을 확인했다.

### A2. NetworkPolicy 기본 차단

- **표준**: 네임스페이스를 기본 차단(default deny)하고 필요한 경로만 허용한다 [3]. NSA/CISA Kubernetes Hardening Guide도 같은 내용을 권한다 [4].
- **이유**: 정책이 없으면 클러스터 안의 어떤 pod든 user DB 서비스에 직접 붙을 수 있다. 게이트웨이를 우회하면 인증도 우회된다.
- **우리(이전)**: 정책이 없어 모든 pod끼리 통신할 수 있었다.
- **반영**: 들어오는 쪽은 ingress-nginx → gateway, gateway → auth/user/board, auth → user gRPC만 허용한다. 나가는 쪽은 DNS, 서비스끼리, 외부 DB·Redis·443 포트만 허용한다. 외부 포트는 `deploy.sh`가 `.env.k8s`의 URL에서 뽑는다. 정책을 집행하는 CNI가 필요해 minikube는 `--cni=calico`로 만든다(runbook 4-1).

### A3. 복제본 2개 + PodDisruptionBudget + topologySpread

- **표준**: 중단 없이 돌아야 하는 Deployment는 복제본을 2개 이상 두고, PDB로 자발적 중단(노드 drain) 중에도 최소 개수를 보장하며, 노드·존에 흩어 배치한다 [5][6].
- **이유**: 복제본 1개는 업그레이드나 노드 교체 때마다 서비스가 멈춘다.
- **우리(이전)**: 복제본 1개, PDB와 분산 배치가 없었다.
- **반영**: 서비스마다 2개, `minAvailable: 1`, 노드·존 분산(`ScheduleAnyway`)을 기본값으로 했다. PDB는 복제본이 2개 이상일 때만 만든다. 1개일 때 `minAvailable: 1`이면 drain이 영원히 막히기 때문이다.
- **fly.io**: 머신 3대(Free 플랜 한도, 비용 절감 선택)로 맞추려고 서비스마다 1대다. 이는 기존 타협 그대로다. 3대는 "무료"가 아니다. 비용은 [deploy-fly.md](deploy-fly.md#비용과-체험-제약).

### A4. HPA(`autoscaling/v2`), 기본 꺼짐

- **표준**: 부하에 따라 복제본 수를 조절하는 HorizontalPodAutoscaler. 켜면 Deployment의 `replicas`를 비워 HPA와 다투지 않게 한다 [7].
- **우리(이전)**: 없었다.
- **반영**: `autoscaling.enabled=true`로 켠다(CPU 70%, 2~4개). metrics-server가 필요해 기본은 꺼 두었다.

### A5. preStop sleep

- **표준**: 종료 신호 직후에도 엔드포인트 제거가 ingress·kube-proxy에 퍼지는 데 시간이 걸린다. 그동안 들어오는 요청이 실패하지 않게 `preStop`에서 몇 초 기다린다. `sleep` 액션은 v1.34에서 GA가 됐고 셸 없는 이미지에서도 쓸 수 있다 [8][9].
- **우리(이전)**: SIGTERM을 받으면 바로 새 연결을 거부하고 30초간 drain했다. 롤링 업데이트 순간에 일부 요청이 실패할 수 있었다. distroless라 `sh -c sleep`은 쓸 수 없다.
- **반영**: `preStop.sleep.seconds: 5`. `terminationGracePeriodSeconds` 40초 안에 sleep 5초와 drain 30초가 들어간다.

### A6. 서비스별 ServiceAccount

- **표준**: 워크로드마다 전용 ServiceAccount를 두고, API 토큰이 필요 없으면 자동 마운트를 끈다 [10].
- **이유**: `default` 계정을 공유하면 권한이나 클라우드 IAM 역할(EKS Pod Identity)을 서비스별로 나눌 수 없다.
- **우리(이전)**: `default` 계정을 썼고 토큰 마운트만 꺼져 있었다.
- **반영**: 서비스마다 같은 이름의 ServiceAccount를 만들고 `automountServiceAccountToken: false`.

### A7. 베이스 이미지 Debian 12 → 13

- **표준**: 지원 중인 OS 배포판 위에 이미지를 만든다.
- **이유**: Debian 12(bookworm)의 일반 보안 지원은 2026-06-10에 끝나 LTS 팀으로 넘어갔다 [11]. distroless는 Debian 13 이미지가 GA다 [12].
- **우리(이전)**: `rust:1.97.0-bookworm`, `gcr.io/distroless/cc-debian12`.
- **반영**: `rust:1.97.0-trixie`, `gcr.io/distroless/cc-debian13:nonroot`. Jenkins 검증 컨테이너도 같다. user 이미지를 빌드하고 실행해 확인했다. fly는 다음 배포 때 반영된다.

### A8. 의존성 자동 갱신(Dependabot)

- **표준**: 공개 저장소는 의존성 갱신을 자동화한다. OpenSSF Scorecard의 점검 항목이기도 하다 [13][14].
- **우리(이전)**: 버전은 수동으로 확인했고 cargo-deny로 취약점만 막았다.
- **반영**: `.github/dependabot.yml`. cargo(minor·patch는 PR 1개로 묶음), GitHub Actions, Dockerfile 베이스 이미지를 매주 갱신한다.

### A9. 보안 취약점 제보 경로(SECURITY.md)

- **표준**: 공개 저장소는 비공개 제보 경로를 밝힌다 [15][13].
- **반영**: `SECURITY.md`를 추가해 GitHub 비공개 취약점 제보를 안내한다. 저장소를 만든 뒤 Settings → Security에서 **Private vulnerability reporting을 켜야** 동작한다(사용자 작업).

---

## B. 게이트웨이 관련 (2026-12-09 A안으로 반영)

게이트웨이 논의 끝에 A안(Envoy + user + board)을 채택했다. 결정 과정은 [decisions.md](decisions.md)에 있다.

| 항목 | 표준 | 지금 | 상태 |
|---|---|---|---|
| B1. 진입점 | Gateway API(HTTPRoute) [16]. ingress-nginx는 2026-03 은퇴 | K8s는 Gateway API + Envoy Gateway, fly·로컬은 Envoy. AWS도 ALB가 Gateway API를 GA 지원(2026-03) [31] | **반영** (D1, D2) |
| B2. 게이트웨이 구현 | 플랫폼 게이트웨이가 라우팅·JWT 검증 | 자체 gateway 앱 제거, Envoy가 담당 | **반영** (D1) |
| B3. 공개키 배포 | JWKS 엔드포인트(RFC 7517) [17] | user가 `/.well-known/jwks.json` 제공, Envoy가 캐시 | **반영** (D3) |
| B4. 신원 전달 | 서비스가 토큰을 직접 검증하거나 mTLS로 호출자 확인 [18] | Envoy가 넣은 `x-user-id`를 서비스가 신뢰. 위조 헤더는 JWT 검증 전에 제거(D5), 내부 경로는 NetworkPolicy·fly 사설망으로 차단 | **타협 유지**(학습용 단순성) |
| B5. 로그인 시도 제한 | 무차별 대입 방지 [19] | 없음. Envoy local rate limit 또는 Envoy Gateway BackendTrafficPolicy rateLimit으로 추가 가능 | **미반영**(다음 단계 후보) |

---

## C. 판단 필요(기획)

| 항목 | 표준과 이유 | 우리 | 권장 |
|---|---|---|---|
| C1. 인증 서버 | 비밀번호 저장·토큰 발급은 검증된 OIDC 제공자(Keycloak, Zitadel, Auth0, Cognito)에 맡긴다. 직접 구현하면 MFA, 비밀번호 재설정, 키 회전, 감사를 모두 만들어야 한다 [20] | 자체 auth(Argon2id + RS256 JWT) | 학습 목적이면 현행 유지가 낫다. 다만 문서에 "운영은 OIDC 제공자 권장"을 명시하고, auth를 포트·어댑터로 갈아끼울 수 있게 두는 정도가 적당하다 **(추측: 학습 가치 판단)** |
| C2. 리프레시 토큰 | OAuth 2.0 보안 BCP(RFC 9700)는 짧은 access token + 회전하는 refresh token을 권한다 [20] | access token 15분만, 만료 시 재로그인 | C1과 함께 정한다. 자체 구현 시 refresh 회전과 재사용 탐지까지 필요하다 |
| C3. 관측 데이터 경로 | 앱은 OTLP로 OpenTelemetry Collector(에이전트·게이트웨이)에 보내고, Collector가 백엔드로 전달한다 [21]. 백엔드를 바꿔도 앱은 그대로다 | 앱이 Grafana Cloud·OpenSearch로 직접 전송(fly 머신 한도 때문의 타협, K8s도 동일) | K8s는 Collector DaemonSet 또는 Deployment 추가를 권장. fly는 현행 타협 유지 |
| C4. 서비스 간 암호화 | 클러스터 내부도 mTLS(서비스 메시: Istio ambient, Linkerd) [18] | K8s 내부 평문. fly는 6PN(WireGuard)으로 암호화됨 | 학습 범위를 넓힐지에 달렸다. B4와 함께 정한다 |
| C5. 시크릿 관리 | Secret을 Git 밖 저장소(Vault, AWS Secrets Manager)에서 External Secrets Operator로 동기화하거나 Sealed Secrets로 암호화해 Git에 둔다 [22] | `deploy.sh`가 `.env.k8s`에서 `kubectl create secret` | 로컬 학습은 현행 유지 가능. GitOps(Argo CD)를 완결하려면 Sealed Secrets가 가장 가볍다 |
| C6. GitOps 이미지 태그 | 배포 상태는 Git에 있어야 한다. CI가 values 파일의 태그를 커밋하거나 Argo CD Image Updater가 Git에 기록한다 [23] | Jenkins가 `argocd app set`으로 태그를 직접 바꿈(문서화된 타협) | 별도 GitOps 저장소(또는 브랜치)에 태그를 커밋하는 방식이 표준. push 권한과 저장소 구조가 걸려 있어 결정이 필요하다 |
| C7. Jenkins 이미지 빌드 | 호스트 Docker 소켓 노출 금지(사실상 호스트 root 권한) [24]. BuildKit rootless, Kaniko, Buildah 권장 | Jenkins 컨테이너에 Docker 소켓 마운트(DooD) | 로컬 전용이면 현행 유지 가능. 공용 Jenkins라면 rootless BuildKit으로 교체 |
| C8. 공급망 보안 | 이미지 취약점 스캔(Trivy), SBOM, 서명(cosign), 운영 배포는 digest 고정(SLSA) [25] | 커밋 해시 태그, 스캔·서명 없음 | Jenkinsfile에 Trivy 스캔 단계를 추가하는 것부터 권장. 서명·digest는 레지스트리 결정 후 |
| C9. DB TLS 검증 | `sslmode=verify-full`로 서버 인증서까지 검증한다 [26] | Supabase에 `sslmode=require`(암호화만, 상대 확인 안 함) | Supabase CA 인증서를 이미지나 Secret으로 넣고 `verify-full`로 바꾸기를 권장. 인증서 배포 방식을 정해야 한다 |
| C10. Redis TLS | 외부망 Redis는 TLS로 접속 | Redis Cloud 무료 플랜은 TLS 미지원(기존 리뷰 결론) | 무료 플랜 유지면 타협으로 남는다. 유료 전환 또는 Upstash(TLS 기본) 비교가 선택지 **(추측: Upstash 무료 한도는 재확인 필요)** |
| C11. 이벤트 형식 | CNCF CloudEvents가 이벤트 메타데이터(id, source, type, time) 표준 [27] | 자체 `EventEnvelope`(id, 타입, 시각 등) | 필드 이름만 CloudEvents에 맞추면 비용이 작다. 외부 연동 계획이 있을 때 결정 |
| C12. API 명세 | REST API는 OpenAPI 문서를 공개한다 [28]. FE·BFF가 타입을 생성해 쓴다 | 명세 없음(runbook의 curl 예시만) | FE(Next.js)를 만든다면 `utoipa`로 OpenAPI 생성을 권장. BFF 논의와 함께 |

---

## D. 이미 표준에 맞음 (확인만)

- **컨테이너**: 비루트(65532), 읽기 전용 루트, capabilities 제거, seccomp, distroless [1]
- **프로브**: startup/liveness/readiness 분리, readiness는 DB ping
- **설정**: 12-factor(설정은 환경, 비밀은 환경변수만), 프로필 내장
- **비밀번호 해시**: Argon2id. `argon2` 크레이트 기본값이 OWASP 권장치(m=19 MiB, t=2, p=1)와 같다 [29]
- **오류 응답**: RFC 9457 Problem Details
- **이벤트 발행**: 트랜잭셔널 아웃박스(board), 소비자는 이벤트 id로 중복 제거, DLQ
- **DB**: 서비스별 DB 분리, 마이그레이션은 배포 전 Job(Helm 훅)
- **리소스**: 메모리 limit만 두고 CPU limit은 두지 않음(스로틀링 회피, 흔한 권장) **(추측: 공식 문서는 둘 다 허용, 커뮤니티 권장)**
- **CI**: `permissions: contents: read` 최소 권한, `--locked`, cargo-deny

남은 작은 항목: GitHub Actions를 태그(`@v7`) 대신 커밋 SHA로 고정하는 것이 GitHub 보안 가이드 권장이다 [30]. 저장소를 만든 뒤 Dependabot이 SHA 고정 형식도 갱신해 주므로 그때 적용하면 된다.

---

## 출처

1. Kubernetes, Pod Security Standards: https://kubernetes.io/docs/concepts/security/pod-security-standards/
2. Kubernetes, Pod Security Admission: https://kubernetes.io/docs/concepts/security/pod-security-admission/
3. Kubernetes, Network Policies: https://kubernetes.io/docs/concepts/services-networking/network-policies/
4. NSA/CISA, Kubernetes Hardening Guide: https://media.defense.gov/2022/Aug/29/2003066362/-1/-1/0/CTR_KUBERNETES_HARDENING_GUIDANCE_1.2_20220829.PDF
5. Kubernetes, Specifying a Disruption Budget: https://kubernetes.io/docs/tasks/run-application/configure-pdb/
6. Kubernetes, Pod Topology Spread Constraints: https://kubernetes.io/docs/concepts/scheduling-eviction/topology-spread-constraints/
7. Kubernetes, Horizontal Pod Autoscaling: https://kubernetes.io/docs/tasks/run-application/horizontal-pod-autoscale/
8. Kubernetes, Container Lifecycle Hooks: https://kubernetes.io/docs/concepts/containers/container-lifecycle-hooks/
9. KEP-3960 Pod lifecycle sleep action (v1.34 stable): https://www.kubernetes.dev/resources/keps/3960/
10. Kubernetes, Service Accounts: https://kubernetes.io/docs/concepts/security/service-accounts/
11. Debian, Security support for Bookworm handed over to the LTS team (2026-07-12): https://www.debian.org/News/2026/20260712.en.html
12. distroless-users, Debian 13 images are GA: https://groups.google.com/g/distroless-users/c/2Ix_ERy0xvY
13. OpenSSF Scorecard: https://github.com/ossf/scorecard
14. GitHub, Dependabot version updates: https://docs.github.com/en/code-security/dependabot/dependabot-version-updates
15. GitHub, Configuring private vulnerability reporting: https://docs.github.com/en/code-security/security-advisories/working-with-repository-security-advisories/configuring-private-vulnerability-reporting-for-a-repository
16. Kubernetes Gateway API: https://gateway-api.sigs.k8s.io/
17. RFC 7517 JSON Web Key: https://www.rfc-editor.org/rfc/rfc7517
18. NIST SP 800-207 Zero Trust Architecture: https://csrc.nist.gov/pubs/sp/800/207/final
19. OWASP Authentication Cheat Sheet: https://cheatsheetseries.owasp.org/cheatsheets/Authentication_Cheat_Sheet.html
20. RFC 9700 OAuth 2.0 Security Best Current Practice: https://www.rfc-editor.org/rfc/rfc9700
21. OpenTelemetry, Collector deployment: https://opentelemetry.io/docs/collector/deployment/
22. Kubernetes, Good practices for Secrets: https://kubernetes.io/docs/concepts/security/secrets-good-practices/
23. Argo CD Image Updater: https://argocd-image-updater.readthedocs.io/
24. OWASP Docker Security Cheat Sheet (Rule #1): https://cheatsheetseries.owasp.org/cheatsheets/Docker_Security_Cheat_Sheet.html
25. SLSA: https://slsa.dev/
26. PostgreSQL, SSL support (sslmode): https://www.postgresql.org/docs/current/libpq-ssl.html
27. CloudEvents: https://cloudevents.io/
28. OpenAPI Specification: https://spec.openapis.org/oas/latest.html
29. OWASP Password Storage Cheat Sheet: https://cheatsheetseries.owasp.org/cheatsheets/Password_Storage_Cheat_Sheet.html
30. GitHub, Security hardening for GitHub Actions: https://docs.github.com/en/actions/security-for-github-actions/security-guides/security-hardening-for-github-actions
31. AWS, AWS Load Balancer Controller Gateway API GA (2026-03-06): https://aws.amazon.com/blogs/networking-and-content-delivery/aws-load-balancer-controller-adds-general-availability-support-for-kubernetes-gateway-api
