# Switchyard Admin UI (v1) — Config Editor

Date: 2026-08-13
Status: implemented (v1)
Scope: in-process config console for `switchyard-server`

## Problem

Switchyard is configured only by editing a native TOML file and restarting
`switchyard-server`. There is no GUI, no hot reload, and no operator auth.
Monitoring and model-probe UIs are separate products and are out of scope here.

## Goals

- Operators can create and edit a deployment (LLM clients, targets, all current
  route types) in a browser.
- A TOML tab edits the same document as the forms.
- Validate uses the same loader as `--dry-run`.
- Apply writes the `--config` file atomically and swaps the live route table
  without restarting the process.
- Username/password auth protects the admin surface. The first boot account
  must change `password123` before it can read or write config.
- Admin is off unless explicitly enabled, so today’s unauthenticated proxy
  behavior is unchanged.

## Non-goals

- Model access tester / send-a-prompt.
- Monitoring dashboard, live routing-decision timeline, or Grafana.
- OAuth or LDAP (user records include `auth_source: local` so these can be
  added later).
- Storing or editing API key **values**. Forms and TOML edit `api_key_env`
  **names** only.
- Roles (viewer vs admin). Every local user is a full operator.
- Watching the TOML file for out-of-band edits.
- A Node/npm frontend toolchain.

## Architecture

`switchyard-server` serves a static admin app and JSON APIs on the same listen
address as the LLM endpoints. Admin is registered only when `--admin` is set.

```text
Browser /admin  →  static HTML/CSS/JS (rust-embedded)
Browser /admin/api/*  →  session cookie  →  users file + TOML apply
LLM clients /v1/*  →  live route map (no admin cookie required)
```

Hot reload swaps only the route map. Process-lifetime stats, Prometheus
registry, and the optional routing log are not rebuilt and not reset.

In-flight requests that already resolved a `RouteEntry` finish on that old
`Arc`. Requests that start after the swap see the new table.

`--dry-run` never creates the users file and never binds `/admin`. User
bootstrap happens only when the server is about to listen.

## Components

### 1. Feature flag and paths

| Flag | Default | Meaning |
|---|---|---|
| `--admin` | off | Register `/admin` and `/admin/api/*`. |
| `--admin-users PATH` | `<dir(--config)>/admin-users.json` | Local user store. Requires `--admin`. |

`--admin-users` without `--admin` is a clap error.

Static assets are compiled into the binary with `rust-embed` so
`cargo install switchyard-server` and the existing server Docker image both
serve the UI without a source checkout.

### 2. Reloadable route table

`ServerState` today holds `routes: Arc<BTreeMap<ModelId, RouteEntry>>` built
once at startup. The live map always sits behind a `parking_lot::RwLock` so
there is one handler path with or without `--admin`. Only the apply handler
writes that lock; `--admin` off never mounts apply.

Handlers clone the current `Arc` at the start of a request and use that clone
for the rest of the request.

A process-wide apply mutex serializes validate-is-free / apply-is-exclusive
so two applies cannot interleave write and swap.

`config.rs` exposes a function that builds a new route table from a TOML
**string** (the same path as `load_server_state`, including `api_key_env`
presence checks). Apply uses that builder; it does not shell out to
`--dry-run`.

### 3. User store

File format:

```json
{
  "version": 1,
  "users": [
    {
      "username": "admin",
      "password_hash": "$argon2id$...",
      "must_change_password": true,
      "auth_source": "local"
    }
  ]
}
```

- `version` must be `1`.
- `username`: 1–64 characters, `A–Z a–z 0–9 . _ -`. Case-sensitive. Unique.
- `password_hash`: Argon2id. Never returned by any API.
- `must_change_password`: boolean.
- `auth_source`: always `"local"` in v1. Unknown values are a load error so
  future sources cannot be silently treated as local.

If `--admin` is on and the users file does not exist, the server creates it
mode `0600` with one user: `admin`, Argon2id of `password123`,
`must_change_password: true`. If the file exists, it is not rewritten on
startup.

Password policy for every **new** password (first-change and later changes
and user-create): minimum 12 characters, not equal to `password123`. The
bootstrap hash is the only place that string is accepted, and only until
first change.

Cannot delete the last remaining user. An operator cannot delete their own
account (they change their password instead).

All local users are equal. There is no role field in v1.

### 4. Sessions

- Login: `POST /admin/api/login` with JSON `{ "username", "password" }`.
- Cookie name: `switchyard_admin_session`.
- Cookie attributes: `HttpOnly`, `Path=/admin`, `SameSite=Lax`, `Secure`
  when the server was started with TLS.
- Server-side map of random 32-byte session IDs to `{ username, expires_at,
  must_change_password }`. Memory only. Process restart invalidates all
  sessions.
