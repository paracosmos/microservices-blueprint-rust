# 결정 기록 (ADR)

설계 결정과 그 이유를 남긴다. 형식은 결정마다 **배경 → 선택지 → 결정 → 이유 → 결과와 타협**이다. 근거는 각주이고, 출처로 확인하지 못한 판단은 **(판단)** 또는 **(추측)** 으로 표시했다.

| ID | 날짜 | 결정 | 상태 |
|---|---|---|---|
| D1 | 2026-12-09 | 진입점은 직접 만든 게이트웨이 앱 대신 플랫폼 게이트웨이(Envoy) | 채택 |
| D2 | 2026-12-09 | K8s 진입은 Ingress 대신 Gateway API + Envoy Gateway | 채택 |
| D3 | 2026-12-09 | auth 서비스를 user에 합치고 user가 JWKS를 공개 | 채택 |
| D4 | 2026-12-09 | 내부 gRPC는 board → user 회원 확인 | 채택 |
| D5 | 2026-12-09 | 클라이언트가 보낸 `x-user-id`는 JWT 검증 전에 지운다 | 채택 |
| D6 | 2026-12-09 | 서비스 탐색은 Eureka 없이 플랫폼 DNS | 채택(계획서 단계 결정 재확인) |
| D7 | 2026-12-09 | AWS 이전 경로 | 참고 |
| D8 | 2026-12-09 | BFF는 FE(Next.js 서버)에서 조립 | 채택, 구현은 향후 과제 |
| D9 | 2026-12-09 | auth는 user 프로세스 안의 독립 모듈(크레이트 `user-auth`)로 둔다 | 채택 |
| D10 | 2026-12-09 | Google·Apple 로그인은 공급자별 스위치(기본 꺼짐), 켜졌는데 키가 없으면 기동 실패 | 채택 |
| D11 | 2026-12-09 | 로그 기본 전송처를 OpenSearch에서 OTLP(Grafana Cloud Loki)로 바꾸고 로그에 트레이스 ID를 붙인다 | 채택(계획서 단계 로그 결정 대체) |
| D12 | 2026-12-09 | DB 주소가 없으면 local 프로필에서만 SQLite로 대신 뜨고, 어댑터 테스트는 SQLite·PostgreSQL·MySQL에서 모두 돈다 | 채택 |

---

## D1. 진입점: 게이트웨이 앱 대신 플랫폼 게이트웨이(Envoy)

### 배경

처음 구성은 Rust로 직접 만든 `gateway` 앱이었다. 원본(Spring) 프로젝트의 Spring Cloud Gateway를 옮긴 것이다. 하는 일은 다음과 같았다.
- 클라이언트가 보낸 `x-user-id` 제거
- JWT 검증 후 `x-user-id` 주입
- 경로 라우팅, CORS, 본문 크기 제한, 타임아웃

fly.io는 머신 3대로 맞췄다. 3대는 Free 플랜의 머신 한도이고, 비용을 낮게 유지하는 선택이기도 하다. 다만 Free 플랜이 "3대 무료"는 아니다. 카드 없이는 1회성 크레딧과 머신 5분 정지 제한이 있고, 카드를 등록하면 매달 $5 크레딧을 준다. 사용액이 이를 넘으면 그 달 사용 전체가 종량제로 청구된다[^flyfree]. 그래서 fly에서는 gateway와 auth를 한 프로세스(`edge-fly`)로 합치는 타협을 두었다.

검토하며 나온 사실과 판단은 다음과 같다.

- **Spring Cloud Gateway는 deprecated가 아니다.** 2025.0(Northfields)에서 deprecated된 것은 옛 모듈·스타터 이름(`spring-cloud-gateway-server` 등)과 속성 접두사다. 프로젝트는 `spring-cloud-gateway-server-webflux`/`-webmvc`라는 새 이름으로 유지된다[^scg]. 따라서 "Spring도 접었으니 우리도 접는다"는 근거는 성립하지 않는다. 결정의 근거는 아래의 역할 분담이다.
- **게이트웨이 기능은 플랫폼 계층의 표준 구성요소가 맡는다.** Kubernetes는 Gateway API라는 규격을 정의한다. 실제 동작은 구현체(Envoy Gateway, Istio, Cilium, NGINX Gateway Fabric, kgateway 등)가 담당한다[^gwapi][^gwimpl][^k8sgw]. 규격과 구현을 나눈 덕분에 앱은 규격(HTTPRoute)만 알면 된다.
- **Envoy는 위 기능을 설정만으로 제공한다.**
  - JWT 검증: `jwt_authn`
  - claim을 헤더로 옮기기: `claim_to_headers`
  - CORS, 라우팅, 타임아웃, 접근 로그
  Envoy Gateway에서는 SecurityPolicy 하나로 JWT, CORS, claim 헤더를 처리한다[^envoy][^envoyjwt][^egjwt].
