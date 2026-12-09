# Runbook: 처음부터 fly.io 배포까지

이 문서는 처음 보는 사람도 위에서 아래로 명령을 하나씩 실행하며 따라 할 수 있게 썼다. 각 단계는 같은 형식이다.

- **실행**: 터미널에 붙여 넣을 명령
- **확인**: 성공했는지 보는 명령과 기대 결과
- **안 되면**: 자주 나는 오류와 해결

명령은 macOS(Apple Silicon) 기준이다. Linux는 `brew` 대신 배포판 패키지 관리자를 쓰면 된다. 모든 명령은 저장소 루트(`microservices-blueprint-rust/`)에서 실행한다.

## 목차

1. [도구 설치](#1-도구-설치)
2. [빌드와 테스트](#2-빌드와-테스트)
   - [2-1. 프로필과 설정](#2-1-프로필과-설정)
3. [로컬 실행 (내 컴퓨터)](#3-로컬-실행-내-컴퓨터)
4. [로컬 Kubernetes (minikube + Helm)](#4-로컬-kubernetes-minikube--helm)
5. [fly.io 배포](#5-flyio-배포)
6. [로컬 CI/CD (Jenkins, Argo CD)](#6-로컬-cicd-jenkins-argo-cd)
7. [문제 해결](#7-문제-해결)

포트 표 (자주 본다):

| 구성요소 | HTTP | gRPC |
|---|---|---|
| edge (Envoy, 로컬은 Docker) | 8080 | |
| user (로그인, 토큰, JWKS 포함) | 8082 | 50051 |
| board | 8083 | |

요청은 항상 edge를 거친다. edge가 JWT를 검증해 `x-user-id`를 넣고 user나 board로 보낸다. board는 글을 쓰기 전에 user에 gRPC로 회원인지 묻는다.

---

## 1. 도구 설치

필요한 것만 설치한다. 3절까지는 1-1, 1-2만 있으면 된다.

### 1-1. Rust (필수)

**실행**

```sh
brew install rustup
rustup-init -y
source "$HOME/.cargo/env"
```

**확인**

```sh
rustc --version
```

기대 결과: 저장소의 `rust-toolchain.toml`이 버전을 고정하므로, 저장소 안에서 처음 실행하면 `1.97.0`이 자동 설치되고 `rustc 1.97.0 (...)`이 나온다.

### 1-2. Docker (필수: 로컬 DB와 Redis)

**실행**: [Docker Desktop](https://docs.docker.com/desktop/setup/install/mac-install/)을 설치하고 앱을 한 번 실행한다.

**확인**

```sh
docker version --format '{{.Server.Version}}'
docker compose version
```

기대 결과: 버전 번호가 두 줄 나온다. `Cannot connect to the Docker daemon`이 나오면 Docker Desktop이 켜져 있지 않은 것이다.

### 1-3. fly.io CLI (5절)

```sh
brew install flyctl
fly auth login          # 브라우저가 열린다. 카드 없이도 가입되지만 체험 제약이 있다(5절 5-0)
fly auth whoami         # 확인: 로그인한 이메일이 나온다
```

### 1-4. minikube, kubectl, Helm (4절)

```sh
brew install minikube kubectl helm
minikube version && kubectl version --client && helm version --short
```

---

## 2. 빌드와 테스트

**실행**

```sh
cargo build --workspace
cargo test --workspace
```

**확인**: 마지막 줄들이 `test result: ok.`이고 `FAILED`가 없으면 된다. DB나 Redis가 없어도 돈다.

테스트는 세 층이다.

| 층 | 무엇을 | 무엇으로 | 언제 도나 |
|---|---|---|---|
| 도메인·유스케이스 | 규칙(가입, 탈퇴, 권한, 알림 중복 방지) | 메모리 가짜 저장소 | 항상 |
| 어댑터(SQLite) | SeaORM 쿼리와 SQLite 마이그레이션 SQL | 메모리 SQLite | 항상 |
| 어댑터(PostgreSQL·MySQL) | 같은 어댑터 테스트를 실제 DB에서, 그 DB용 마이그레이션 SQL로 | Docker 컨테이너 | 환경변수가 있을 때(CI는 항상) |

PostgreSQL·MySQL 테스트는 테스트마다 임시 스키마(또는 DB)를 만들고 끝나면 지운다.

```sh
docker compose -f deploy/compose/dev.yml --profile mysql up -d --wait postgres redis mysql
TEST_POSTGRES_URL=postgres://postgres:postgres@localhost:5432/postgres \
TEST_MYSQL_URL=mysql://root:root@127.0.0.1:3306/mysql \
TEST_REDIS_URL=redis://localhost:6379 \
cargo test --workspace -- --nocapture 2>&1 | grep -c 'backend: mysql'
```

**확인**: 숫자가 0이 아니면 MySQL에서도 돌았다. `TEST_REDIS_URL`은 Redis Streams 어댑터 테스트용이다.

**안 되면**: `linker 'cc' not found` → `xcode-select --install`.

### 2-1. 프로필과 설정

Rust에는 Spring 같은 실행 프로필 기능이 없다(Cargo의 `profile`은 dev/release 빌드 설정이라 다른 것이다). 그래서 `crates/core/src/config.rs`에 직접 만들었다.

| Spring | 이 저장소 |
|---|---|
| `SPRING_PROFILES_ACTIVE` | `APP_PROFILE` (`local`, `k8s`, `fly` 중 하나) |
| `application.yml` | `services/<서비스>/config/default.yaml` (항상 읽음) |
| `application-<profile>.yml` | `services/<서비스>/config/<profile>.yaml` |
| 환경변수 덮어쓰기 | `APP__<섹션>__<키>` (밑줄 2개) |

읽는 순서(뒤가 이긴다): `default.yaml` → `<APP_PROFILE>.yaml` → `APP__` 환경변수.

- `APP_PROFILE`에는 기본값이 없다. 운영 머신에서 빠뜨리면 `local`로 조용히 뜨는 대신 기동이 실패한다.
- `cargo run`과 `cargo test`는 `.cargo/config.toml`이 `APP_PROFILE=local`을 넣어 준다. 셸에서 이미 지정한 값은 덮어쓰지 않는다.
- YAML 파일은 컴파일할 때 바이너리에 들어간다(`include_str!`). 실행 파일 하나만 옮겨도 되고, YAML을 고치면 다시 빌드해야 한다.
- YAML에는 비밀이 아닌 값만 둔다. DB URL, Redis URL, JWT 키 같은 비밀은 환경변수로만 받는다(12-Factor의 "설정은 환경에")[^12fconfig].
- 서비스는 `.env` 파일을 읽지 않는다. `export`, direnv, fly secrets, Kubernetes Secret으로 넣는다.

**예 1. 그냥 실행 (local 프로필)**

```sh
cargo run -p board-app
```

로그 첫 줄 근처에 `starting board profile=local`이 보인다.

**예 2. 키 하나 덮어쓰기**

`telemetry.log.filter`를 바꾸려면 점(`.`)을 `__`로 바꾸고 앞에 `APP__`를 붙인다.

```sh
APP__TELEMETRY__LOG__FILTER=debug cargo run -p board-app
```

**예 3. 다른 프로필로 실행**

```sh
cargo build --release -p board-app
APP_PROFILE=k8s APP__DATABASE__URL=postgres://board:board@localhost:5432/board \
  APP__EVENTS__REDIS__URL=redis://localhost:6379 ./target/release/board
```

`k8s`와 `fly` 프로필은 비밀이 하나라도 없으면 시작하지 않는다.

**예 4. 프로필 없이 실행하면**

```sh
cargo build -p board-app && env -u APP_PROFILE ./target/debug/board
```

기대 결과: `APP_PROFILE is not set; use one of: local, k8s, fly`로 멈춘다(의도된 동작).

**DB 주소가 없을 때 (local 전용 SQLite)**

`local` 프로필에서 `APP__DATABASE__URL`이 없으면 `.data/<서비스>.sqlite` 파일을 만들어 쓴다. Spring Boot가 내장 DB(H2)를 쓰는 것과 비슷하다. 스키마는 `migrations/<서비스>/sqlite/`의 SQL을 서비스가 직접 적용한다. 시작할 때 다음 경고가 나온다.

```
WARN APP__DATABASE__URL is not set: using the local SQLite fallback (local profile only)
```

`k8s`, `fly` 프로필은 DB 주소가 없으면 시작하지 않는다. 운영에서 설정이 빠진 것을 조용히 SQLite로 덮으면 데이터가 사라지기 때문이다. `.data/`는 git에 올라가지 않는다. 지우면 처음부터 다시 만든다.

---

## 3. 로컬 실행 (내 컴퓨터)

서비스 2개(user, board)를 터미널 하나씩 띄운다. Redis와 edge(Envoy)는 Docker로 띄운다. DB는 두 가지 중 하나를 고른다.

- **SQLite(기본, 준비 없음)**: `APP__DATABASE__URL`을 넣지 않으면 된다. 3-2는 건너뛴다.
- **PostgreSQL(운영과 같은 DB)**: 3-2로 스키마를 만들고, 3-4에서 서비스마다 `APP__DATABASE__URL`을 넣는다.

### 3-1. PostgreSQL, Redis, Envoy 띄우기

**실행**

```sh
docker compose -f deploy/compose/dev.yml up -d --wait
```

**확인**

```sh
docker compose -f deploy/compose/dev.yml ps
```

기대 결과: `postgres`, `redis`가 `healthy`, `envoy`가 `Up`. `envoy-config`는 Envoy 설정(`deploy/envoy/envoy.yaml.tmpl`)을 한 번 만들고 끝나므로 목록에 없어도 정상이다.

Envoy는 컨테이너 안에서 `host.docker.internal`로 내 컴퓨터의 user(8082), board(8083)를 부른다. 서비스를 띄우기 전에는 8080으로 API를 불러도 503이 나온다.

DB는 서비스마다 따로 있다(`user`, `board`). 계정과 비밀번호는 `deploy/compose/initdb/01-databases.sql`에 있는 로컬 전용 값이다.

### 3-2. 스키마 만들기 (Flyway, PostgreSQL을 쓸 때만)

**실행**

```sh
docker compose -f deploy/compose/dev.yml --profile migrate run --rm migrate-user
docker compose -f deploy/compose/dev.yml --profile migrate run --rm migrate-board
```

**확인**: 각각 `Successfully applied 1 migration` 또는 `Schema "public" is up to date`.

마이그레이션 SQL은 `migrations/<서비스>/postgresql/V1__init.sql`이다. 스키마를 바꿀 때는 기존 파일을 고치지 말고 `V2__설명.sql`을 새로 만든다.

### 3-3. JWT 키 만들기

user가 개인키로 토큰에 서명한다. 공개키는 user가 `/.well-known/jwks.json`으로 내놓고, Envoy가 그것을 받아 검증한다.

**실행**

```sh
eval "$(scripts/gen-jwt-keys.sh)"
```

**확인**

```sh
echo "${APP__AUTH__JWT__PRIVATE_KEY_PEM%%\\n*}"
```

기대 결과: `-----BEGIN PRIVATE KEY-----`. 키 파일은 `.keys/`에 생기고 git에 올라가지 않는다. 새 터미널을 열 때마다 `eval` 줄을 다시 실행한다.

### 3-4. 서비스 실행 (터미널 2개)

각 터미널에서 저장소 루트로 이동한 뒤 실행한다. `APP_PROFILE=local`은 `.cargo/config.toml`이 넣어 준다.

```sh
# 터미널 1 (user는 토큰에 서명하므로 키가 필요하다)
eval "$(scripts/gen-jwt-keys.sh)"; cargo run -p user-app
# 터미널 2
cargo run -p board-app
```

PostgreSQL을 쓸 때는 각 줄 앞에 DB 주소를 붙인다.

```sh
# 터미널 1
eval "$(scripts/gen-jwt-keys.sh)"; APP__DATABASE__URL=postgres://user:user@localhost:5432/user cargo run -p user-app
# 터미널 2
APP__DATABASE__URL=postgres://board:board@localhost:5432/board cargo run -p board-app
```

**확인** (세 번째 터미널)

```sh
for p in 8080 8082 8083; do curl -s localhost:$p/health/ready; echo " <- $p"; done
curl -s localhost:8080/.well-known/jwks.json | jq '.keys[0].kid'
```

기대 결과: `ok <- 8080`, `ok <- 8082`, `ok <- 8083` 3줄, 그리고 `"k1"`. 처음 `cargo run`은 컴파일 때문에 1~2분 걸리니 `ok`가 안 나오면 잠시 뒤 다시 확인한다.

### 3-5. 기능 확인 (edge 경유)

아래 명령은 앞에서 나온 값을 변수에 담아 다음 명령에 넘긴다. `jq`가 없으면 `brew install jq`.

```sh
GW=http://localhost:8080
JSON='content-type: application/json'

# 1) 회원가입: 새 회원 id가 나온다
curl -s -X POST $GW/api/v1/users -H "$JSON" \
  -d '{"email":"alice@example.com","password":"Passw0rd!long","nickname":"alice"}'

# 2) 로그인: accessToken이 나온다 (user가 서명)
TOKEN=$(curl -s -X POST $GW/api/v1/auth/signin -H "$JSON" \
  -d '{"email":"alice@example.com","password":"Passw0rd!long"}' | jq -r .accessToken)
echo "${TOKEN:0:20}..."

# 3) 내 정보
curl -s $GW/api/v1/users/me -H "authorization: Bearer $TOKEN"

# 4) 글쓰기와 목록 (board가 user에 gRPC로 회원 확인)
POST_ID=$(curl -s -X POST $GW/api/v1/posts -H "$JSON" -H "authorization: Bearer $TOKEN" \
  -d '{"title":"hello","content":"first post"}' | jq -r .id)
curl -s "$GW/api/v1/posts"

# 5) 다른 계정의 댓글 -> 알림 (board -> Redis Streams -> user)
#    자기 글에 단 댓글은 알림을 만들지 않으므로 두 번째 계정을 쓴다.
curl -s -X POST $GW/api/v1/users -H "$JSON" \
  -d '{"email":"bob@example.com","password":"Passw0rd!long","nickname":"bob"}'
TOKEN_BOB=$(curl -s -X POST $GW/api/v1/auth/signin -H "$JSON" \
  -d '{"email":"bob@example.com","password":"Passw0rd!long"}' | jq -r .accessToken)
curl -s -X POST $GW/api/v1/posts/$POST_ID/comments -H "$JSON" -H "authorization: Bearer $TOKEN_BOB" \
  -d '{"body":"nice"}'
sleep 3
curl -s $GW/api/v1/users/me/notifications -H "authorization: Bearer $TOKEN"
```

기대 결과: 마지막 명령에 `"kind":"COMMENT_ON_POST"` 알림 1건.

보안 확인: 헤더 위조는 막혀야 한다.

```sh
curl -s -o /dev/null -w '%{http_code}\n' $GW/api/v1/users/me -H 'x-user-id: someone-else'
```

기대 결과: `401`. Envoy가 외부에서 온 `x-user-id`를 JWT 검증 전에 지운다. 지우지 않으면 누구나 헤더만 붙여 다른 회원으로 행세할 수 있다.

토큰과 남의 id를 같이 보내도 토큰의 주인이 이긴다.

```sh
curl -s $GW/api/v1/users/me -H "authorization: Bearer $TOKEN" -H 'x-user-id: someone-else' | jq -r .nickname
```

기대 결과: `alice`.

### 3-5a. Google·Apple 로그인 켜기 (선택)

기본값은 둘 다 꺼짐이다. 꺼져 있으면 키가 필요 없고 `/api/v1/auth/oauth/*`는 404다. 켰는데 키가 빠져 있으면 첫 로그인 요청이 아니라 기동 시점에 실패한다.

| 공급자 | 켜는 값 | 함께 필요한 값(하나라도 비면 user가 기동하지 않는다) |
|---|---|---|
| Google | `APP__AUTH__OAUTH__GOOGLE__ENABLED=true` | `..._CLIENT_ID`, `..._CLIENT_SECRET`, `..._REDIRECT_URI` |
| Apple | `APP__AUTH__OAUTH__APPLE__ENABLED=true` | `..._TEAM_ID`, `..._KEY_ID`, `..._CLIENT_ID`, `..._PRIVATE_KEY_PEM`(.p8), `..._REDIRECT_URI` |

- Google은 Google Cloud 콘솔의 OAuth 클라이언트(웹 애플리케이션), Apple은 유료 Apple Developer Program의 Services ID와 키(.p8)가 필요하다.
- `REDIRECT_URI`는 공급자에 등록한 FE 주소와 같아야 한다. FE는 돌아온 `code`를 아래처럼 넘긴다.

```sh
curl -s -X POST $GW/api/v1/auth/oauth/google -H "$JSON" -d '{"code":"<공급자가 준 code>"}'
# PKCE를 썼다면 "codeVerifier", Apple 첫 로그인이면 "name"도 넣는다
```

키 없이 켜 보면 기동이 멈추고 빠진 변수 이름이 나온다.

```sh
eval "$(scripts/gen-jwt-keys.sh)"; APP__AUTH__OAUTH__GOOGLE__ENABLED=true cargo run -p user-app
# 기대 결과(DB에 연결하기 전에 멈춘다):
#   auth.oauth.google is enabled but these are not set: APP__AUTH__OAUTH__GOOGLE__CLIENT_ID, ...
```

fly는 `.env.fly`, minikube는 `.env.k8s`에 같은 이름으로 적으면 배포 스크립트가 user에 넘긴다.

### 3-6. 정리

```sh
# 각 서비스 터미널에서 Ctrl+C (graceful shutdown 로그가 나온다)
docker compose -f deploy/compose/dev.yml down        # 데이터 유지 (Envoy도 멈춘다)
docker compose -f deploy/compose/dev.yml down -v     # 데이터까지 삭제
rm -rf .data                                         # SQLite 파일 삭제
```

---

## 4. 로컬 Kubernetes (minikube + Helm)

상세 설명은 [deploy-k8s.md](deploy-k8s.md). 여기서는 명령 순서만 따라간다.

### 4-1. 클러스터 준비

```sh
minikube start --cni=calico
minikube addons enable registry
kubectl get nodes
kubectl -n kube-system get pods -l k8s-app=calico-node
```

기대 결과: `minikube   Ready`, `calico-node-xxxxx   1/1 Running`.

이미 Calico 없이 만든 클러스터가 있으면 `minikube delete` 후 다시 시작한다. CNI는 만든 뒤에 바꿀 수 없다. Calico가 없으면 NetworkPolicy가 만들어져도 아무것도 막지 않는다.

진입점은 Envoy Gateway다(Ingress 대신 Gateway API). 클러스터에 한 번만 설치한다.

```sh
helm install eg oci://docker.io/envoyproxy/gateway-helm --version v1.10.0 \
  -n envoy-gateway-system --create-namespace
kubectl wait --timeout=5m -n envoy-gateway-system deployment/envoy-gateway --for=condition=Available
kubectl apply -f deploy/k8s/gatewayclass.yaml
kubectl get gatewayclass eg
```

기대 결과: `eg   gateway.envoyproxy.io/gatewayclass-controller   True`.

이미지를 레지스트리에 올리는 쪽은 Docker 데몬이다. Docker Desktop의 데몬은 VM 안에서 돌아서, 데몬이 보는 `localhost`는 맥이 아니다. 그래서 맥에서 `kubectl port-forward`로 연 5000 포트에는 push가 닿지 않는다. 데몬 쪽 `localhost:5000`을 minikube 레지스트리로 잇는 중계 컨테이너를 띄운다([minikube 레지스트리 문서](https://minikube.sigs.k8s.io/docs/handbook/registry/)).

```sh
docker run -d --name mbr-registry-relay --network=host alpine:3.22 \
  sh -c "apk add --no-cache socat && socat TCP-LISTEN:5000,reuseaddr,fork TCP:$(minikube ip):5000"
```

확인: `docker run --rm --network=host curlimages/curl -s localhost:5000/v2/_catalog` → `{"repositories":[]}`. 맥에서 바로 `curl localhost:5000`을 하면 안 된다. macOS의 AirPlay 수신기가 5000 포트를 쓰고 있어서 다른 응답이 온다.

### 4-2. 값 파일

```sh
cp .env.k8s.sample .env.k8s
```

기본값은 3절의 compose DB와 Redis를 `host.minikube.internal`로 가리킨다(계정도 compose와 같다). 3-1이 켜져 있어야 한다.

### 4-3. 배포

```sh
scripts/k8s/deploy.sh
```

이미지 2개(user, board) 빌드 → 레지스트리 push → Secret, ConfigMap 생성 → `helm upgrade --install` 순서로 진행된다. 처음에는 빌드에 수 분 걸린다.

**확인**

```sh
kubectl -n blueprint get pods
helm -n blueprint list
```

기대 결과: pod 4개(서비스마다 2개)가 `Running`, `READY 1/1`. 마이그레이션 Job은 성공 후 지워진다.

진입점도 확인한다.

```sh
kubectl -n blueprint get gateway,httproute
kubectl -n blueprint get securitypolicy,clienttrafficpolicy
kubectl -n envoy-gateway-system get pods
```

기대 결과: Gateway `PROGRAMMED True`, HTTPRoute 1개, 정책 2개, `envoy-blueprint-blueprint-...` pod가 `Running`.

보안 설정도 확인한다.

```sh
kubectl get ns blueprint --show-labels            # pod-security.kubernetes.io/enforce=restricted
kubectl -n blueprint get networkpolicy,pdb
```

기대 결과: NetworkPolicy 4개(`blueprint-default-deny`, `blueprint-egress`, `user-ingress`, `board-ingress`), PDB 2개.

NetworkPolicy가 실제로 막는지 본다. 같은 네임스페이스에 임시 pod를 띄워 user를 직접 부르면 실패해야 한다(user의 HTTP는 Envoy Gateway 네임스페이스에서 오는 요청만, gRPC는 board에서 오는 요청만 받는다).

```sh
kubectl -n blueprint run np-test --rm -i --restart=Never --image=curlimages/curl \
  --overrides='{"spec":{"securityContext":{"runAsNonRoot":true,"runAsUser":100,"seccompProfile":{"type":"RuntimeDefault"}},"containers":[{"name":"np-test","image":"curlimages/curl","args":["-sS","-m","5","http://user:8082/health/live"],"securityContext":{"allowPrivilegeEscalation":false,"capabilities":{"drop":["ALL"]}}}]}}'
```

기대 결과: `Connection timed out` 같은 오류(차단됨). `--overrides`가 긴 이유는 `restricted` 네임스페이스라 임시 pod도 규칙을 지켜야 해서다.

### 4-4. 접속

```sh
minikube tunnel                                   # 별도 터미널, 비밀번호를 물을 수 있다
kubectl -n envoy-gateway-system get svc           # envoy-blueprint-... EXTERNAL-IP 확인 (보통 127.0.0.1)
echo "127.0.0.1 blueprint.local" | sudo tee -a /etc/hosts
curl -s http://blueprint.local/api/v1/posts       # {"items":[],...}
```

이후 3-5의 명령에서 `GW=http://blueprint.local`로 바꿔 실행하면 같은 기능을 확인할 수 있다.

### 4-5. 정리

```sh
helm -n blueprint uninstall blueprint
helm -n envoy-gateway-system uninstall eg        # Envoy Gateway까지 지울 때
docker rm -f mbr-registry-relay
minikube stop
```

---

## 5. fly.io 배포

상세 설명은 [deploy-fly.md](deploy-fly.md).

### 5-0. 비용과 체험 제약 (먼저 읽기)

fly.io 머신 3대는 "무료"가 아니다. 3대는 Free 플랜의 머신 한도다.
- 카드 없음: 1회 $1 크레딧(7일). 머신이 5분마다 강제로 멈춘다. 이 저장소의 user는 멈춘 뒤 다시 켜지지 않아 edge가 504를 낸다.
- 카드 등록: 매달 $5 크레딧. 넘으면 그 달 사용 전체가 정가로 청구된다.
- 예상(추정): user 상시 약 $2.19/월 + edge, board 실행 시간. 3대 모두 상시면 약 $6.57/월.

근거와 계산은 [deploy-fly.md의 비용과 체험 제약](deploy-fly.md#비용과-체험-제약).

### 5-1. 외부 서비스 가입 (무료 플랜)

| 서비스 | 할 일 | `.env.fly` 키 |
|---|---|---|
| Supabase | 프로젝트 2개(user, board). Connect > Session pooler(5432) 문자열 복사 | `USER_DATABASE_URL`, `BOARD_DATABASE_URL` |
| Redis Cloud | 무료 DB 1개. Connect > redis-cli의 `redis://...` 부분 | `REDIS_URL` |
| Grafana Cloud (권장) | OTLP endpoint와 Authorization 헤더. 트레이스와 로그를 함께 받는다 | `OTLP_ENDPOINT`, `OTLP_AUTHORIZATION` |
| Bonsai (선택) | OpenSearch 클러스터. 전문 검색이 필요할 때만. 자격 증명 포함 URL | `OPENSEARCH_URL` |
| Sentry (선택) | 프로젝트 DSN | `SENTRY_DSN` |

### 5-2. `.env.fly` 작성

```sh
cp .env.fly.sample .env.fly
chmod 600 .env.fly
open -e .env.fly          # 편집기로 값 입력
```

Supabase 문자열 끝에 `?sslmode=require`를 붙인다. 비밀번호에 URL 특수문자(`@ : / ? #`)가 있으면 대시보드에서 영문과 숫자로만 다시 만든다.

**확인**: 값이 실제로 연결되는지 본다(비밀번호가 화면에 나오지 않게 변수로 넘긴다).

```sh
set -a; . ./.env.fly; set +a
docker run --rm -e U="$USER_DATABASE_URL" postgres:17-alpine sh -c 'psql "$U" -tc "select 1"'
docker run --rm -e U="$BOARD_DATABASE_URL" postgres:17-alpine sh -c 'psql "$U" -tc "select 1"'
docker run --rm -e U="$REDIS_URL" redis:8-alpine sh -c 'redis-cli -u "$U" ping'
```

기대 결과: `1`, `1`, `PONG`.

### 5-3. 배포

```sh
scripts/fly/deploy.sh
```

순서: 앱 생성 → 마이그레이션 → 시크릿 등록 → user, board(사설) → edge(공개, Envoy). 이미지는 fly 원격 빌더가 만든다. edge는 배포 직전에 Envoy 설정을 렌더링해 이미지에 넣는다. 마지막 줄에 `edge: https://<접두사>-edge.fly.dev`가 나온다.

브라우저(예: Vercel의 Next.js)에서 API를 직접 부르려면 `.env.fly`의 `CORS_ALLOWED_ORIGINS`에 출처를 쉼표로 넣고 `scripts/fly/deploy.sh edge`를 다시 실행한다.

앱 이름 `mbr-*`가 이미 쓰이고 있으면 `.env.fly`의 `FLY_APP_PREFIX`를 바꾸고 다시 실행한다.

**확인**

```sh
fly status -a mbr-user      # machine 1개 started
fly ips list -a mbr-user    # private (Flycast) 주소만 있어야 한다
fly status -a mbr-edge
curl -s https://mbr-edge.fly.dev/health/ready     # ok
```

그다음 3-5의 명령을 `GW=https://mbr-edge.fly.dev`로 실행한다. 글쓰기가 되면 board → user gRPC가 Flycast를 통과한 것이다.

### 5-4. 로그와 재배포

```sh
fly logs -a mbr-edge                 # 실시간 로그 (Ctrl+C로 종료)
scripts/fly/deploy.sh edge           # 한 앱만 다시 배포
fly secrets list -a mbr-user         # 등록된 시크릿 이름(값은 안 보인다)
```

### 5-5. 테스트 후 머신 끄기 (비용 멈추기)

운영이 아니라 테스트라면 확인이 끝나는 즉시 머신을 멈춘다. 멈춘 머신은 CPU·메모리 요금이 나가지 않는다(디스크 rootfs 요금만 소액, 5-0 참고).

```sh
# 세 앱의 머신을 모두 멈춘다
for a in mbr-edge mbr-board mbr-user; do fly machine stop -a "$a" $(fly machine list -a "$a" -q); done
fly status -a mbr-user       # 확인: machine 상태가 stopped
```

다시 테스트할 때는 user와 board를 먼저 켠다. user는 상시 실행 전제라 요청이 와도 스스로 켜지지 않는다. edge는 첫 요청에 자동으로 켜진다.

```sh
for a in mbr-user mbr-board; do fly machine start -a "$a" $(fly machine list -a "$a" -q); done
curl -s https://mbr-edge.fly.dev/health/ready     # ok
```

카드 없는 체험 계정은 머신이 5분마다 강제로 멈춘다. 테스트는 시작 후 5분 안에 끝내거나, 멈추면 위 명령으로 다시 켠다.

아예 지우려면 아래 명령을 쓴다. 되돌릴 수 없다. `fly scale count 0`도 머신을 **삭제**하므로(정지가 아니다) 다시 쓰려면 재배포해야 한다.

```sh
fly apps destroy mbr-edge -y
```


### 5-6. 텔레메트리 방식 바꾸기 (Alloy 사이드카 ↔ 직접 전송)

기본은 사이드카다. user, board 머신마다 Grafana Alloy 컨테이너가 같이 뜬다([observability.md](observability.md)).

**확인**

```sh
fly machine status $(fly machine list -a mbr-user -q) -a mbr-user | grep -i -A3 container
fly logs -a mbr-user --no-tail | grep -i alloy | tail
```

기대 결과: 컨테이너 `app`, `alloy` 두 개. 머신이 막 켜진 뒤 약 95초 동안은 서비스 로그에 `BatchSpanProcessor.ExportError: network error`가 보일 수 있다. Alloy가 아직 OTLP를 받지 못하는 구간이고, 그 뒤로는 사라진다.

**주의**: 사이드카 설정에서 필드를 빼도(예: Alloy 옵션 하나) `fly deploy`는 머신에 남은 기존 값을 지우지 않고 합친다. 필드를 뺄 때는 아래 "직접 전송으로 바꾸기"처럼 Machines API로 설정 전체를 바꾼다.

**직접 전송으로 바꾸기**

`.env.fly`에 `FLY_TELEMETRY=direct`를 넣고 다시 배포하면 될 것 같지만, 이미 사이드카로 뜬 머신은 `fly deploy`가 컨테이너 목록을 그대로 둔다(fly 멀티 컨테이너는 실험 기능이다). 그래서 머신 설정을 먼저 단일 이미지로 바꾼 뒤 배포한다. `jq`가 필요하다(`brew install jq`).

```sh
app=mbr-user                                   # board도 같은 방법
id=$(fly machine list -a "$app" -q)
token=$(fly auth token)
api="https://api.machines.dev/v1/apps/$app/machines/$id"
curl -s -H "Authorization: Bearer $token" "$api" | jq '.config' > /tmp/before.json
# app 컨테이너의 이미지를 머신 이미지로 올리고 containers를 지운다
jq '.image = ([.containers[] | select(.name=="app") | .image][0]) | del(.containers)' \
  /tmp/before.json > /tmp/single.json
curl -s -X POST -H "Authorization: Bearer $token" -H 'Content-Type: application/json' \
  -d "{\"config\": $(cat /tmp/single.json)}" "$api" | jq '.state'
```

그다음 배포한다. Alloy용 시크릿은 머신을 바꾼 뒤에 지운다(먼저 지우면 위 요청이 "secret not found"로 실패한다).

```sh
FLY_TELEMETRY=direct scripts/fly/deploy.sh user
fly secrets unset GRAFANA_OTLP_ENDPOINT GRAFANA_OTLP_AUTH -a mbr-user
```

**확인**: `fly machine status`에 컨테이너 목록이 없고, 서비스 로그에 `otlp=true`가 보이면 된다.

이 절차는 검증 때 Machines API로 설정 전체를 바꿔 복구한 방법을 옮긴 것이다. 위 명령 그대로 실행해 보지는 않았다.

**사이드카로 되돌리기**: `.env.fly`에서 `FLY_TELEMETRY`를 지우고(기본 sidecar) `scripts/fly/deploy.sh user`, `scripts/fly/deploy.sh board`.

---

## 6. 로컬 CI/CD (Jenkins, Argo CD)

흐름: `git push` → Jenkins(검증, 이미지 빌드·push) → Argo CD(Helm 차트를 클러스터와 동기화).

### 6-1. Jenkins

```sh
docker compose -f deploy/compose/ci.yml up -d --build
docker compose -f deploy/compose/ci.yml exec jenkins cat /var/jenkins_home/secrets/initialAdminPassword
```

http://localhost:8090 접속 → 위 비밀번호 입력 → 추천 플러그인 설치 → 새 Pipeline 작업에서 "Pipeline script from SCM", 저장소 URL, Script Path `deploy/jenkins/Jenkinsfile`.

Jenkins는 호스트의 Docker 데몬으로 이미지를 올린다. 4-1의 중계 컨테이너가 켜져 있으면 기본 파라미터 `REGISTRY=localhost:5000` 그대로 된다.

Deploy 단계는 `main`일 때만 돌고, Argo CD(6-3)에 새 태그를 알린다. 6-3을 마친 뒤 Argo CD를 Jenkins에서 보이게 열고, 토큰을 Jenkins에 넣는다.

```sh
kubectl -n argocd port-forward --address 0.0.0.0 svc/argocd-server 8443:443   # 별도 터미널
kubectl -n argocd get secret argocd-initial-admin-secret -o jsonpath='{.data.password}' | base64 -d
```

https://localhost:8443 에 `admin`과 위 비밀번호로 로그인해 세션 토큰을 받는다(`argocd login localhost:8443 --insecure` 후 `~/.config/argocd/config`의 `auth-token`, 또는 `/api/v1/session` 응답의 `token`). Jenkins > Credentials에 종류 "Secret text", ID `argocd-token`으로 넣는다. 세션 토큰은 만료되므로 오래 쓸 때는 API 키 권한이 있는 계정을 만들어 `argocd account generate-token`으로 바꾼다.

### 6-2. Nexus (선택)

```sh
docker compose -f deploy/compose/ci.yml --profile nexus up -d
```

http://localhost:8091 → Cargo proxy 저장소 `cargo-proxy`(원격 `https://index.crates.io/`) 생성 → Jenkins 빌드 파라미터 `USE_NEXUS=true`.

### 6-3. Argo CD

```sh
kubectl create namespace argocd
kubectl apply -n argocd --server-side -f https://raw.githubusercontent.com/argoproj/argo-cd/v3.6.4/manifests/install.yaml
kubectl -n argocd rollout status deploy/argocd-server
kubectl apply -n argocd -f deploy/argocd/application.yaml
kubectl -n argocd get applications
```

기대 결과: `blueprint`가 `Synced`. Secret은 Git에 없으므로 4-3의 `scripts/k8s/deploy.sh`로 먼저 만들어 둔다. Application의 기본 태그는 `latest`라 Jenkins가 커밋 태그를 넣기 전까지 새 pod는 이미지를 받지 못한다. Jenkins Deploy가 돈 뒤 pod 이미지가 `localhost:5000/mbr-<서비스>:<커밋>`으로 바뀐다. Gateway가 주소를 받기 전(4-4의 `minikube tunnel` 전)에는 health가 Gateway 때문에 `Progressing`으로 남는다.

---

## 7. 문제 해결

| 증상 | 원인 | 해결 |
|---|---|---|
| 시작하자마자 `APP_PROFILE is not set; use one of: local, k8s, fly` | 프로필 기본값이 없다(의도) | `cargo run`은 자동. 그 외에는 `APP_PROFILE=local` 지정 |
| 시작 시 `invalid configuration` 오류 | 비밀값 환경변수 누락(예: `APP__DATABASE__URL`) | `.env.sample`의 키를 확인해 export |
| `connection refused ... 5432` | DB 컨테이너 꺼짐 | 3-1 다시 실행 |
| 로그인 `401` | 비밀번호 틀림 | 가입한 이메일·비밀번호 확인 |
| 토큰이 있는데 `401` `Jwt verification fails` | Envoy가 받아 둔 공개키와 user의 키가 다름(키를 새로 만들고 user를 재시작) | Envoy 재시작 `docker compose -f deploy/compose/dev.yml restart envoy`, 또는 5분(JWKS 캐시) 대기 |
| edge 경유 `503` | Envoy가 user·board에 못 붙음 | 서비스가 떠 있는지, Docker Desktop이면 `host.docker.internal` 동작 확인 |
| 글쓰기 `503` | board가 user gRPC(50051)에 못 붙음 | user가 떠 있는지, `members.user_grpc_url` 확인 |
| 글쓰기 `403` | 탈퇴한 회원의 토큰(아직 만료 전) | 의도된 동작(board가 user에 회원 여부를 묻는다) |
| 알림이 안 쌓임 | Redis 미연결 또는 소비자 미시작 | user 로그에 `event consumer started`가 있는지 확인 |
| fly `Could not find App` | 앱 이름 충돌 또는 오타 | `FLY_APP_PREFIX` 변경 |
| fly 배포 후 edge `502` | user가 기동 실패 | `fly logs -a mbr-user`에서 DB, Redis 오류 확인 |
| fly에서 몇 분 뒤 edge `504` | 카드 없는 체험 계정이 머신을 5분마다 멈추고, user는 자동 시작이 꺼져 있다 | 5-5의 시작 명령으로 user, board를 다시 켠다. 계속 켜 두려면 카드 등록(5-0) |
| Flyway `checksum mismatch` | 이미 적용된 V 파일을 수정함 | 수정을 되돌리고 새 `V<n>__*.sql` 추가 |
| Docker Hub `429 Too Many Requests` | 익명 pull 한도 | `docker login` 후 다시 시도 |

[^12fconfig]: The Twelve-Factor App, III. Config: https://12factor.net/config
