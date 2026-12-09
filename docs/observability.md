# 관측성: 로그, 트레이스, 에러 추적

모든 백엔드는 어댑터이고 설정으로 고른다. 코드를 바꾸지 않고 무료 SaaS에서 엔터프라이즈·AWS로 옮길 수 있다. 구현은 `crates/core/src/telemetry/`에 있다.

| 관심사 | 설정 키 | 어댑터 | 무료 기본 | 엔터프라이즈/AWS |
| --- | --- | --- | --- | --- |
| 로그 | `telemetry.log.sink` | `stdout`, `otlp`, `opensearch`(`elasticsearch` 별칭). 쉼표로 여러 개 | Grafana Cloud Logs(Loki, OTLP) | OpenTelemetry Collector, Amazon OpenSearch Service, CloudWatch |
| 트레이스 | `telemetry.otlp` | OTLP/HTTP | Grafana Cloud Traces(Tempo) | OpenTelemetry Collector, AWS Distro for OpenTelemetry |
| 에러 | `telemetry.sentry` | Sentry 프로토콜 | sentry.io 무료 | Sentry 유료, 자체 호스팅 |

자격 증명(OTLP 인증 헤더, OpenSearch URL, Sentry DSN)은 환경변수로만 넣는다. 목록은 `.env.sample`에 있다.

## 로그

### sink 고르기

`telemetry.log.sink`는 쉼표 문자열이나 목록으로 여러 곳을 동시에 고른다. 기본값은 `stdout`이다. 옛 값 `both`는 `stdout,opensearch`와 같다.

| 값 | 보내는 곳 | 필요한 설정 |
| --- | --- | --- |
| `stdout` | 표준 출력에 JSON 한 줄 | 없음 |
| `otlp` | OTLP/HTTP `/v1/logs` (Grafana Cloud Loki 등) | `telemetry.otlp.endpoint` |
| `opensearch` | OpenSearch/Elasticsearch `_bulk` | `telemetry.log.opensearch.url` |

켠 sink에 필요한 설정이 없으면 기동할 때 실패한다.

### 트레이스와 로그 연결

스팬 안에서 남긴 로그에는 그 스팬의 `trace_id`, `span_id`가 붙는다. Grafana에서 트레이스를 열면 같은 `trace_id`의 로그로 바로 이동할 수 있다.

- HTTP 요청 스팬은 들어온 W3C `traceparent`를 부모로 삼고, `trace_id`·`span_id`를 stdout JSON 필드로도 남긴다[^w3c].
- board → user gRPC 호출은 호출 측이 `traceparent`를 메타데이터에 넣고, user의 gRPC 서버가 그것을 부모로 삼는다. 그래서 board와 user의 스팬이 한 트레이스가 된다.
- Envoy는 `traceparent`를 그대로 전달한다. Envoy 자체 스팬은 내보내지 않는다.
- 전송 라이브러리(hyper, reqwest, h2, rustls, opentelemetry)의 로그는 OTLP·OpenSearch로 보내지 않는다. 로그 전송이 다시 로그를 만드는 순환을 막기 위해서다.

### 모범 구성: stdout + 플랫폼 수집기