- **Envoy 뒤에 게이트웨이 앱을 또 두면 같은 일을 두 번 한다.** 학습용 스타터킷에서 중복 계층은 "무엇이 어느 층의 책임인지"를 흐린다(판단).
- **API 게이트웨이 패턴의 본질은 "단일 진입점"이다.** 그 진입점을 직접 코딩하라는 뜻이 아니다[^msgw]. 직접 만든 게이트웨이는 보안 패치와 HTTP 세부 처리(헤더 정규화, 경로 정규화, 슬로우 클라이언트 방어)를 우리가 떠안는다.

### 선택지

| 안 | 구성 | 판단 |
|---|---|---|
| **A** | 진입점 Envoy + user(auth 흡수) + board. fly는 머신 3대 그대로, K8s는 Gateway API + Envoy Gateway | **채택** |
| B | 현 구조 유지(앱 gateway, fly는 edge-fly 통합) | 기각: 직접 만든 게이트웨이를 유지보수해야 하고, fly와 K8s 구성이 다르다(fly만 통합 바이너리) |
| C | fly 머신을 5대로 늘려 Envoy + gateway + auth + user + board | 기각: Free 플랜 머신 한도(3대)를 넘어 종량제가 필요하고 비용이 늘며, Envoy 뒤 gateway는 중복이다 |

### 결정

A안. 로컬(docker compose), fly, K8s가 모두 같은 모양이다.
- **진입**: Envoy가 라우팅, JWT 검증, `x-user-id` 주입, CORS를 맡는다.
- **user**: 회원, 로그인, 토큰 발급, JWKS, 알림을 맡는다.
- **board**: 게시판과 outbox를 맡는다.

| 환경 | 진입 | 설정 원본 |
|---|---|---|
| 로컬 | Envoy 컨테이너(`deploy/compose/dev.yml`) | `deploy/envoy/envoy.yaml.tmpl` |
| fly.io | Envoy 머신 1대(`mbr-edge`) | 같은 템플릿, `scripts/fly/deploy.sh`가 렌더링 |
| K8s | Envoy Gateway가 만든 Envoy Deployment | `deploy/helm/blueprint/templates/gateway.yaml`(Gateway API) |

### 이유

1. 게이트웨이를 표준 구성요소에 맡겨 직접 유지할 코드가 사라진다. 그만큼 학습 초점이 서비스 경계와 플랫폼 경계로 옮겨간다.
2. fly와 K8s의 서비스 구성이 같아진다. 예전 `edge-fly` 같은 fly 전용 조립 바이너리가 없어진다.
3. Envoy는 Apache-2.0 오픈소스이고 CNCF 졸업 프로젝트다[^envoy][^envoylic]. 메모리 사용량은 아래처럼 작다.
   - 실측 A(유휴, 이 저장소 E2E 직후, Envoy 1.40.2 `--concurrency 1`): 약 15.5MiB
   - 실측 B(별도 검증, Envoy 1.39.6, 256MB 제한 컨테이너): 유휴 14.5MiB, 3,000 rps·100 연결 20초 부하에서 최고 21.9MiB, OOM 없음[^verify]
   - 두 측정 모두 클라우드 컨테이너에서 했다. fly 머신에서 잰 값은 아니다.

### 결과와 타협

- **타협(비용)**: fly에서는 Envoy가 1대라 단일 장애점이다. K8s는 Envoy Gateway가 복제본을 둘 수 있다.
- **타협(단순성)**: 설정 원본이 두 개다. fly·로컬은 정적 Envoy 템플릿, K8s는 Gateway API 리소스다.
  - 같은 E2E 21개 항목을 둘 다에 돌려 동작이 같은지 확인했다.
  - K8s 쪽은 `egctl x translate`로 만든 Envoy 설정을 실제 Envoy로 실행해 확인했다.
  - Gateway API YAML 하나에서 fly용 정적 설정을 생성하는 방법도 검증됐다. 하지만 `egctl x translate`가 experimental이라 채택하지 않았다[^verify].
- **타협(단순성)**: 서비스는 Envoy가 넣은 `x-user-id`를 믿는다. JWT를 다시 검증하지 않는다. 이것이 안전하려면 두 조건이 필요하다.
  - 외부 비노출: fly 사설망, K8s NetworkPolicy
  - D5의 헤더 제거
  더 엄격한 구성은 서비스 측 재검증이나 mTLS다(판단).
