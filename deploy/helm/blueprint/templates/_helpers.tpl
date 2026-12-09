{{- define "blueprint.labels" -}}
app.kubernetes.io/part-of: {{ .root.Chart.Name }}
app.kubernetes.io/managed-by: {{ .root.Release.Service }}
app.kubernetes.io/instance: {{ .root.Release.Name }}
helm.sh/chart: {{ printf "%s-%s" .root.Chart.Name .root.Chart.Version }}
{{ include "blueprint.selector" . }}
{{- end }}

{{- define "blueprint.selector" -}}
app.kubernetes.io/name: {{ .name }}
{{- end }}

{{- define "blueprint.image" -}}
{{- $img := .root.Values.image -}}
{{- if $img.registry -}}
{{ printf "%s/%s:%s" $img.registry .svc.image (.svc.tag | default $img.tag) }}
{{- else -}}
{{ printf "%s:%s" .svc.image (.svc.tag | default $img.tag) }}
{{- end -}}
{{- end }}
