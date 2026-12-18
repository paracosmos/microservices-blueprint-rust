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
{{- $jwksMatch := dict "path" (dict "type" "Exact" "value" "/.well-known/jwks.json") }}
{{- $seen := dict (toJson $jwksMatch) "services.<name>.jwks" }}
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
{{- $path := toString (default "" $route.path) }}
{{- /* Envoy Gateway drops a trailing slash but sorts the longer path first, so it would win over the same path. */}}
{{- $type := ternary $route.match "PathPrefix" (hasKey $route "match") }}
{{- if eq $type "RegularExpression" }}
{{- /* Only /api, names without a dot (a wildcard in a regex) and [^/]+ segments, so it never reaches /internal. */}}
{{- if not (regexMatch "^/api(/([A-Za-z0-9_~-]+|\\[\\^/\\]\\+))+$" $path) }}
{{- fail (printf "%s.path must be an /api path of names and [^/]+ segments, such as /api/v1/items/[^/]+/like" $at) }}
{{- end }}
{{- else if not (regexMatch "^(/|(/[A-Za-z0-9._~-]+)+)$" $path) }}
{{- fail (printf "%s.path must look like /api/v1/items, without a trailing slash" $at) }}
{{- end }}
{{- if regexMatch "(?i)/internal(/|$)" $path }}
{{- fail (printf "%s.path: internal paths are never reachable through the edge" $at) }}
{{- end }}
{{- if not (has $type (list "PathPrefix" "Exact" "RegularExpression")) }}
{{- fail (printf "%s.match must be PathPrefix, Exact or RegularExpression" $at) }}
{{- end }}
{{- if and (hasKey $route "method") (not (has $route.method (list "GET" "POST" "PUT" "PATCH" "DELETE"))) }}
{{- fail (printf "%s.method must be GET, POST, PUT, PATCH or DELETE" $at) }}
{{- end }}
{{- if and (hasKey $route "public") (not (kindIs "bool" $route.public)) }}
{{- fail (printf "%s.public must be true or false" $at) }}
{{- end }}
{{- $match := dict "path" (dict "type" $type "value" $path) }}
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
{{- $open = prepend $open $jwksMatch }}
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