- 본문 크기 제한은 서비스 쪽 axum 기본값(JSON 2MiB)에 맡긴다. 게이트웨이 앱의 10MiB 제한은 없어졌다.

---

## D2. K8s 진입: Ingress 대신 Gateway API + Envoy Gateway

- **배경**: 차트는 Ingress와 ingress-nginx를 썼다. ingress-nginx는 2026년 3월 은퇴가 발표됐다[^ingressnginx]. Kubernetes의 후속 표준은 Gateway API다[^k8sgw].
- **결정**: Gateway API(Gateway, HTTPRoute)와 Envoy Gateway v1.10.0 구현을 쓴다. JWT와 CORS는 SecurityPolicy가, 헤더 제거는 ClientTrafficPolicy가, 내부 경로 404는 HTTPRouteFilter가 맡는다.
- **이유**: Gateway API는 역할을 나눈다[^gwroles].
  - GatewayClass: 플랫폼 팀
  - Gateway: 클러스터 운영자
  - HTTPRoute: 앱 팀
  구현체를 바꿔도 HTTPRoute는 그대로 쓴다. Envoy Gateway를 고른 이유는 fly·로컬과 같은 Envoy라서 동작을 맞추기 쉽기 때문이다.
- **결과**: GatewayClass `eg`는 차트 밖(`deploy/k8s/gatewayclass.yaml`)에 두었다. 클러스터 단위 리소스는 앱 차트가 만들지 않는다.

---

## D3. auth를 user에 합치고 user가 JWKS를 공개

- **배경**: auth는 DB가 없는 서비스였다. 로그인할 때 user에 gRPC로 자격을 물은 뒤 토큰을 발급했다. fly 머신 3대(Envoy, user, board) 안에 auth 자리가 없다.
- **결정**: user에 다음을 넣는다.
  - 로그인(`POST /api/v1/auth/signin`)
  - RS256 토큰 발급
  - 공개키 집합(`GET /.well-known/jwks.json`, RFC 7517[^jwk])
  개인키는 user에만 있다. Envoy는 JWKS를 가져와 5분간 캐시한다.
- **이유**:
  - 자격 증명의 주인이 user라 로그인도 user에 있는 것이 자연스럽다.
  - JWKS를 쓰면 키를 회전해도 게이트웨이를 다시 배포할 필요가 없다. 예전에는 게이트웨이에 PEM을 환경변수로 넣었다.
- **결과**: 예전의 auth → user 로그인 gRPC는 없어졌다. gRPC 학습 경로는 D4로 옮겼다.

---

## D4. 내부 gRPC: board → user 회원 확인

- **배경**: D3로 유일한 gRPC 호출이 사라졌다. gRPC(tonic) 체험은 원래 학습 목표다.
- **결정**: board는 글이나 댓글을 쓰기 전에 user의 `MemberDirectory.GetMember`를 gRPC로 부른다.
  - 탈퇴했거나 없는 회원이면 user가 `NOT_FOUND`를 돌려주고, board는 403으로 답한다.
  - user가 응답하지 않으면 503이다.
- **이유**: 실제로 필요한 호출이다. access token은 15분간 유효하므로, 탈퇴한 회원도 그 사이에는 토큰을 쓸 수 있었다. 이 결정으로 그 구멍이 막힌다. 표시용 데이터 조립(작성자 닉네임 등)은 D8에 따라 BFF가 맡는다. 그래서 이 호출은 권한 확인에만 쓴다.
- **결과**: 글쓰기마다 내부 호출이 1회 추가된다. fly에서는 user가 상시 켜져 있어(Redis Streams 소비자) 콜드 스타트가 없다.

---

## D5. 클라이언트가 보낸 `x-user-id`는 JWT 검증 전에 지운다

- **배경**: Envoy의 JWT 필터는 토큰이 있으면 `sub`를 `x-user-id`로 넣는다. 토큰 없는 요청도 공개 API(가입, 목록) 때문에 통과시킨다. 이때 클라이언트가 보낸 `x-user-id`가 남아 있으면 남을 사칭할 수 있다.
- **확인된 함정**: 라우트 단계의 헤더 제거(Gateway API `RequestHeaderModifier`, Envoy `request_headers_to_remove`)는 라우터에서 실행된다. 라우터는 JWT 필터 다음이라 검증된 값까지 지운다. 백엔드에는 null이 도착한다. 실측으로 확인했다[^verify].
- **결정**: 요청 처리 맨 앞에서 지운다.
  - fly·로컬: HTTP 연결 관리자의 `early_header_mutation_extensions`[^envoyhcm]
  - K8s: Envoy Gateway ClientTrafficPolicy의 `headers.earlyRequestHeaders.remove`
