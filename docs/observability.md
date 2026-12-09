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

스팬 안에서 남긴 로그에는 그 스팬의 `trace_id`, `span_id`가 붙는다. Grafana에서 트레이스를 열면 같은 `trace_id`의 로그로 바로 이동할 수 있다(D11).

- HTTP 요청 스팬은 들어온 W3C `traceparent`를 부모로 삼고, `trace_id`·`span_id`를 stdout JSON 필드로도 남긴다[^w3c].
- board → user gRPC 호출은 호출 측이 `traceparent`를 메타데이터에 넣고, user의 gRPC 서버가 그것을 부모로 삼는다. 그래서 board와 user의 스팬이 한 트레이스가 된다.
- Envoy는 `traceparent`를 그대로 전달한다. Envoy 자체 스팬은 내보내지 않는다.
- 전송 라이브러리(hyper, reqwest, h2, rustls, opentelemetry)의 로그는 OTLP·OpenSearch로 보내지 않는다. 로그 전송이 다시 로그를 만드는 순환을 막기 위해서다.

### 모범 구성: stdout + 플랫폼 수집기

앱은 stdout에 JSON 한 줄씩 쓰고, 어디로 보낼지는 플랫폼이 정한다. 앱이 로그 백엔드 주소를 몰라도 되고, 백엔드가 느려져도 요청 처리가 영향을 받지 않는다([The Twelve-Factor App: Logs](https://12factor.net/logs), [Kubernetes Logging Architecture](https://kubernetes.io/docs/concepts/cluster-administration/logging/)).

- 로컬 K8s(minikube): Grafana Alloy, Fluent Bit, OpenTelemetry Collector 중 하나를 DaemonSet으로 띄워 노드의 컨테이너 로그를 읽고 보낸다. 학습 과제로 남긴다(아래). 차트 기본값은 `stdout`이다.
- AWS: EKS는 Fluent Bit 또는 ADOT Collector, ECS는 awslogs 드라이버.

### 타협 구성: 앱이 직접 OTLP로 전송 (fly.io)

fly.io 구성은 머신 3대(Free 플랜 한도, 비용 절감 선택)이고 머신마다 256MB다. 수집기를 따로 띄우지 않고 앱이 직접 보낸다. `scripts/fly/deploy.sh`는 `.env.fly`에 `OTLP_ENDPOINT`가 있으면 `otlp`를, `OPENSEARCH_URL`이 있으면 `opensearch`를 `stdout`(`fly logs`용)에 더한다. 이것은 비용 때문의 타협이다.

OTLP 로그는 OpenTelemetry SDK의 배치 처리기가 백그라운드에서 모아 보낸다. 종료할 때 남은 로그를 보내고 끝낸다.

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
