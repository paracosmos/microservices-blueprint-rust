#!/usr/bin/env sh
# End-to-end smoke test through the edge proxy. Needs the stack running
# (deploy/compose/dev.yml plus user and board) and curl and jq on the host.
#
#   scripts/e2e/smoke.sh                     # Envoy on http://localhost:8080
#   EDGE=https://mbr-edge.fly.dev scripts/e2e/smoke.sh
#   EDGE=http://blueprint.local EDGE_HEALTH=0 scripts/e2e/smoke.sh   # Envoy Gateway (k8s):
#                                            no /health route at the edge
#
# Creates one member, one post and one comment on each run, and withdraws the
# member at the end. The sign-up mails name+smoke-...@domain for
# SMOKE_EMAIL=name@domain; without it, example.com, so only a local edge may run.
# SMOKE_ADMIN_EMAIL and SMOKE_ADMIN_PASSWORD, an administrator without two-step
# sign-in, add the administrators' flow.
set -eu
# A failed request or a non-JSON body (a 502 page while a machine wakes) must
# end as a FAIL line, not stop the script: assignments below end in || true.

edge=${EDGE:-http://localhost:8080}
tag="smoke-$(date +%s)-$$"
if [ -n "${SMOKE_EMAIL:-}" ]; then
  email="${SMOKE_EMAIL%@*}+$tag@${SMOKE_EMAIL#*@}"
else
  case "$edge" in
    http://localhost:* | http://127.0.0.1:* | http://*.local | http://*.local:* | http://*.local/*) email="$tag@example.com" ;;
    *) echo "SMOKE_EMAIL is required for $edge: its sign-up mail must reach a mailbox" >&2; exit 2 ;;
  esac
fi
password='smoke-passphrase-1'
fails=0

check() { # name expected actual
  if [ "$2" = "$3" ]; then echo "ok   $1"; else echo "FAIL $1: expected $2, got $3"; fails=$((fails + 1)); fi
}
status() { curl -s -o /dev/null -w '%{http_code}' "$@"; }

[ "${EDGE_HEALTH:-1}" = 0 ] || check "edge health" 200 "$(status "$edge/health/ready")"
check "JWKS has one RSA key" RSA "$(curl -s "$edge/.well-known/jwks.json" | jq -r '.keys[0].kty' 2>/dev/null)"
check "internal path hidden" 404 "$(status -X POST "$edge/api/v1/users/internal/purge-withdrawn")"
check "unknown path" 404 "$(status "$edge/nope")"
check "writing a post without token" 401 \
  "$(status -X POST "$edge/api/v1/posts" -H 'content-type: application/json' -d '{"title":"t","content":"c"}')"
check "public post list without token" 200 "$(status "$edge/api/v1/posts")"
check "page size over 100 rejected" 400 "$(status "$edge/api/v1/posts?size=101")"

# Signing up takes the ids of the required terms, when any are published.
terms=$(curl -s "$edge/api/v1/terms" | jq -c '[.[] | select(.required) | .id]' 2>/dev/null) || true
signup=$(jq -cn --arg e "$email" --arg p "$password" --argjson t "${terms:-[]}" \
  '{email: $e, password: $p, nickname: "smoke", agreedTermsIds: $t}')
login=$(jq -cn --arg e "$email" --arg p "$password" '{email: $e, password: $p}')
check "short password rejected" 400 "$(status -X POST "$edge/api/v1/users" -H 'content-type: application/json' \
  -d "$(jq -cn --arg e "x$email" '{email: $e, password: "short", nickname: "s"}')")"
check "sign up" 201 "$(status -X POST "$edge/api/v1/users" -H 'content-type: application/json' -d "$signup")"
check "unknown email and wrong password: same 401" "401 401" \
  "$(status -X POST "$edge/api/v1/auth/signin" -H 'content-type: application/json' -d '{"email":"nobody@example.com","password":"whatever"}') $(status -X POST "$edge/api/v1/auth/signin" -H 'content-type: application/json' -d "$(jq -cn --arg e "$email" '{email: $e, password: "wrong"}')")"

reset="$edge/api/v1/users/password-reset"
check "password reset request without token" 202 \
  "$(status -X POST "$reset/request" -H 'content-type: application/json' -d '{"email":"nobody@example.com"}')"
check "password reset with a wrong code" 400 "$(status -X POST "$reset/confirm" -H 'content-type: application/json' \
  -d '{"email":"nobody@example.com","code":"WRONGONE","newPassword":"another-passphrase-1"}')"