- **검증**: E2E에서 확인한 항목은 다음과 같다.
  - 위조 헤더만 보냈을 때 401
  - 토큰과 위조 헤더를 함께 보냈을 때 토큰의 `sub`가 이긴다
  - 위조 헤더로 글쓰기를 시도하면 401
  로컬 Envoy와 Gateway API 변환 결과 양쪽에서 통과했다.

---

## D6. 서비스 탐색: Eureka 없이 플랫폼 DNS

- **배경**: 원본은 Eureka를 쓴다.
- **결정**: 따로 띄우지 않는다.
  - K8s: Service DNS(`user.blueprint.svc.cluster.local`)와 kube-proxy가 탐색과 로드밸런싱을 맡는다[^k8ssvc][^k8sdns].
  - fly: `.flycast`(Fly Proxy 경유, 부하 분산, 자동 시작)와 `.internal`(6PN DNS)이 같은 역할을 한다[^flynet].
  - 로컬: `localhost`와 `host.docker.internal`을 쓴다.
- **이유**: 플랫폼이 이미 제공하는 기능이다. 클라이언트 측 탐색 라이브러리와 레지스트리 서버를 운영할 이유가 없다.

---

## D7. AWS 이전 경로 (참고)

**ALB와 API 게이트웨이는 역할이 다르다.**
- ALB는 L7 로드밸런서다. 경로·호스트 라우팅, TLS, Cognito·OIDC 로그인 연동을 한다.
- Amazon API Gateway는 API 관리 서비스다. JWT authorizer, 스로틀링, 사용량 계획을 제공한다[^apigwjwt].
- AWS Load Balancer Controller는 2026-03-06부터 Gateway API를 GA로 지원한다. ALB가 HTTPRoute와 GRPCRoute를, NLB가 TCP·UDP를 맡는다. 공지에는 JWT 검증 기능이 언급되지 않는다[^awslbc].

**경로 1 (권장, 판단)**: NLB + EKS에 Envoy Gateway.
- 차트와 HTTPRoute, SecurityPolicy가 그대로 간다.
- 바뀌는 것은 GatewayClass와 Envoy 서비스 타입(NLB)뿐이다.

**경로 2**: ALB(Gateway API) + Amazon API Gateway(HTTP API JWT authorizer).
- JWT 검증과 `x-user-id` 주입을 API Gateway로 옮겨야 한다. 이 경우 claim을 헤더로 매핑하는 설정을 다시 짜야 한다.
- 관리형 서비스 비용이 든다.

---

## D8. BFF는 FE(Next.js 서버)에서 조립

- **배경**: 화면에 필요한 데이터 조립(예: 글 목록과 작성자 닉네임)을 어디서 할지 정해야 했다.
- **결정**: 게이트웨이에는 조립 로직을 두지 않는다. FE의 서버 측(Next.js Route Handler, Server Component)이 BFF 역할을 한다[^bff][^nextbff].
- **이유**:
  - BFF는 화면 하나(클라이언트 하나)를 위한 백엔드다. FE 팀이 소유하는 것이 패턴의 취지다[^bff].
  - 게이트웨이는 모든 클라이언트가 공유하므로 특정 화면 로직이 들어가면 안 된다[^msgw].
- **결과**:
  - FE는 Vercel에 배포할 예정이고 fly 사설망 밖에 있다. 그래서 Next 서버는 공개 엣지(Envoy)를 HTTPS로 호출한다.
  - 브라우저에서 직접 부르는 경우를 위해 Envoy CORS 허용 출처를 설정할 수 있게 했다. fly는 `.env.fly`의 `CORS_ALLOWED_ORIGINS`, K8s는 `gateway.corsAllowedOrigins`다.
  - 사용자용과 관리자용 FE를 나누는 안과 관리자 기능 배치는 아직 정하지 않았다(향후 과제).

---

## D9. auth는 user 프로세스 안의 독립 모듈로 둔다

