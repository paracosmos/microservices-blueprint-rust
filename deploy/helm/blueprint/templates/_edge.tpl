{{/* Fails on a key that is not in .allowed, so a typo cannot drop a setting. */}}
{{- define "blueprint.knownKeys" -}}
{{- range $key := keys .entry | sortAlpha }}
{{- if not (has $key $.allowed) }}
{{- fail (printf "%s: unknown key %q (known: %s)" $.at $key (join ", " $.allowed)) }}
{{- end }}
{{- end }}
{{- end }}

{{/*
The edge routes of every enabled service, checked, as JSON:
  jwks     {name, port} of the service that serves the JWKS
  limited  routes with perMinute; each gets its own HTTPRoute
  public   per service, the other routes that work without a token
  members  per service, the other routes
*/}}
{{- define "blueprint.edge" -}}
{{- range $old := list "publicPaths" "rateLimit" }}
{{- if hasKey $.Values.gateway $old }}
{{- fail (printf "gateway.%s moved: declare services.<name>.routes.<route> with public and perMinute" $old) }}
{{- end }}
{{- end }}
{{- $jwks := list }}
{{- $limited := list }}
{{- $public := list }}
{{- $members := list }}
{{- $seen := dict }}
{{- $names := dict "public" "the shared public route" "members" "the shared members route" }}
{{- range $service, $svc := .Values.services }}
{{- if $svc.enabled }}
{{- $backend := dict "name" $service "port" $svc.port }}
{{- if and (or $svc.jwks $svc.routes) (not $svc.public) }}
{{- fail (printf "services.%s: routes and jwks need public: true, or the NetworkPolicy blocks the edge" $service) }}
{{- end }}
{{- if $svc.jwks }}
{{- $jwks = append $jwks $backend }}
{{- end }}
{{- $open := list }}
{{- $closed := list }}
{{- range $name, $route := $svc.routes }}
{{- if not (kindIs "invalid" $route) }}
{{- $at := printf "services.%s.routes.%s" $service $name }}
{{- if not (kindIs "map" $route) }}
{{- fail (printf "%s must be a map with a path" $at) }}
{{- end }}
{{- include "blueprint.knownKeys" (dict "at" $at "entry" $route "allowed" (list "path" "match" "method" "public" "perMinute")) }}
{{- if not (hasPrefix "/" (toString (default "" $route.path))) }}
{{- fail (printf "%s.path must start with /" $at) }}
{{- end }}
{{- $type := default "PathPrefix" $route.match }}
{{- if not (has $type (list "PathPrefix" "Exact")) }}
{{- fail (printf "%s.match must be PathPrefix or Exact" $at) }}
{{- end }}
{{- if and (hasKey $route "method") (not (has $route.method (list "GET" "POST" "PUT" "PATCH" "DELETE"))) }}
{{- fail (printf "%s.method must be GET, POST, PUT, PATCH or DELETE" $at) }}
{{- end }}
{{- if and (hasKey $route "public") (not (kindIs "bool" $route.public)) }}
{{- fail (printf "%s.public must be true or false" $at) }}
{{- end }}
{{- $match := dict "path" (dict "type" $type "value" $route.path) }}
{{- if $route.method }}
{{- $_ := set $match "method" $route.method }}
{{- end }}
{{- $key := toJson $match }}
{{- if hasKey $seen $key }}
{{- fail (printf "%s declares the same match as %s" $at (get $seen $key)) }}
{{- end }}
{{- $_ := set $seen $key $at }}
{{- if hasKey $route "perMinute" }}
{{- $n := $route.perMinute }}
{{- if not (and (or (kindIs "float64" $n) (kindIs "int64" $n) (kindIs "int" $n)) (ge (float64 $n) 1.0) (eq (float64 $n) (floor $n))) }}
{{- fail (printf "%s.perMinute must be a whole number of 1 or more; leave it out for no limit" $at) }}
{{- end }}
{{- if hasKey $names $name }}
{{- fail (printf "%s: a limited route needs its own name, %q is taken by %s" $at $name (get $names $name)) }}
{{- end }}
{{- $_ := set $names $name $at }}
{{- $limited = append $limited (dict "name" $name "backend" $backend "match" $match "public" (default false $route.public) "perMinute" (int64 $n)) }}
{{- else if $route.public }}
{{- $open = append $open $match }}
{{- else }}
{{- $closed = append $closed $match }}
{{- end }}
{{- end }}
{{- end }}
{{- if $svc.jwks }}
{{- $open = prepend $open (dict "path" (dict "type" "Exact" "value" "/.well-known/jwks.json")) }}
{{- end }}
{{- if $open }}
{{- $public = append $public (dict "backend" $backend "matches" $open) }}
{{- end }}
{{- if $closed }}
{{- $members = append $members (dict "backend" $backend "matches" $closed) }}
{{- end }}
{{- end }}
{{- end }}
{{- if ne (len $jwks) 1 }}
{{- fail (printf "exactly one enabled service must set services.<name>.jwks: true, found %d" (len $jwks)) }}
{{- end }}
{{- dict "jwks" (first $jwks) "limited" $limited "public" $public "members" $members | toJson }}
{{- end }}
