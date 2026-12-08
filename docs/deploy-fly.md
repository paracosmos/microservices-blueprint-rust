# fly.io 배포 런북

## 구성

| 앱 | 공개 여부 | 내용 | 머신 정책 |
|---|---|---|---|
| `mbr-edge` | 공개 (`https://mbr-edge.fly.dev`) | gateway + auth (`services/edge-fly`) | 유휴 시 정지, 요청 시 시작 |
| `mbr-user` | 사설 (Flycast `mbr-user.flycast`) | REST :80, gRPC :50051, Redis Streams 소비자 | 상시 1대 (소비자 유지) |
| `mbr-board` | 사설 (Flycast `mbr-board.flycast`) | REST :80, outbox relay | 유휴 시 정지 |

- 리전: `nrt`(도쿄). fly에는 서울 리전이 없다.
- 머신: 앱마다 `shared-cpu-1x` 256MB 1대(`--ha=false`). 합계 3대.
- 이미지: `deploy/docker/Dockerfile` 하나를 `PACKAGE`/`BIN` 빌드 인자로 공유. `fly deploy`는 fly 원격 빌더(amd64)에서 빌드하므로 로컬 Docker가 없어도 된다.
- 타협(비용): gateway와 auth를 한 프로세스로 합쳤다. K8s에서는 별도 Deployment다.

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
5. edge의 JWT 키는 `scripts/gen-jwt-keys.sh`가 `.keys/`에 만들고 재사용한다

앱 이름이 이미 쓰이고 있으면 `.env.fly`의 `FLY_APP_PREFIX`를 바꾼다. edge의 upstream 주소는 접두사에 맞춰 시크릿으로 덮어쓴다.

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

gRPC가 Flycast를 지나는지(auth -> user)는 로그인 응답으로 확인된다. 상세 점검은 [poc/flycast-grpc.md](poc/flycast-grpc.md).

## 알려진 제약

- Redis Cloud 무료 플랜은 TLS가 없어 `redis://`로 인터넷을 지난다(타협). 유료 플랜이나 ElastiCache로 옮기면 `rediss://`만 바꾸면 된다.
- Supabase 연결은 `sslmode=require`(암호화, 인증서 미검증). `verify-full`은 Supabase CA 인증서가 필요하다.
- board는 첫 요청에 콜드 스타트 지연이 있다.
- 마이그레이션 스크립트는 비밀번호에 URL 특수문자가 없다고 가정한다(퍼센트 디코딩 안 함).