- **배경**: D3으로 auth가 user 프로세스에 들어갔다. 나중에 머신 제약이 풀리거나 인증 기능(OAuth, 토큰 갱신, MFA)이 커지면 auth를 별도 서비스로 떼어낼 수 있어야 한다.
- **결정**: auth를 크레이트 `user-auth`(`services/user/auth`)로 분리한다. 프로세스는 하나지만 코드 경계는 서비스 경계처럼 둔다(포트와 어댑터[^hex]).

  | 구성 | 위치 | 내용 |
  |---|---|---|
  | 포트 | `services/user/auth/src/port.rs` | `CredentialVerifier`(이메일·비밀번호 → 회원 id), `ExternalAccounts`(Google·Apple 신원 → 회원 id), `TokenIssuer` |
  | 토큰 | `services/user/auth/src/token.rs` | `AuthConfig`, `JwtConfig`, `JwtIssuer`(RS256, JWKS) |
  | 라우터 | `services/user/auth/src/http.rs` | `POST /api/v1/auth/signin`, `GET /.well-known/jwks.json` |
  | OAuth | `services/user/auth/src/oauth.rs` | Google·Apple 코드 교환(D10) |
  | 연결점 | `services/user/adapters/src/credentials.rs` | `LocalCredentials`: user 유스케이스로 `CredentialVerifier`, `ExternalAccounts`를 구현 |
  | 조립 | `services/user/app/src/main.rs` | `user_auth::router(LocalCredentials(..), issuer, jwks)`를 user 라우터에 합친다 |

- **의존 규칙**: `user-auth`는 `user-domain`, `user-application`, `user-adapters`를 의존하지 않는다(`cargo tree -p user-auth`로 확인). user 쪽에서 auth를 아는 코드는 `credentials.rs`와 `main.rs` 두 곳뿐이다.
- **설정과 데이터 경계**: 설정은 `auth.jwt` 블록 하나(`AuthConfig`)이고, 시크릿은 `APP__AUTH__JWT__PRIVATE_KEY_PEM` 하나다. auth는 DB 테이블이 없으므로 마이그레이션 경계도 없다. 자격 증명(비밀번호 해시)의 주인은 계속 user다.
- **테스트 경계**: `user-auth`의 테스트는 DB 없이 가짜 `CredentialVerifier`로 돈다. 실제 연결은 `credentials.rs` 테스트(SQLite)가 검증한다.

### 별도 서비스로 뗄 때 바꿀 곳

| 순서 | 할 일 | 파일 |
|---|---|---|
| 1 | user에 자격 확인 RPC 추가(예: `MemberDirectory.VerifyCredentials`, `SignInExternal`). 서버 구현은 지금의 `LocalCredentials`를 그대로 호출 | `crates/proto/.../member_directory.proto`, `services/user/adapters/src/grpc.rs` |
| 2 | `services/user/auth`를 `services/auth`로 옮기고 `auth-app` 크레이트(main) 추가. `CredentialVerifier`를 gRPC 클라이언트로 구현 | `services/auth/app/src/main.rs`(새로), `Cargo.toml` members |
| 3 | user에서 auth 라우터 조립과 `auth` 설정, 시크릿 제거 | `services/user/app/src/main.rs`, `services/user/config/*.yaml`, `scripts/fly/deploy.sh`, Helm `user-secrets` |
| 4 | 엣지 라우트를 auth로: `/api/v1/auth`, `/.well-known/jwks.json` | `deploy/envoy/envoy.yaml.tmpl`, Helm `templates/gateway.yaml`(HTTPRoute, SecurityPolicy의 remoteJWKS backendRef), `values.yaml` |
| 5 | 배포 단위 추가 | Helm `values.yaml` services, NetworkPolicy(auth → user gRPC 허용), `deploy/fly/auth.toml`(fly는 머신 4대가 되어 Free 플랜 한도 3대를 넘는다) |

포트 시그니처(`CredentialVerifier`, `ExternalAccounts`, `TokenIssuer`)와 `user_auth::router`는 바뀌지 않는다. 바뀌는 것은 포트를 구현하는 쪽과 조립 위치뿐이다.

---

## D10. Google·Apple 로그인은 공급자별 스위치로 켜고, 켜졌는데 키가 없으면 기동을 멈춘다

- **배경**: 원본 서비스에는 Google·Apple 로그인이 있다. 학습자는 대부분 키가 없고, Apple은 유료 Developer Program이 필요하다. 반대로 켠 줄 알았는데 키가 빠져 있으면 첫 로그인 요청에서야 실패가 드러난다.
- **결정**:
  - 공급자마다 `auth.oauth.<google|apple>.enabled`를 둔다. 모든 프로필에서 기본값은 `false`다.
  - 꺼진 공급자는 키가 없어도 되고, 라우트도 등록하지 않는다(404).
  - 켜진 공급자에 필요한 값이 하나라도 비어 있으면 기동할 때 실패한다. 오류 메시지에 빠진 환경변수 이름을 모두 적는다. Apple 키는 기동 때 파싱까지 한다.
    - Google: `CLIENT_ID`, `CLIENT_SECRET`, `REDIRECT_URI`
    - Apple: `TEAM_ID`, `KEY_ID`, `CLIENT_ID`, `PRIVATE_KEY_PEM`(.p8), `REDIRECT_URI`
    - 환경변수 이름은 `APP__AUTH__OAUTH__<공급자>__<키>`이고, 비밀은 환경변수로만 받는다.
  - 흐름은 OpenID Connect 인가 코드 방식이다. FE(Next.js)가 공급자로 보내고, 돌아온 `code`를 `POST /api/v1/auth/oauth/{google|apple}`에 넘긴다(`code`, 선택 `codeVerifier`(PKCE), Apple 첫 로그인의 `name`). auth 모듈이 공급자 토큰 엔드포인트에서 코드를 교환하고, 받은 ID 토큰으로 회원을 찾거나 만든 뒤 우리 토큰을 발급한다.
