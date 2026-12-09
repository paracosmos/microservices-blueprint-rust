# fly.io 배포 런북

## 구성

| 앱 | 공개 여부 | 내용 | 머신 정책 |
|---|---|---|---|
| `mbr-edge` | 공개 (`https://mbr-edge.fly.dev`) | Envoy: 라우팅, JWT 검증, `x-user-id` 주입, CORS (`deploy/envoy`) | 유휴 시 정지, 요청 시 시작 |
| `mbr-user` | 사설 (Flycast `mbr-user.flycast`) | REST :80(로그인, 토큰, JWKS 포함), gRPC :50051, Redis Streams 소비자 | 상시 1대 (소비자 유지) |
| `mbr-board` | 사설 (Flycast `mbr-board.flycast`) | REST :80, outbox relay, user에 gRPC로 회원 확인 | 유휴 시 정지 |

- 리전: `nrt`(도쿄). fly에는 서울 리전이 없다.
- 머신: 앱마다 `shared-cpu-1x` 256MB 1대(`--ha=false`). 합계 3대.
- 이미지: user, board는 `deploy/docker/Dockerfile` 하나를 `PACKAGE`/`BIN` 빌드 인자로 공유. edge는 `deploy/envoy/Dockerfile`(Envoy 공식 distroless 이미지 + 렌더링한 설정). `fly deploy`는 fly 원격 빌더(amd64)에서 빌드하므로 로컬 Docker가 없어도 된다.
- 구성은 로컬, K8s와 같다(Envoy + user + board). 설계 이유는 [decisions.md](decisions.md) D1.
- 타협(비용): edge가 1대라 단일 장애점이다. K8s는 Envoy Gateway가 복제본을 둘 수 있다.

## 사전 준비

1. `brew install flyctl` 후 `fly auth login`
2. Supabase 프로젝트 2개(user, board), 리전 도쿄. Session pooler(5432) 연결 문자열.
3. Redis Cloud 무료 DB(도쿄 권장). 연결 URL.
4. 선택: Bonsai(로그), Grafana Cloud(트레이스), Sentry(에러).
5. `.env.fly.sample`을 `.env.fly`로 복사해 채운다. `.env.fly`는 커밋되지 않는다.

## 배포

```sh
scripts/fly/deploy.sh          # 마이그레이션 -> 시크릿 -> user, board, edge 순서로 배포
scripts/fly/deploy.sh edge     # 한 앱만
```

스크립트가 하는 일:

1. 앱이 없으면 `fly apps create`
2. `scripts/db/migrate.sh`로 Flyway 마이그레이션(로컬 `flyway` CLI, 없으면 `flyway/flyway` Docker 이미지)
3. `fly secrets import --stage`로 시크릿 등록(다음 배포 때 반영)
4. user, board는 `--no-public-ips --flycast`로 사설 주소만 받는다
5. user의 JWT 서명 키는 `scripts/gen-jwt-keys.sh`가 `.keys/`에 만들고 재사용한다. 공개키는 user가 JWKS로 내놓으므로 edge에는 비밀값이 없다
6. edge는 `scripts/envoy/render.sh`로 Envoy 설정을 만든다. upstream은 `<접두사>-user.flycast`, `<접두사>-board.flycast`이고 CORS는 `CORS_ALLOWED_ORIGINS`다. 그 설정을 이미지에 넣어 배포한다

앱 이름이 이미 쓰이고 있으면 `.env.fly`의 `FLY_APP_PREFIX`를 바꾼다. edge 설정과 board의 user gRPC 주소는 접두사에 맞춰 만들어진다.

## 확인

```sh
EDGE=https://mbr-edge.fly.dev
curl -s $EDGE/health/ready
curl -s -X POST $EDGE/api/v1/users -H 'content-type: application/json' \
  -d '{"email":"a@example.com","password":"Passw0rd!long","nickname":"alice"}'
curl -s -X POST $EDGE/api/v1/auth/signin -H 'content-type: application/json' \
  -d '{"email":"a@example.com","password":"Passw0rd!long"}'
fly logs -a mbr-edge
```

gRPC가 Flycast를 지나는지(board -> user)는 글쓰기 응답(201)으로 확인된다. 상세 점검은 [poc/flycast-grpc.md](poc/flycast-grpc.md).

## 알려진 제약

- Redis Cloud 무료 플랜은 TLS가 없어 `redis://`로 인터넷을 지난다(타협). 유료 플랜이나 ElastiCache로 옮기면 `rediss://`만 바꾸면 된다.
- Supabase 연결은 `sslmode=require`(암호화, 인증서 미검증). `verify-full`은 Supabase CA 인증서가 필요하다.
- board는 첫 요청에 콜드 스타트 지연이 있다.
- 마이그레이션 스크립트는 비밀번호에 URL 특수문자가 없다고 가정한다(퍼센트 디코딩 안 함).