앱은 stdout에 JSON 한 줄씩 쓰고, 어디로 보낼지는 플랫폼이 정한다. 앱이 로그 백엔드 주소를 몰라도 되고, 백엔드가 느려져도 요청 처리가 영향을 받지 않는다([The Twelve-Factor App: Logs](https://12factor.net/logs), [Kubernetes Logging Architecture](https://kubernetes.io/docs/concepts/cluster-administration/logging/)).

- 로컬 K8s(minikube): Grafana Alloy, Fluent Bit, OpenTelemetry Collector 중 하나를 DaemonSet으로 띄워 노드의 컨테이너 로그를 읽고 보낸다. 학습 과제로 남긴다(아래). 차트 기본값은 `stdout`이다.
- AWS: EKS는 Fluent Bit 또는 ADOT Collector, ECS는 awslogs 드라이버.

### fly.io: Alloy 사이드카 (기본)

fly에는 K8s 노드 같은 공용 자리가 없어 DaemonSet을 둘 수 없다. 그래서 OpenTelemetry의 Agent 방식 중 사이드카 형태를 쓴다[^otelagent]. user, board 머신마다 Grafana Alloy 컨테이너가 같이 뜨고(fly 멀티 컨테이너 Machine[^flymc]), 서비스는 `127.0.0.1:4318`로 OTLP를 보낸다. Alloy가 모아서 재시도하며 Grafana Cloud로 보낸다.

- 스위치는 `.env.fly`의 `FLY_TELEMETRY` 하나다. `sidecar`(기본)는 컨테이너 2개, `direct`는 사이드카 없이 서비스가 Grafana Cloud로 직접 보낸다(No Collector 방식, 개발·소규모용[^otelnocol]). `OTLP_ENDPOINT`가 비어 있으면 둘 다 꺼진다.
- Grafana 자격 증명(`GRAFANA_OTLP_ENDPOINT`, `GRAFANA_OTLP_AUTH`)은 Alloy 컨테이너만 받는다. 멀티 컨테이너 Machine에서는 fly 시크릿이 그것을 이름으로 적은 컨테이너에만 들어가므로, 배포 스크립트가 컨테이너마다 시크릿 목록을 만든다.
- 머신이 새로 뜰 때 Alloy가 OTLP를 받기까지 약 95초 걸린다. 그동안 서비스가 보낸 트레이스와 로그는 버려진다(stdout 로그는 `fly logs`에 남는다). 컨테이너 헬스체크로 서비스 기동을 늦추려 했으나, 헬스체크를 넣으면 머신이 "configuring containers" 단계에서 멈춰 쓰지 않는다(2026-12-09, flyctl 0.5.27). 이것은 타협이다.
- 설정: `deploy/fly/alloy/config.alloy`. 배포 스크립트가 `[experimental] machine_config`로 붙인다.
- fly 멀티 컨테이너 Machine은 fly 문서상 실험 기능이다. 사이드카에서 `direct`로 되돌릴 때는 `fly deploy`만으로는 컨테이너가 빠지지 않는다. 절차는 runbook 5-6.

fly 배포 측정(2026-12-09, 256MB 머신, 쓸 수 있는 메모리 약 210MB, E2E 2회 뒤): user는 Alloy RSS 71MB·남은 메모리 88MB, board는 82MB·106MB, OOM 없음. Alloy가 받은 span·로그와 보낸 수가 같고 전송 실패 0.

### 선택: OpenSearch(Bonsai)

전문 검색(full-text)이나 AWS OpenSearch Service 이전 연습이 필요하면 `opensearch` sink를 켠다.

어댑터 동작:

- 로그는 메모리 채널(기본 10,000줄)에 넣고 즉시 반환한다. 채널이 가득 차면 새 줄을 버리고 개수를 stderr에 남긴다. 로그 때문에 요청이 막히지 않는다.
- 백그라운드 작업이 500줄 또는 2초마다 `_bulk`로 보낸다. 5xx, 429, 네트워크 오류는 최대 3회 재시도한다.
- 종료 신호를 받으면 남은 로그를 보내고 끝낸다(최대 5초).
- 인덱스는 서비스별·UTC 일별: `logs-<service>-YYYY.MM.DD`. 문서마다 `service` 필드가 붙는다.

보존 기간 3일: 인덱스를 날짜별로 나눴으므로 오래된 인덱스를 통째로 지운다.

1. 모범 방식은 클러스터가 지우는 것이다. OpenSearch는 ISM 정책, Elasticsearch는 ILM을 쓴다.
2. 무료 플랜에서 ISM을 쓸 수 있는지는 확인하지 못했다(미확인). 그래서 앱도 기동 시와 하루 한 번 자기 서비스의 만료 인덱스를 지운다(`retention_days`, 기본 3, 오늘 포함). 클러스터에 ISM을 걸었다면 `retention_days: 0`으로 끈다.

OpenSearch ISM 정책 예시(Dev Tools에서 실행):

```json
PUT _plugins/_ism/policies/logs-3d
{
  "policy": {
    "description": "Delete log indices after 3 days",
    "default_state": "hot",
    "states": [
      { "name": "hot", "actions": [], "transitions": [ { "state_name": "delete", "conditions": { "min_index_age": "3d" } } ] },
      { "name": "delete", "actions": [ { "delete": {} } ], "transitions": [] }
    ],
    "ism_template": { "index_patterns": ["logs-*"], "priority": 100 }
  }
}
```

Bonsai는 클러스터 URL을 `https://<user>:<password>@<host>` 형태로 준다. 이 값을 그대로 `APP__TELEMETRY__LOG__OPENSEARCH__URL`에 넣는다. 어댑터는 URL에서 자격 증명을 떼어 Authorization 헤더로 보내므로 로그에 비밀번호가 찍히지 않는다. 무료 플랜의 샤드·문서 한도는 확인하지 못했다(미확인).

### 학습 과제: minikube에서 수집기로 바꾸기

1. 서비스의 `telemetry.log.sink`를 `stdout`(기본값)으로 둔다.
2. Grafana Alloy 또는 Fluent Bit를 DaemonSet으로 설치하고 `/var/log/containers/*.log`를 읽어 Grafana Cloud(또는 OpenSearch)로 보낸다.
3. 앱 직접 전송과 수집기 전송을 비교한다: 앱 재시작 시 유실, 백엔드 장애 시 영향, 설정 위치.

## 트레이스 (OTLP)

`telemetry.otlp.endpoint`가 있으면 켜진다. 경로 `/v1/traces`(로그는 `/v1/logs`)는 자동으로 붙는다. W3C `traceparent` 전파기를 등록하므로 edge(Envoy) → board → user(gRPC) 호출이 한 트레이스로 이어진다(위 "트레이스와 로그 연결").

Grafana Cloud: 같은 엔드포인트와 헤더로 트레이스와 로그가 함께 간다. 스택의 OpenTelemetry 화면에서 엔드포인트와 인스턴스 ID, 토큰을 받는다. 헤더는 `Basic base64(<instance-id>:<token>)`이다.

```sh
APP__TELEMETRY__OTLP__ENDPOINT=https://otlp-gateway-<region>.grafana.net/otlp
APP__TELEMETRY__OTLP__HEADERS__AUTHORIZATION="Basic <base64>"
```

메트릭(Prometheus/OTLP)은 이후 단계에서 같은 방식으로 추가한다.

## 에러 추적 (Sentry)

`telemetry.sentry.dsn`이 있으면 켜진다. error 레벨 이벤트는 Sentry 이슈가 되고, info 이상은 브레드크럼으로 함께 간다. 패닉도 보고된다.

```sh
APP__TELEMETRY__SENTRY__DSN=https://<key>@<org>.ingest.sentry.io/<project>
APP__TELEMETRY__SENTRY__ENVIRONMENT=fly
```

[^w3c]: W3C Trace Context: https://www.w3.org/TR/trace-context/
[^otelagent]: OpenTelemetry, Agent deployment pattern: https://opentelemetry.io/docs/collector/deploy/agent/
[^otelnocol]: OpenTelemetry, No Collector: https://opentelemetry.io/docs/collector/deploy/other/no-collector/
[^flymc]: fly.io, Multi-container Machines: https://docs.fly.io/machines/guides-examples/multi-container-machines