- **이유**:
  - 설정만으로 기능을 켜고 끄는 것은 어댑터 원칙과 같다. 잘못된 설정은 요청 시점이 아니라 기동 시점에 드러나는 편이 안전하다(fail fast).
  - 토큰 엔드포인트에서 TLS로 직접 받은 ID 토큰은 서명 대신 TLS 서버 검증으로 발급자를 확인할 수 있다[^oidcval][^googleoidc]. 그래서 `iss`, `aud`, `exp`만 확인하고 공급자 JWKS는 가져오지 않는다. 이 토큰을 다른 구성요소에 넘기지 않는다는 전제다.
  - `email_verified`가 참일 때만 이메일을 쓴다. 검증되지 않은 이메일로 기존 계정과 엮이는 것을 막는다. 같은 이메일의 로컬 계정을 자동으로 연결하지 않는 규칙은 user 유스케이스에 이미 있다.
  - Apple의 client secret은 .p8 키로 서명한 ES256 JWT다(`iss`=Team ID, `aud`=`https://appleid.apple.com`, `sub`=client_id, 헤더 `kid`)[^applecs]. 요청마다 5분짜리로 만든다.
  - PKCE는 OAuth 보안 모범사례가 권하는 방식이라 `codeVerifier`를 받으면 그대로 넘긴다[^rfc9700].
- **결과와 타협**:
  - 이 기능은 auth 모듈(`user-auth`) 안에 있고, user와는 `ExternalAccounts` 포트로만 연결된다(D9).
  - 실제 Google·Apple 계정으로는 검증하지 않았다. 테스트는 가짜 토큰 엔드포인트로 코드 교환, 발급자·대상·만료 검사, 미검증 이메일, 거절된 코드, 설정 검증을 확인한다.


## D11. 로그 기본 전송처는 OTLP(Grafana Cloud), OpenSearch는 선택

- **배경**: 계획서 단계에서는 로그를 OpenSearch(Bonsai 무료)로, 트레이스를 Grafana Cloud로 나눠 보내기로 했다. 그러면 SaaS가 하나 더 늘고, 트레이스에서 해당 요청의 로그로 넘어가려면 두 화면을 오가야 한다.
- **선택지**: (1) OpenSearch 유지, (2) OTLP로 Grafana Cloud(Loki)에 보내고 OpenSearch는 선택 어댑터로 남김, (3) 둘 다 기본.
- **결정**: (2).
  - `telemetry.log.sink`는 `stdout`, `otlp`, `opensearch` 중 여러 개를 고르는 목록이다. 기본값은 `stdout`이다.
  - fly 배포 스크립트는 `.env.fly`에 OTLP 값이 있으면 `otlp`를, OpenSearch URL이 있으면 `opensearch`를 더한다.
  - 스팬 안의 로그에 `trace_id`·`span_id`를 붙이고, W3C `traceparent`를 Envoy → board → user(gRPC)로 전파한다[^w3ctc].
- **이유**:
  - 트레이스와 로그를 같은 ID로 묶으면 한 요청의 흐름을 한 곳에서 따라갈 수 있다. OpenTelemetry 로그 데이터 모델에 `TraceId`, `SpanId` 필드가 있다[^otellogs].
  - 트레이스에 쓰는 OTLP 엔드포인트와 자격 증명을 로그도 그대로 쓰므로 가입할 SaaS가 하나 준다.
  - Grafana Cloud Free는 로그를 월 50GB, 14일 보존까지 받는다[^grafanafree]. 학습용 트래픽에는 충분하다(판단).
  - OTLP는 벤더 중립 규격이라 수신처를 OpenTelemetry Collector나 AWS(ADOT)로 바꿔도 앱 코드는 그대로다.
- **결과와 타협**:
  - Loki는 라벨만 색인하고 본문은 검색 시 훑는다. 본문 전문 검색이 많다면 OpenSearch가 낫다. 그 경우 `opensearch` sink를 켠다.
  - fly는 앱이 직접 OTLP로 보낸다(수집기 없음, 타협). K8s 모범은 stdout + DaemonSet 수집기다([observability.md](observability.md)).
  - Envoy 자체 스팬은 내보내지 않는다. Envoy는 `traceparent`를 전달만 한다.


