# Runbook: 처음부터 fly.io 배포까지

이 문서는 처음 보는 사람도 위에서 아래로 명령을 하나씩 실행하며 따라 할 수 있게 썼다. 각 단계는 같은 형식이다.

- **실행**: 터미널에 붙여 넣을 명령
- **확인**: 성공했는지 보는 명령과 기대 결과
- **안 되면**: 자주 나는 오류와 해결

명령은 macOS(Apple Silicon) 기준이다. Linux는 `brew` 대신 배포판 패키지 관리자를 쓰면 된다. 모든 명령은 저장소 루트(`microservices-blueprint-rust/`)에서 실행한다.

## 목차

1. [도구 설치](#1-도구-설치)
2. [빌드와 테스트](#2-빌드와-테스트)
3. [로컬 실행 (내 컴퓨터)](#3-로컬-실행-내-컴퓨터)
4. [로컬 Kubernetes (minikube + Helm)](#4-로컬-kubernetes-minikube--helm)
5. [fly.io 배포](#5-flyio-배포)
6. [로컬 CI/CD (Jenkins, Argo CD)](#6-로컬-cicd-jenkins-argo-cd)
7. [문제 해결](#7-문제-해결)

포트 표 (자주 본다):

| 서비스 | HTTP | gRPC |
|---|---|---|
| gateway (fly에서는 edge) | 8080 | |
| auth | 8081 | |
| user | 8082 | 50051 |
| board | 8083 | |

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
fly auth login          # 브라우저가 열린다. 가입 시 카드 등록이 필요하다(종량제)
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

**확인**: 마지막 줄들이 `test result: ok.`이고 `FAILED`가 없으면 된다. 테스트는 메모리 SQLite를 쓰므로 DB나 Redis가 없어도 돈다.

Redis Streams 어댑터 테스트는 실제 Redis가 있을 때만 돈다(CI는 항상 돈다).

```sh
docker compose -f deploy/compose/dev.yml up -d --wait redis
TEST_REDIS_URL=redis://localhost:6379 cargo test -p blueprint-messaging
```

**안 되면**: `linker 'cc' not found` → `xcode-select --install`.

---

## 3. 로컬 실행 (내 컴퓨터)

서비스 4개를 각각 터미널 하나씩 띄운다. DB와 Redis는 Docker로 띄운다.

### 3-1. PostgreSQL, Redis 띄우기

**실행**

```sh
docker compose -f deploy/compose/dev.yml up -d --wait
```

**확인**

```sh
docker compose -f deploy/compose/dev.yml ps
```

기대 결과: `postgres`, `redis` 둘 다 `healthy`.

DB는 서비스마다 따로 있다(`user`, `board`). 계정과 비밀번호는 `deploy/compose/initdb/01-databases.sql`에 있는 로컬 전용 값이다.

### 3-2. 스키마 만들기 (Flyway)

**실행**

```sh
docker compose -f deploy/compose/dev.yml --profile migrate run --rm migrate-user
docker compose -f deploy/compose/dev.yml --profile migrate run --rm migrate-board
```

**확인**: 각각 `Successfully applied 1 migration` 또는 `Schema "public" is up to date`.

마이그레이션 SQL은 `migrations/<서비스>/postgresql/V1__init.sql`이다. 스키마를 바꿀 때는 기존 파일을 고치지 말고 `V2__설명.sql`을 새로 만든다.

### 3-3. JWT 키 만들기

auth는 개인키로 토큰에 서명하고 gateway는 공개키로 검증한다.

**실행**

```sh
eval "$(scripts/gen-jwt-keys.sh)"
```

**확인**

```sh
echo "${APP__GATEWAY__JWT__PUBLIC_KEY_PEM%%\\n*}"
```

기대 결과: `-----BEGIN PUBLIC KEY-----`. 키 파일은 `.keys/`에 생기고 git에 올라가지 않는다. 새 터미널을 열 때마다 `eval` 줄을 다시 실행한다.

### 3-4. 서비스 실행 (터미널 4개)

각 터미널에서 저장소 루트로 이동한 뒤 실행한다. `APP_PROFILE=local`은 `.cargo/config.toml`이 넣어 준다.

```sh
# 터미널 1
cargo run -p user-app
# 터미널 2
cargo run -p board-app
# 터미널 3 (3-3의 eval 먼저)
eval "$(scripts/gen-jwt-keys.sh)"; cargo run -p auth
# 터미널 4 (3-3의 eval 먼저)
eval "$(scripts/gen-jwt-keys.sh)"; cargo run -p gateway
```

**확인** (다섯 번째 터미널)

```sh
for p in 8080 8081 8082 8083; do curl -s localhost:$p/health/ready; echo " <- $p"; done
```

기대 결과: `ok <- 8080`부터 `ok <- 8083`까지 4줄.

### 3-5. 기능 확인 (gateway 경유)

아래 명령은 앞에서 나온 값을 변수에 담아 다음 명령에 넘긴다. `jq`가 없으면 `brew install jq`.

```sh
GW=http://localhost:8080
JSON='content-type: application/json'

# 1) 회원가입: 새 회원 id가 나온다
curl -s -X POST $GW/api/v1/users -H "$JSON" \
  -d '{"email":"alice@example.com","password":"Passw0rd!long","nickname":"alice"}'

# 2) 로그인: accessToken이 나온다 (auth -> user gRPC 호출)
TOKEN=$(curl -s -X POST $GW/api/v1/auth/signin -H "$JSON" \
  -d '{"email":"alice@example.com","password":"Passw0rd!long"}' | jq -r .accessToken)
echo "${TOKEN:0:20}..."

# 3) 내 정보
curl -s $GW/api/v1/users/me -H "authorization: Bearer $TOKEN"

# 4) 글쓰기와 목록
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

기대 결과: `401`. gateway가 외부에서 온 `x-user-id`를 지운다.

### 3-6. 정리

```sh
# 각 서비스 터미널에서 Ctrl+C (graceful shutdown 로그가 나온다)
docker compose -f deploy/compose/dev.yml down        # 데이터 유지
docker compose -f deploy/compose/dev.yml down -v     # 데이터까지 삭제
```

---

## 4. 로컬 Kubernetes (minikube + Helm)

상세 설명은 [deploy-k8s.md](deploy-k8s.md). 여기서는 명령 순서만 따라간다.

### 4-1. 클러스터 준비

```sh
minikube start --cni=calico
minikube addons enable registry
minikube addons enable ingress
kubectl get nodes
kubectl -n kube-system get pods -l k8s-app=calico-node
```

기대 결과: `minikube   Ready`, `calico-node-xxxxx   1/1 Running`.

이미 Calico 없이 만든 클러스터가 있으면 `minikube delete` 후 다시 시작한다. CNI는 만든 뒤에 바꿀 수 없다. Calico가 없으면 NetworkPolicy가 만들어져도 아무것도 막지 않는다.

레지스트리를 로컬 5000 포트로 연결한다(별도 터미널에서 계속 켜 둔다).

```sh
kubectl port-forward -n kube-system svc/registry 5000:80
```

확인: `curl -s localhost:5000/v2/_catalog` → `{"repositories":[]}`.

### 4-2. 값 파일

```sh
cp .env.k8s.sample .env.k8s
```

기본값은 3절의 compose DB와 Redis를 `host.minikube.internal`로 가리킨다(계정도 compose와 같다). 3-1이 켜져 있어야 한다.

### 4-3. 배포

```sh
scripts/k8s/deploy.sh
```

이미지 4개 빌드 → 레지스트리 push → Secret, ConfigMap 생성 → `helm upgrade --install` 순서로 진행된다. 처음에는 빌드에 수 분 걸린다.

**확인**

```sh
kubectl -n blueprint get pods
helm -n blueprint list
```

기대 결과: pod 8개(서비스마다 2개)가 `Running`, `READY 1/1`. 마이그레이션 Job은 성공 후 지워진다.

보안 설정도 확인한다.

```sh
kubectl get ns blueprint --show-labels            # pod-security.kubernetes.io/enforce=restricted
kubectl -n blueprint get networkpolicy,pdb
```

기대 결과: NetworkPolicy 6개(`blueprint-default-deny`, `blueprint-egress`, 서비스별 `*-ingress` 4개), PDB 4개.

NetworkPolicy가 실제로 막는지 본다. 같은 네임스페이스에 임시 pod를 띄워 user를 직접 부르면 실패해야 한다(user는 gateway에서 오는 요청만 받는다).

```sh
kubectl -n blueprint run np-test --rm -i --restart=Never --image=curlimages/curl \
  --overrides='{"spec":{"securityContext":{"runAsNonRoot":true,"runAsUser":100,"seccompProfile":{"type":"RuntimeDefault"}},"containers":[{"name":"np-test","image":"curlimages/curl","args":["-sS","-m","5","http://user:8082/health/live"],"securityContext":{"allowPrivilegeEscalation":false,"capabilities":{"drop":["ALL"]}}}]}}'
```

기대 결과: `Connection timed out` 같은 오류(차단됨). `--overrides`가 긴 이유는 `restricted` 네임스페이스라 임시 pod도 규칙을 지켜야 해서다.

### 4-4. 접속

```sh
minikube tunnel                                   # 별도 터미널, 비밀번호를 물을 수 있다
echo "127.0.0.1 blueprint.local" | sudo tee -a /etc/hosts
curl -s http://blueprint.local/health/ready       # ok
```

이후 3-5의 명령에서 `GW=http://blueprint.local`로 바꿔 실행하면 같은 기능을 확인할 수 있다.

### 4-5. 정리

```sh
helm -n blueprint uninstall blueprint
minikube stop
```

---

## 5. fly.io 배포

상세 설명은 [deploy-fly.md](deploy-fly.md).

### 5-1. 외부 서비스 가입 (무료 플랜)

| 서비스 | 할 일 | `.env.fly` 키 |
|---|---|---|
| Supabase | 프로젝트 2개(user, board). Connect > Session pooler(5432) 문자열 복사 | `USER_DATABASE_URL`, `BOARD_DATABASE_URL` |
| Redis Cloud | 무료 DB 1개. Connect > redis-cli의 `redis://...` 부분 | `REDIS_URL` |
| Bonsai (선택) | OpenSearch 클러스터. 자격 증명 포함 URL | `OPENSEARCH_URL` |
| Grafana Cloud (선택) | OTLP endpoint와 Authorization 헤더 | `OTLP_ENDPOINT`, `OTLP_AUTHORIZATION` |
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

순서: 앱 생성 → 마이그레이션 → 시크릿 등록 → user, board(사설) → edge(공개). 이미지는 fly 원격 빌더가 만든다. 마지막 줄에 `edge: https://<접두사>-edge.fly.dev`가 나온다.

앱 이름 `mbr-*`가 이미 쓰이고 있으면 `.env.fly`의 `FLY_APP_PREFIX`를 바꾸고 다시 실행한다.

**확인**

```sh
fly status -a mbr-user      # machine 1개 started
fly ips list -a mbr-user    # private (Flycast) 주소만 있어야 한다
fly status -a mbr-edge
curl -s https://mbr-edge.fly.dev/health/ready     # ok
```

그다음 3-5의 명령을 `GW=https://mbr-edge.fly.dev`로 실행한다. 로그인이 되면 edge → user gRPC가 Flycast를 통과한 것이다.

### 5-4. 로그와 재배포

```sh
fly logs -a mbr-edge                 # 실시간 로그 (Ctrl+C로 종료)
scripts/fly/deploy.sh edge           # 한 앱만 다시 배포
fly secrets list -a mbr-user         # 등록된 시크릿 이름(값은 안 보인다)
```

### 5-5. 비용 멈추기

```sh
fly scale count 0 -a mbr-user -y     # 머신 정지
fly apps destroy mbr-edge -y         # 앱 삭제(되돌릴 수 없다)
```

---

## 6. 로컬 CI/CD (Jenkins, Argo CD)

흐름: `git push` → Jenkins(검증, 이미지 빌드·push) → Argo CD(Helm 차트를 클러스터와 동기화).

### 6-1. Jenkins

```sh
docker compose -f deploy/compose/ci.yml up -d --build
docker compose -f deploy/compose/ci.yml exec jenkins cat /var/jenkins_home/secrets/initialAdminPassword
```

http://localhost:8090 접속 → 위 비밀번호 입력 → 추천 플러그인 설치 → 새 Pipeline 작업에서 "Pipeline script from SCM", 저장소 URL, Script Path `deploy/jenkins/Jenkinsfile`.

Docker Desktop의 데몬은 맥의 `localhost:5000`을 볼 수 없다. Settings > Docker Engine의 `insecure-registries`에 `host.docker.internal:5000`을 추가하고 4-1의 port-forward를 `--address 0.0.0.0`으로 띄운다.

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

기대 결과: `blueprint`가 `Synced`, `Healthy`. Secret은 Git에 없으므로 4-3의 `scripts/k8s/deploy.sh`로 먼저 만들어 둔다.

---

## 7. 문제 해결

| 증상 | 원인 | 해결 |
|---|---|---|
| 시작하자마자 `APP_PROFILE is not set; use one of: local, k8s, fly` | 프로필 기본값이 없다(의도) | `cargo run`은 자동. 그 외에는 `APP_PROFILE=local` 지정 |
| 시작 시 `invalid configuration` 오류 | 비밀값 환경변수 누락(예: `APP__DATABASE__URL`) | `.env.sample`의 키를 확인해 export |
| `connection refused ... 5432` | DB 컨테이너 꺼짐 | 3-1 다시 실행 |
| 로그인 `401` | 비밀번호 틀림, 또는 auth와 gateway 키 쌍 불일치 | 두 터미널 모두 같은 `.keys/`에서 `eval` |
| 로그인 `502`/`503` | auth가 user gRPC(50051)에 못 붙음 | user가 떠 있는지, `auth.user_grpc_url` 확인 |
| 알림이 안 쌓임 | Redis 미연결 또는 소비자 미시작 | user 로그에 `event consumer started`가 있는지 확인 |
| fly `Could not find App` | 앱 이름 충돌 또는 오타 | `FLY_APP_PREFIX` 변경 |
| fly 배포 후 edge `502` | user가 기동 실패 | `fly logs -a mbr-user`에서 DB, Redis 오류 확인 |
| Flyway `checksum mismatch` | 이미 적용된 V 파일을 수정함 | 수정을 되돌리고 새 `V<n>__*.sql` 추가 |
| Docker Hub `429 Too Many Requests` | 익명 pull 한도 | `docker login` 후 다시 시도 |