- Idle expiry: 12 hours, refreshed on each authenticated API call.
- Logout deletes the server entry and clears the cookie.
- Login rate limit: 5 failed attempts per username per 60 seconds, then
  HTTP 429. Successful login clears that username’s failure window.
- Failed login always returns the same body: `{ "error": "invalid credentials" }`.
- Authenticated write APIs require `Origin` (when present) to match the
  request `Host` (scheme-aware: TLS → `https://`, otherwise `http://`).
  Missing `Origin` is allowed for same-origin navigation; browser `fetch`
  from the admin pages sends `Origin` and is checked.

A session with `must_change_password` may call only `POST /admin/api/password`
and `POST /admin/api/logout`. Every other `/admin/api/*` returns 403.

### 5. Static UI

Pages:

| URL | Auth | Job |
|---|---|---|
| `/admin/login` | none | Username / password. |
| `/admin` | session | Deployment editor. |
| `/admin/users` | session, password already changed | User list / create / delete. |

Unauthenticated HTML under `/admin` (except `/admin/login` and its assets)
redirects to `/admin/login`.

Deployment page:

- **Forms tab:** three lists — LLM clients, targets, routes — with add / edit
  / delete. Target dropdowns on routes list existing target **table names**.
- **TOML tab:** the full document. Switching tabs serializes forms → TOML or
  parses TOML → forms. Invalid TOML disables the forms tab and shows the
  parse error until the text is valid enough to parse.
- Sticky bar: **Validate**, **Apply & reload**, last result.

Form fields (v1 covers every current route type):

| Object | Fields |
|---|---|
| LLM client | table name, `format` (`openai_chat`, `openai_responses`, `anthropic_messages`), `base_url`, `api_key_env` (name only), `max_retries`, optional extra headers |
| Target | table name, upstream `id`, `llm_client`, optional `extra_body` as JSON object |
| Route (common) | table name, public `id`, `type`, optional `context_window`, `tool_calling`, `reasoning` |
| `noop` | no extra fields |
| `passthrough` | `target` |
| `random` | `targets`, optional `weights`, optional `seed` |
| `llm_classifier` / `capability` | `classifier_target`, `strong_target`, `weak_target`, `base_threshold`, optional `threshold_step`, `session_affinity`, `message_hash_fallback`, `recent_turn_window`, `prompt`, `max_output_tokens` |
| `llm_classifier` / `escalation` | `classifier_target`, `strong_target`, `weak_target`, optional `prompt`, `max_output_tokens`, `escalation.confirmations`, `escalation.recent_turn_window`, `escalation.window_message_chars` |
| `llm_classifier` / `custom` | `classifier_target`, `targets`, `default_target`, `prompt`, `response_schema`, `policy.target_selector`, optional affinity / turn window / `max_output_tokens` |
| `stage_router` | `capable_target`, `efficient_target`, `picker`, `confidence_threshold`, optional `recent_turn_window`, `capable_system_prompt`, `efficient_system_prompt`, optional `handoff_notes` table, optional nested `classifier` table (same keys as capability classifier). Empty optional tables are omitted from the generated TOML. |

Client-side field checks are hints only. Apply is authoritative.

Visual style: dense operator tool, readable at laptop width. No marketing
layout. No Node build: HTML/CSS/JS checked into
`crates/switchyard-server/assets/admin/` and embedded at compile time.

### 6. Admin HTTP API

All JSON. All except login require a valid session cookie.

| Method | Path | Request | Success | Failure |
|---|---|---|---|---|
| `POST` | `/admin/api/login` | `{ username, password }` | `204` + Set-Cookie | `401` / `429` |
| `POST` | `/admin/api/logout` | — | `204` + clear cookie | — |
| `GET` | `/admin/api/session` | — | `{ username, must_change_password }` | `401` |
| `GET` | `/admin/api/config` | — | `{ path, toml }` of the on-disk `--config` file | `401` / `403` |
| `POST` | `/admin/api/config/validate` | `{ toml }` | `200` `{ ok: true, route_ids }` | `400` `{ error }` |
| `POST` | `/admin/api/config/apply` | `{ toml }` | `200` `{ path, route_ids }` | `400` / `500` |
| `GET` | `/admin/api/users` | — | `{ users: [{ username, auth_source }] }` | `401` / `403` |
| `POST` | `/admin/api/users` | `{ username, password }` | `201` | `400` / `409` |
| `DELETE` | `/admin/api/users/{username}` | — | `204` | `404` / `409` |
| `POST` | `/admin/api/password` | `{ current, new }` | `204`; clears `must_change_password` | `400` / `401` |