## D12. local 프로필만 SQLite로 대신 뜨고, 어댑터는 세 DB에서 모두 테스트한다

- **배경**: 처음 받은 학습자가 `cargo run`만으로 서비스를 띄우려면 PostgreSQL 컨테이너와 Flyway 단계가 먼저 필요했다. 또 테스트는 전부 메모리 SQLite로만 돌아서, 운영에서 쓰는 PostgreSQL SQL과 MySQL SQL은 자동 테스트가 한 번도 실행하지 않았다.
- **결정**:
  - `database.url`이 없고 프로필이 `local`이면 `database.sqlite_fallback` 파일(`.data/<서비스>.sqlite`)을 만들어 쓴다. 스키마는 `migrations/<서비스>/sqlite/`의 SQL을 서비스가 적용하고 `embedded_schema_history` 표에 기록한다. 시작할 때 경고 로그를 남긴다.
  - `k8s`, `fly` 프로필은 DB 주소가 없으면 다른 연결을 열기 전에 기동이 실패한다. `sqlite_fallback`이 설정돼 있어도 마찬가지다.
  - 테스트는 세 층이다. 유스케이스는 메모리 가짜 저장소로, 어댑터는 메모리 SQLite로 항상 돈다. 같은 어댑터 테스트가 `TEST_POSTGRES_URL`, `TEST_MYSQL_URL`이 있으면 PostgreSQL, MySQL에서도 돈다. 테스트마다 임시 스키마(또는 DB)를 만들고 그 DB용 마이그레이션 SQL을 적용한다. CI는 두 DB를 서비스 컨테이너로 띄운다.
- **이유**:
  - 내장 DB 대체는 Spring Boot의 내장 DB 자동 구성과 같은 개발 편의다[^bootembedded]. 그러나 운영에서 설정 누락을 조용히 덮으면 데이터가 임시 파일에 쌓였다가 사라진다. 그래서 D10의 OAuth 설정과 같은 규칙(잘못된 설정은 기동 시 실패)을 따른다.
  - 메모리 SQLite는 연결마다 다른 DB가 된다. 연결 풀을 쓰는 실행에서는 파일이 맞다. 재시작해도 데이터가 남는다.
  - SQLite에서만 테스트하면 DB별 차이를 놓친다. 실제로 MySQL 테스트를 처음 돌렸을 때 알림 중복 방지 쿼리(`ON CONFLICT DO NOTHING`)가 MySQL에서 문법 오류였다. MySQL에는 이 구문이 없어서 `ON DUPLICATE KEY UPDATE id = id`가 되도록 고쳤다[^mysqlupsert].
  - DB 컨테이너는 Testcontainers 대신 환경변수 주소로 받는다. 저장소의 Redis 테스트가 이미 이 방식이라 같은 방식을 쓴다. 테스트 코드에 Docker 의존을 넣지 않는다(판단). Testcontainers를 쓰면 `cargo test` 하나로 컨테이너까지 뜨는 장점이 있다[^testcontainers].
- **결과와 타협**:
  - SQLite는 시간을 텍스트로 저장한다. 그래서 모든 시각을 초 단위로 자른다(`blueprint_db::now`). `ON DELETE CASCADE`는 `PRAGMA foreign_keys=ON`이 없으면 동작하지 않으므로 자식 행은 코드에서 지운다.
  - 서비스가 스키마를 적용하는 것은 SQLite 대체 모드뿐이다. 실제 DB는 계속 Flyway가 적용한다.
  - 로컬에서 PostgreSQL·MySQL 테스트를 돌리려면 컨테이너를 직접 띄워야 한다(runbook 2).