headers=$(mktemp)
tokens=$(curl -s -D "$headers" -X POST "$edge/api/v1/auth/signin" -H 'content-type: application/json' -d "$login") || true
access=$(printf '%s' "$tokens" | jq -r '.accessToken' 2>/dev/null) || true
refresh=$(printf '%s' "$tokens" | jq -r '.refreshToken' 2>/dev/null) || true
check "sign-in returns a token" yes "$([ -n "$access" ] && [ "$access" != null ] && echo yes || echo no)"
check "token type" Bearer "$(printf '%s' "$tokens" | jq -r '.tokenType' 2>/dev/null)"
check "token response not cached" yes "$(grep -qi '^cache-control: no-store' "$headers" && echo yes || echo no)"
rm -f "$headers"
check "email verification needs a token" 401 \
  "$(status -X POST "$edge/api/v1/users/me/email-verification")"
check "unknown email verification token" 400 \
  "$(status -X POST "$edge/api/v1/users/me/email-verification/confirm" -H "authorization: Bearer $access" -H 'content-type: application/json' -d '{"token":"nope"}')"
check "new member's email is not verified" false \
  "$(curl -s "$edge/api/v1/auth/identities" -H "authorization: Bearer $access" | jq '.emailVerified' 2>/dev/null)"
# base64url without padding: add the "=" that base64 -d needs.
payload=$(printf '%s' "$access" | cut -d. -f2 | tr '_-' '/+')
while [ $(( ${#payload} % 4 )) -ne 0 ]; do payload="$payload="; done
sub=$(printf '%s' "$payload" | base64 -d 2>/dev/null | jq -r '.sub' 2>/dev/null || true)

post=$(curl -s -X POST "$edge/api/v1/posts" -H "authorization: Bearer $access" \
  -H 'x-user-id: forged-user' -H 'content-type: application/json' -d '{"title":"smoke","content":"hello"}') || true
check "token subject present" yes "$([ -n "$sub" ] && [ "$sub" != null ] && echo yes || echo no)"
check "post written as the token's member, forged x-user-id dropped" "${sub:-<no sub>}" "$(printf '%s' "$post" | jq -r '.authorId' 2>/dev/null)"

post_id=$(printf '%s' "$post" | jq -r '.id' 2>/dev/null) || true
check "admin route needs a token" 401 "$(status -X DELETE "$edge/api/v1/admin/posts/$post_id")"
check "forged x-user-role dropped: a member is not an admin" 403 \
  "$(status -X DELETE "$edge/api/v1/admin/posts/$post_id" -H "authorization: Bearer $access" -H 'x-user-role: admin')"
check "comment on the post" 201 \
  "$(status -X POST "$edge/api/v1/posts/$post_id/comments" -H "authorization: Bearer $access" -H 'content-type: application/json' -d '{"body":"nice"}')"
check "public comment list shows the comment" 1 \
  "$(curl -s "$edge/api/v1/posts/$post_id/comments" | jq '.totalElements' 2>/dev/null)"

comment_id=$(curl -s "$edge/api/v1/posts/$post_id/comments" | jq -r '.items[0].id' 2>/dev/null) || true
check "delete own comment, once" "204 404" \
  "$(status -X DELETE "$edge/api/v1/posts/$post_id/comments/$comment_id" -H "authorization: Bearer $access") $(status -X DELETE "$edge/api/v1/posts/$post_id/comments/$comment_id" -H "authorization: Bearer $access")"
check "delete own post" 204 "$(status -X DELETE "$edge/api/v1/posts/$post_id" -H "authorization: Bearer $access")"
check "deleted post is gone" 404 "$(status "$edge/api/v1/posts/$post_id")"

# Compared here: a failed check prints its values, and CI logs can be public.
check "own profile" true \
  "$(curl -s "$edge/api/v1/users/me" -H "authorization: Bearer $access" | jq --arg e "$email" '.email == $e' 2>/dev/null)"

body=$(jq -cn --arg r "$refresh" '{refreshToken: $r}')
rotated=$(curl -s -X POST "$edge/api/v1/auth/refresh" -H 'content-type: application/json' -d "$body") || true
check "refresh rotates" yes "$(printf '%s' "$rotated" | jq -r --arg r "$refresh" 'if .refreshToken != null and .refreshToken != $r then "yes" else "no" end' 2>/dev/null)"
next=$(jq -cn --arg r "$(printf '%s' "$rotated" | jq -r '.refreshToken' 2>/dev/null || true)" '{refreshToken: $r}')
check "sign out" 204 "$(status -X POST "$edge/api/v1/auth/signout" -H 'content-type: application/json' -d "$next")"
check "refresh after sign-out" 401 "$(status -X POST "$edge/api/v1/auth/refresh" -H 'content-type: application/json' -d "$next")"
check "opaque refresh token is not an access token" 401 \
  "$(status -X POST "$edge/api/v1/posts" -H "authorization: Bearer $refresh" -H 'content-type: application/json' -d '{"title":"t","content":"c"}')"
check "garbage token" 401 "$(status "$edge/api/v1/users/me/consents" -H 'authorization: Bearer abc.def.ghi')"

if [ -n "${SMOKE_ADMIN_EMAIL:-}" ] && [ -n "${SMOKE_ADMIN_PASSWORD:-}" ]; then
  signin="$(jq -cn --arg e "$SMOKE_ADMIN_EMAIL" --arg p "$SMOKE_ADMIN_PASSWORD" '{email: $e, password: $p}')"
  admin=$(curl -s -X POST "$edge/api/v1/auth/signin" -H 'content-type: application/json' -d "$signin" | jq -r '.accessToken' 2>/dev/null) || true
  as_admin() { curl -s "$@" -H "authorization: Bearer $admin" -H 'content-type: application/json'; }
  admin_status() { as_admin -o /dev/null -w '%{http_code}' "$@"; }
  members="$edge/api/v1/admin/members"
  check "admin finds the member" "$sub" \
    "$(as_admin -X POST "$members/search" -d "$(jq -cn --arg q "$email" '{q: $q}')" | jq -r '.items[0].id' 2>/dev/null)"
  check "a member cannot search members" 403 \
    "$(status -X POST "$members/search" -H "authorization: Bearer $access" -H 'content-type: application/json' -d '{}')"
  check "admin suspends the member" 204 "$(admin_status -X POST "$members/$sub/suspend" -d '{"reason":"smoke"}')"
  check "suspended member cannot sign in" 403 \
    "$(status -X POST "$edge/api/v1/auth/signin" -H 'content-type: application/json' -d "$login")"
  check "suspended member's token is refused" "403 403" \
    "$(status "$edge/api/v1/users/me" -H "authorization: Bearer $access") $(status -X POST "$edge/api/v1/posts" -H "authorization: Bearer $access" -H 'content-type: application/json' -d '{"title":"t","content":"c"}')"
  check "admin lifts the suspension" 204 "$(admin_status -X POST "$members/$sub/unsuspend" -d '{"reason":"smoke"}')"
  check "the member is back" 200 "$(status "$edge/api/v1/users/me" -H "authorization: Bearer $access")"
  check "both changes are in the audit log" "member.unsuspend member.suspend" \
    "$(as_admin "$edge/api/v1/admin/audit/members?targetId=$sub" | jq -r '[.items[].action] | join(" ")' 2>/dev/null)"
  hidden=$(curl -s -X POST "$edge/api/v1/posts" -H "authorization: Bearer $access" \
    -H 'content-type: application/json' -d '{"title":"smoke hidden","content":"hello"}' | jq -r '.id' 2>/dev/null) || true
  comment_id=$(curl -s -X POST "$edge/api/v1/posts/$hidden/comments" -H "authorization: Bearer $access" \
    -H 'content-type: application/json' -d '{"body":"smoke"}' | jq -r '.id' 2>/dev/null) || true
  check "admin finds the comment" "$comment_id" \
    "$(as_admin "$edge/api/v1/admin/comments?postId=$hidden" | jq -r '.items[0].id' 2>/dev/null)"
  check "admin deletes the comment" 204 "$(admin_status -X DELETE "$edge/api/v1/admin/comments/$comment_id")"
  check "admin hides a post" 204 "$(admin_status -X POST "$edge/api/v1/admin/posts/$hidden/hide" -d '{"reason":"smoke"}')"
  check "hidden post is gone for its author" 404 "$(status "$edge/api/v1/posts/$hidden" -H "authorization: Bearer $access")"
  check "admin still sees it" "$hidden" \
    "$(as_admin "$edge/api/v1/admin/posts?status=hidden&authorId=$sub" | jq -r '.items[0].id' 2>/dev/null)"
  check "admin shows it again" 204 "$(admin_status -X POST "$edge/api/v1/admin/posts/$hidden/unhide" -d '{"reason":"smoke"}')"
  check "the post is back" 200 "$(status "$edge/api/v1/posts/$hidden")"
  check "admin deletes the post" 204 "$(admin_status -X DELETE "$edge/api/v1/admin/posts/$hidden")"
  check "admin lists files" 200 "$(admin_status "$edge/api/v1/admin/files")"
  check "content changes are in the audit log" "post.delete post.unhide post.hide" \
    "$(as_admin "$edge/api/v1/admin/audit/content?targetId=$hidden" | jq -r '[.items[].action] | join(" ")' 2>/dev/null)"
else
  echo "skip the administrators' flow: SMOKE_ADMIN_EMAIL and SMOKE_ADMIN_PASSWORD are not set"
fi
check "withdraw the member" 204 "$(status -X DELETE "$edge/api/v1/users/me" -H "authorization: Bearer $access")"

[ "$fails" -eq 0 ] && echo "all passed" || { echo "$fails failed"; exit 1; }