`GET /admin/api/config` reads the file on disk, not a re-serialized live
state. v1 does not detect someone editing the file behind the server’s back.

Validate and apply both run the existing TOML loader. Error `error` strings
match what `--dry-run` would print inside the
`invalid server config <path>:` wrapper (parse errors stay prefixed with
`failed to parse TOML:`).

## Apply data flow

1. Require session with `must_change_password == false`.
2. Take the apply mutex.
3. Build a new route table from the posted TOML string. On failure, return
   `400` and leave disk and memory alone.
4. Write `<config>.tmp`, `fsync`, rename over `--config`. On failure, return
   `500`, delete the tmp file if present, leave memory alone.
5. Copy the previous file bytes to `<config>.bak` (best-effort; failure here
   is logged, not fatal, once the new file is in place).
6. Swap the live route `Arc`.
7. Return `200` with the public route ids.

Identical TOML is still written (so Save is honest) and still swapped (cheap).

A failed apply never leaves a truncated `routes.toml`.

## Error handling

| Situation | HTTP | Disk | Live routes |
|---|---|---|---|
| Invalid TOML / schema / missing target / bad weights | 400 | unchanged | unchanged |
| Named `api_key_env` missing or empty | 400 | unchanged | unchanged |
| Disk write / rename failure | 500 | previous file intact | unchanged |
| No / bad session | 401 | — | — |
| `must_change_password` on a forbidden route | 403 | — | — |
| Bad `Origin` on a write | 403 | — | — |
| Login rate limit | 429 | — | — |
| Duplicate username | 409 | users file unchanged | — |
| Delete last user or delete self | 409 | users file unchanged | — |

The Apply bar displays the server `error` string. It does not invent a second
validation language.

## Testing

Rust integration tests beside the existing server tests (new file
`crates/switchyard-server/tests/admin.rs`). No Playwright in v1.

Required cases:

1. Without `--admin`, `/admin` and `/admin/api/login` are 404. `/v1/models`
   still works.
2. First listen with `--admin` and no users file creates `admin-users.json`
   mode `0600` with `must_change_password: true`.
3. Session after `admin` / `password123` cannot `GET /admin/api/config`
   until `POST /admin/api/password` succeeds.
4. After password change, apply of a valid passthrough TOML changes
   `GET /v1/models` to the new route id.
5. Apply of invalid TOML (unknown type, missing target, missing env) returns
   400; file bytes and `/v1/models` are unchanged.
6. An in-flight mocked upstream call started before apply completes on the
   old route; a request after apply uses the new route.
7. Unauthenticated apply is 401.
8. Cannot delete the last user; cannot delete self.
9. `GET /admin/api/config` of a capability-classifier document, then apply
   of that same body, still loads with `load_server_state`.
10. `--dry-run --admin` does not create a users file.

## Implementation notes

Likely touch list (not a commit plan):

- `crates/switchyard-server/src/cli.rs` — `--admin`, `--admin-users`
- `crates/switchyard-server/src/lib.rs` — reloadable routes, mount admin
  router, keep stats/metrics/routing log across apply
- `crates/switchyard-server/src/config.rs` — public build-from-TOML-string
- `crates/switchyard-server/src/admin/` — sessions, users file, handlers
- `crates/switchyard-server/assets/admin/` — static UI
- `crates/switchyard-server/tests/admin.rs`
- `crates/switchyard-server/Cargo.toml` — `rust-embed`, `argon2`, cookie
  support already available via axum/headers as needed
- `docs/cli_reference.md`, `crates/switchyard-server/README.md` —
  document `--admin` and the password-change rule
- `mkdocs.yml` — `superpowers/**` already excluded from the published site

Do not add admin routes to the public LLM path table as if they were
OpenAI-compatible.

## Later products (not this spec)

1. Model access tester (authenticated “send prompt to this route”).
2. Monitoring dashboard on `/v1/stats`, `/metrics`, and the routing log.
3. `auth_source: oauth` / `ldap`.

## Key decisions

- In-process UI, not a sidecar, so one binary/Docker image can be deployed.
- Admin opt-in (`--admin`) so default proxy exposure does not grow.
- Cookie sessions, not HTTP Basic, so logout and `must_change_password` work.
- First-login password change is mandatory; hardcoded `password123` is only
  a bootstrap secret.
- Forms + TOML are one document; apply always sends TOML through the existing
  loader.
- Secrets stay in the environment.
- No npm. Static files are embedded in the Rust binary.
- Stats are not reset on apply.

## Open questions

None. Remaining choices were resolved in design review:

- v1 product: config editor only
- hosting: in-process
- auth: local users, bootstrap `admin` / `password123`, force change
- UI: guided forms for all current route types plus TOML tab
- stack: static assets in the server crate