[^scg]: Spring Cloud 2025.0.0 (Northfields) 릴리스 공지: https://spring.io/blog/2025/05/29/spring-cloud-2025-0-0-is-abvailable · OpenRewrite 마이그레이션 레시피: https://docs.openrewrite.org/recipes/java/spring/cloud2025/springcloudgatewaydeprecatedmodulesandstarters
[^gwapi]: Gateway API: https://gateway-api.sigs.k8s.io/
[^gwimpl]: Gateway API 구현체 목록: https://gateway-api.sigs.k8s.io/implementations/
[^gwroles]: Gateway API 역할과 페르소나: https://gateway-api.sigs.k8s.io/concepts/roles-and-personas/
[^k8sgw]: Kubernetes, Gateway API: https://kubernetes.io/docs/concepts/services-networking/gateway/
[^ingressnginx]: Kubernetes 블로그, Ingress NGINX 은퇴: https://kubernetes.io/blog/2025/11/11/ingress-nginx-retirement/
[^envoy]: Envoy, What is Envoy: https://www.envoyproxy.io/docs/envoy/latest/intro/what_is_envoy
[^envoylic]: Envoy 라이선스(Apache-2.0): https://github.com/envoyproxy/envoy/blob/main/LICENSE
[^envoyjwt]: Envoy JWT Authentication 필터: https://www.envoyproxy.io/docs/envoy/latest/configuration/http/http_filters/jwt_authn_filter
[^envoyhcm]: Envoy HTTP 연결 관리자 설정(early header mutation 포함): https://www.envoyproxy.io/docs/envoy/latest/api-v3/extensions/filters/network/http_connection_manager/v3/http_connection_manager.proto · 엣지 프록시 모범사례: https://www.envoyproxy.io/docs/envoy/latest/configuration/best_practices/edge
[^egjwt]: Envoy Gateway, JWT Authentication: https://gateway.envoyproxy.io/docs/tasks/security/jwt-authentication/
[^msgw]: microservices.io, API Gateway / Backends for Frontends: https://microservices.io/patterns/apigateway.html
[^bff]: Sam Newman, Backends For Frontends: https://samnewman.io/patterns/architectural/bff/
[^nextbff]: Next.js, Backend for Frontend 가이드: https://nextjs.org/docs/app/guides/backend-for-frontend
[^verify]: 별도 검증(2026-12-09): Envoy 1.39.6, egctl v1.10.0, 256MB·1 CPU 컨테이너. 공개 경로의 위조 헤더 통과, 라우트 단계 제거 시 주입값까지 삭제, 메모리 실측(유휴 14.5MiB, 최고 21.9MiB), egctl 변환 결과의 정적 실행.
[^jwk]: RFC 7517 JSON Web Key: https://www.rfc-editor.org/rfc/rfc7517
[^k8ssvc]: Kubernetes, Service: https://kubernetes.io/docs/concepts/services-networking/service/
[^k8sdns]: Kubernetes, DNS for Services and Pods: https://kubernetes.io/docs/concepts/services-networking/dns-pod-service/
[^flynet]: fly.io, Private Networking: https://fly.io/docs/networking/private-networking/
[^apigwjwt]: Amazon API Gateway, HTTP API JWT authorizer: https://docs.aws.amazon.com/apigateway/latest/developerguide/http-api-jwt-authorizer.html
[^flyfree]: fly.io, Free plan(카드 없을 때 $1·7일, 머신 5분 정지, 카드 등록 시 월 $5, 머신 3대 한도): https://docs.fly.io/about/free-plan.md (2026-12-09 확인)
[^hex]: Alistair Cockburn, Hexagonal Architecture(Ports and Adapters): https://alistair.cockburn.us/hexagonal-architecture/
[^oidcval]: OpenID Connect Core 1.0, 3.1.3.7 ID Token Validation(6단계): https://openid.net/specs/openid-connect-core-1_0.html#IDTokenValidation
[^googleoidc]: Google, OpenID Connect(토큰 엔드포인트, iss 값, email_verified, 직접 받은 ID 토큰의 검증): https://developers.google.com/identity/openid-connect/openid-connect
[^applecs]: Apple, Creating a client secret: https://developer.apple.com/documentation/accountorganizationaldatasharing/creating-a-client-secret
[^rfc9700]: RFC 9700, Best Current Practice for OAuth 2.0 Security(PKCE): https://www.rfc-editor.org/rfc/rfc9700
[^awslbc]: AWS, AWS Load Balancer Controller adds general availability support for Kubernetes Gateway API (2026-03-06): https://aws.amazon.com/blogs/networking-and-content-delivery/aws-load-balancer-controller-adds-general-availability-support-for-kubernetes-gateway-api
[^w3ctc]: W3C Trace Context: https://www.w3.org/TR/trace-context/
[^otellogs]: OpenTelemetry Logs Data Model: https://opentelemetry.io/docs/specs/otel/logs/data-model/
[^grafanafree]: Grafana Cloud 요금(Free: 로그·트레이스 각 월 50GB, 14일 보존): https://grafana.com/pricing/ (2026-12-09 확인)
[^bootembedded]: Spring Boot, Embedded Database Support: https://docs.spring.io/spring-boot/reference/data/sql.html#data.sql.datasource.embedded
[^mysqlupsert]: MySQL 8.4, INSERT ... ON DUPLICATE KEY UPDATE: https://dev.mysql.com/doc/refman/8.4/en/insert-on-duplicate.html
[^testcontainers]: Testcontainers for Rust: https://rust.testcontainers.org/
