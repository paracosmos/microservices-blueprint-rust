# 로컬 Kubernetes(minikube) 배포 런북

Helm 차트 `deploy/helm/blueprint` 하나가 gateway, auth, user, board를 모두 배포한다. 서비스 목록은 `values.yaml`의 `services:` 맵이고, 키가 곧 Kubernetes Service 이름이다. 기본 설정의 upstream 주소(`http://user:8082` 등)가 이 이름을 쓴다.

fly와 달리 gateway와 auth는 별도 Deployment다(모범 구성). fly의 통합은 비용 타협이다.

## 차트 구성

| 템플릿 | 내용 |
|---|---|
| `services.yaml` | 서비스마다 Deployment + Service. 프로브 `/health/live`, `/health/ready`. 비루트(65532), 읽기 전용 루트 파일시스템, capabilities 제거 |
| `migrations.yaml` | Helm `pre-install,pre-upgrade` 훅 Job. Flyway 이미지가 ConfigMap `<서비스>-migrations`의 SQL을 적용 |
| `ingress.yaml` | `public: true`인 서비스(gateway)만 `blueprint.local`로 노출 |

시크릿은 values에 넣지 않는다. 각 서비스는 기존 Secret(`<서비스>-secrets`)을 `envFrom`으로 읽는다. AWS로 옮길 때는 External Secrets Operator가 Secrets Manager 값으로 같은 이름의 Secret을 만들면 차트는 그대로 쓴다.

## 사전 준비

```sh
brew install helm            # minikube, kubectl, docker는 이미 있다고 가정
minikube addons enable registry
minikube addons enable ingress
kubectl port-forward -n kube-system svc/registry 5000:80   # 별도 터미널
cp .env.k8s.sample .env.k8s  # DB, Redis URL 채우기
```

DB와 Redis는 호스트에서 돌리는 것을 `host.minikube.internal`로 쓰거나, fly와 같은 Supabase, Redis Cloud를 써도 된다.

## 배포

```sh
scripts/k8s/deploy.sh          # 이미지 빌드/푸시 -> Secret, ConfigMap -> helm upgrade --install
minikube tunnel                # 별도 터미널, Ingress 노출
echo "127.0.0.1 blueprint.local" | sudo tee -a /etc/hosts
curl http://blueprint.local/health/ready
```

이미지 태그는 현재 커밋 해시다. Apple Silicon에서는 arm64 이미지가 만들어지고 minikube도 arm64라 그대로 돈다.

## 학습 과제

- 로그 수집: 지금은 stdout. Vector나 Fluent Bit DaemonSet으로 OpenSearch에 보내는 구성이 K8s 모범이다([observability.md](observability.md)).
- Argo CD: 이 차트를 Application의 source로 지정하면 Git 커밋이 곧 배포가 된다(Jenkins는 이미지 빌드와 태그 갱신 담당).
