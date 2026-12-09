# PoC: Flycast 경유 gRPC 확인

상태: 2026-12-09 fly 배포로 확인됨(Flycast gRPC 통과). 그 뒤 auth가 user에 합쳐져([decisions.md](../decisions.md) D3), 지금 gRPC 호출은 board → user다. 아래 절차의 auth는 board로 읽는다.

## 확인할 것

1. Flycast 주소(`<app>.flycast`)로 user의 gRPC(HTTP/2 평문, h2c)가 통과하는가.
2. user Machine이 멈춘 상태에서 gRPC 요청 하나로 auto-start 되는가.
3. user가 REST(8082)와 gRPC(50051) 두 포트를 `[[services]]` 두 블록으로 동시에 열 수 있는가.

이 셋이 되면 auth→user gRPC를 Flycast로 부르고, `.internal`은 쓰지 않는다. 안 되면 대안(아래)으로 간다.

## 근거

- Flycast는 Fly Proxy를 거치므로 auto-start가 동작하고, 앱은 `fly.toml`에 `[http_service]` 또는 `[[services]]`가 있어야 하며, `force_https`는 쓰지 않는다. 바인딩은 `0.0.0.0`이어야 하고 `fly-local-6pn`은 안 된다([Flycast 문서](https://docs.fly.io/networking/flycast)).
- `h2_backend`는 앱이 h2c(prior knowledge)를 지원한다는 표시다([fly.toml 레퍼런스](https://docs.fly.io/reference/configuration)).
- 두 포트를 `[[services]]` 두 블록으로 나누고 gRPC 쪽에 `handlers = ["http"]` + `h2_backend = true`를 줘서 됐다는 사용자 보고가 있다. 공식 보장은 아니다([Fly 커뮤니티](https://community.fly.io/t/flycast-grpc-connection-doesnt-work/22740)).
- 코드 쪽 준비: user의 fly 프로필은 `[::]`에 바인딩한다. 리눅스 기본값(`net.ipv6.bindv6only=0`)에서 `[::]`는 IPv4도 받으므로 Flycast(`0.0.0.0` 요구)와 `.internal`(IPv6)을 모두 받는다(리눅스 기본값에 기댄 판단, PoC에서 확인). gRPC 서버에는 표준 헬스 서비스 `grpc.health.v1.Health`가 이미 들어 있다.

## 선행 조건

- flyctl 설치와 로그인(`fly auth login`). 머신 3대(Free 플랜 한도) 안에서 하도록 user만 먼저 올린다. 비용과 체험 제약은 [deploy-fly.md](../deploy-fly.md#비용과-체험-제약).
- user 이미지: Dockerfile은 다음 단계에서 만든다. PoC만 먼저 하려면 `fly deploy --local-only`(로컬 Docker로 amd64 빌드, Apple Silicon에서는 에뮬레이션이라 느림)로 대신한다.
- `APP__DATABASE__URL` 시크릿. PoC 단계의 user는 DB에 접속하지 않지만 설정 검증 때문에 값이 있어야 기동한다. 아무 문자열이나 넣어도 된다.

## 절차

앱 이름은 예시다(`mbr-user`). 본인 것으로 바꾼다.

```sh
fly apps create mbr-user
fly secrets set -a mbr-user APP__DATABASE__URL=postgres://placeholder
fly ips allocate-v6 --private -a mbr-user     # Flycast 주소 할당
fly ips list -a mbr-user                      # 공개 IP가 없는지 확인. 있으면 fly ips release
```

PoC용 `fly.toml`(실제 `deploy/fly/user.toml`은 PoC 결과를 반영해 따로 만든다):

```toml
app = "mbr-user"
primary_region = "nrt"

[env]
APP_PROFILE = "fly"

# gRPC (auth -> user). Flycast 전용, 공개 IP 없음.
[[services]]
  internal_port = 50051
  protocol = "tcp"
  auto_stop_machines = "stop"
  auto_start_machines = true
  min_machines_running = 0   # PoC에서 auto-start를 보려고 0. 실제 user는 1(계획서 결정)

  [[services.ports]]
    port = 50051
    handlers = ["http"]
    [services.ports.http_options]
      h2_backend = true

# REST (gateway -> user)
[[services]]
  internal_port = 8082
  protocol = "tcp"
  auto_stop_machines = "stop"
  auto_start_machines = true
  min_machines_running = 0

  [[services.ports]]
    port = 80
    handlers = ["http"]
```

배포 후 같은 조직 사설망 안에서 호출한다. Machine 한 대를 잠깐 띄워 grpcurl을 실행하고 끝나면 지운다(`--rm`). 이 명령의 세부 플래그는 실행 때 `fly machine run --help`로 확인한다(미검증).

```sh
fly deploy -a mbr-user --local-only
fly machine stop -a mbr-user <machine-id>     # 멈춘 상태에서 시작

fly machine run fullstorydev/grpcurl:latest -a mbr-user --rm -- \
  -plaintext mbr-user.flycast:50051 grpc.health.v1.Health/Check
```

## 판정

| 관찰 | 의미 |
| --- | --- |
| `"status": "SERVING"` 응답, `fly machine list`에서 user가 started로 바뀜 | 1, 2 통과 |
| 같은 방법으로 `curl http://mbr-user.flycast/health/live`가 `ok` | 3 통과 |
| 연결 거부, 또는 HTTP/1.1 응답 | `h2_backend`나 바인딩 문제. user 로그(`fly logs`)로 확인 |

## 실패 시 대안

1. `handlers = []`(순수 TCP 통과)로 바꿔 본다. TLS·HTTP 처리 없이 바이트만 넘기므로 h2c가 그대로 간다(추측).
2. user를 `min_machines_running = 1` 상시 기동으로 두고 `.internal`로 부른다. 계획서 결정상 user는 원래 상시 기동이라 비용 차이가 없다. 단 멈춘 Machine은 `.internal` DNS에서 빠진다.
3. auth→user를 REST로 되돌린다(gRPC 학습 목표 포기, 최후 수단).

## 정리

```sh
fly apps destroy mbr-user
```
