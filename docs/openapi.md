# OpenAPI contract

Each service's OpenAPI 3.1 document is built from its handlers by utoipa (`#[utoipa::path]`, merged in the app's `api_doc()`). The document is the contract clients build on, so it is committed and checked.

| What | Where |
|---|---|
| The documents | `openapi/<service>.json`, written from the code without running the service |
| Write them | `scripts/openapi-export.sh` (runs the apps' `the_committed_openapi_document_is_current` test with `UPDATE_OPENAPI=1`) |
| Code and file agree | `cargo test`: the same test fails when the file differs; a missing file is written and CI fails until it is committed (`verify.yml`, check job) |
| Routes and document agree | `api_doc_lists_every_route_once` (`blueprint_core::http::check_api_doc`) |
| No breaking change | `verify.yml` `openapi-breaking` on pull requests: `scripts/ci/check-openapi-breaking.sh` runs [oasdiff](https://github.com/oasdiff/oasdiff) `breaking --fail-on ERR` against the file on the base branch, and fails when a file on the base branch is gone. A new service (no file there) is skipped |
| Served | `/v3/api-docs` and `/swagger-ui/`, local profile only (`http.api_docs`) |

## Changing an API

1. Change the handler and its `#[utoipa::path]`.
2. Run `scripts/openapi-export.sh` and commit `openapi/`.
3. A breaking change (a removed operation or field, a new required parameter, a narrower type) fails the pull request. Prefer an additive change; when the break is intended and the clients are changed with it, add the lines the failed check prints under the FAIL line (`METHOD /path message`) to `openapi/breaking-ignore.txt` in the same pull request.

oasdiff is pinned by version and SHA-256 in `scripts/ci/install-oasdiff.sh`; run the check locally with

```sh
scripts/ci/install-oasdiff.sh "$HOME/.local/bin"
git fetch origin main && scripts/ci/check-openapi-breaking.sh FETCH_HEAD
```

## Clients

The frontend repository generates its TypeScript types from these files at a pinned commit of this repository (its `packages/api-contract`), so a change here reaches it only when it updates the pin.
