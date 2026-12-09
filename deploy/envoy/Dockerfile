# Edge proxy image for fly.io. scripts/fly/deploy.sh renders envoy.yaml from
# envoy.yaml.tmpl into the build context first.
FROM envoyproxy/envoy:distroless-v1.40.2
COPY envoy.yaml /etc/envoy/envoy.yaml
# One worker thread: a shared-cpu-1x machine has one vCPU.
CMD ["-c", "/etc/envoy/envoy.yaml", "--concurrency", "1"]
