# Live Session View

Date: 2026-08-15
Status: drafted
Scope: group the admin Live page by conversation session instead of a flat
request log

## Problem

`/admin/live` lists every inbound LLM HTTP call. One typed message often
produces several rows (the chat plus Open WebUI title / follow-up / tag
`task` calls). Concurrent conversations interleave. Operators cannot see
which calls belong together or which sessions are active.

Switchyard already extracts a client `session_id` from harness headers for
routing affinity. The live journal ignores it. Affinity is also the wrong
source of truth for this page: it is optional, process-local, stores only a
pinned model, and is empty when pinning is off.

## Goals

- Live shows the last 5 sessions, newest activity first.
- Prompts for a session nest under that session, newest first.
- Grouping is observability-only. It does not pin a model and does not
  change `session_affinity` / `message_hash_fallback`.
- Each prompt row states how it joined its session (`join_reason`).
- Each finished prompt row lists tool **names** the model invoked this turn.
  No arguments, ids, or results.
- Dashboard in-flight KPI still counts HTTP requests, not sessions.
- Clear logs still empties the live journal and resets dashboard counters.

## Non-goals

- Ratings or “how well did this model answer.”
- Persisting sessions across process restart.
- Changing routing, affinity, or `/v1/routing/session-stats`.
- A public session API.
- Full tool-call payloads, tool results, or advertised tool schemas as a
  first-class Live column.
- Inventing a sticky id for traffic that has no header and no opening text.
- Clearing a Live card when the harness sends `session_final`.

## Architecture

The live journal stays a request log. Grouping is computed at snapshot time.

```text
LLM request
  → LiveFeed.begin (record request + header session_id + opening text)
  → route / generate
  → LiveFeed.set_decision / finish (usage, status, invoked tool names)
  → GET /admin/api/live → snapshot() groups, attaches tasks, returns last 5
```

`LiveFeed` keeps:

- in-flight requests in a map keyed by live id
- finished requests in the existing ~80-deep ring

No second durable store. No use of `AffinityRouter` assignments or the
routing JSONL (`proxy_x_session_id` is a different header set).

Dashboard `GET /admin/api/dashboard` keeps `health.active_requests` as
`count of in-flight journal rows`, not `sessions.len()`.

## Session identity

Every inbound LLM request is assigned a session:

1. **Header.** Non-empty `metadata.session_id` (existing
   `Metadata::from_headers` precedence) is the session id. Session
   `key_kind` is `header`. Label is that id.
2. **Opening-task hash.** Else, if the request is `chat` (`request_kind`)
   and has a first real user message, the session id is a process-local
   hash of that opening text (grouping only; not a wire format). Session
   `key_kind` is `opening_hash`. Label is a short snippet of that opening
   text, not the raw `hash:…` string.
3. **Attach `task` side-calls.** Title / follow-up / tags requests usually
   have a different first user line (`### Task:…`). A `task` request joins
   an existing session when:
   - the task prompt contains that session’s opening text
     (`join_reason = task_contains_opening`), or
   - there is **exactly one** session on the same route that has at least
     one `kind = chat` request whose last activity (including in-flight
     start) is within **5 seconds**
     (`join_reason = task_recent_same_route`).
4. **Unkeyed.** Anything left is its own one-call session. Session
   `key_kind` is `unkeyed`. Label is `unkeyed`. No invented sticky id.

Header wins when a request also has opening text. Hash collisions (two
clients, same opening, no header) share a group; `join_reason` makes that
visible.

`request_kind` stays the existing heuristic (`### task:`, follow-up /
title / tags phrases → `task`, else `chat`).

Opening text is the first user message that is **not** classified as
`task`. If none exists, step 2 does not apply.

## Join reason

Every prompt row carries `join_reason`:

| Value | Meaning |
|---|---|
| `session_header` | Real `metadata.session_id` |
| `opening_hash` | Same opening user text as this session |
| `task_contains_opening` | `task` prompt contained this session’s opening text |
| `task_recent_same_route` | Guess: only one same-route session with a `chat` row in the last 5s |
| `unkeyed` | Could not attach |

Session `key_kind` is how the **group** was named (`header` /
`opening_hash` / `unkeyed`). `join_reason` is how **this row** landed
there. A header session can contain `task_*` rows.

`task_recent_same_route` is the only guess. If two chats on the same route
are active inside the 5s window, a `task` without contained opening stays
`unkeyed`.

## Data model and API

`GET /admin/api/live` returns grouped sessions, not `{ active, recent }`:

```json
{
  "sessions": [
    {
      "id": "header:… | hash:… | unkeyed:‹live-id›",
      "key_kind": "header | opening_hash | unkeyed",
      "label": "human label",
      "route": "public route id",
      "active": true,
      "started_at": "RFC3339",
      "last_activity_at": "RFC3339",
      "request_count": 4,
      "prompt_tokens": 1200,
      "cached_tokens": 400,
      "completion_tokens": 300,
      "tool_names": ["Read", "Bash"],
      "models": ["efficient", "capable"],
      "requests": []
    }
  ]
}
```

`sessions` is at most 5, newest `last_activity_at` first.

Each `LiveRequest` keeps today’s fields (times, route, selected model,
rationale, prompt snippet, kind, streaming, status, tokens, message/tool
counts, char counts, duration) and adds:

- `session_id` — group id this row belongs to
- `key_kind` — the session’s `key_kind`
- `join_reason` — see table above
- `tool_names` — unique invoked tool names this turn, first-seen order.
  Empty while in flight unless a stream has already named one.

Token totals on the session sum finished rows only. `models` is distinct
`selected_model` values in first-seen order, skipping empty. `tool_names`
on the session is the union of row `tool_names`, first-seen order. `route`
on the session is the most recently active request’s route.

`POST /admin/api/live/reset` still clears the journal and dashboard
counters.

`begin()` records header `session_id` (if any) and opening-task text so
`snapshot()` can group without re-parsing the HTTP body.

Invoked tool names are collected at finish:

- aggregate responses: `ContentBlock::ToolCall` names
- streams: unique `ToolCallDelta.name` values as chunks arrive

Do not record advertised `llm_request.tools` as `tool_names`. The existing
`tools` count (schema count on the request) stays on the payload hover
only.

## Live page

Replace the Active / Recent tables with up to five session cards.

**Card header (scan first)**

- Active / idle badge (any in-flight request in the group)
- `label`
- `key_kind`
- route
- last activity
- call count
- token totals as `new + cached / out`
- models used
- session `tool_names` (omit the field when empty)

Internal ids (`hash:a1b2…`) are not the title when a snippet exists.
`started_at` is secondary (smaller type or title).

**Nested prompts, newest first**

| Column | Content |
|---|---|
| Time | Finished at, or started at if still in flight |
| Status + ms | HTTP status and duration; `—` / streaming while active |
| Kind | `chat` or `task` |
| Selected | Served model |
| Prompt | Last-user snippet (existing 240-char clip) |
| Tokens | `new + cached / out`, or `stream` / `…` if in flight |
| Tools | Invoked names; omit when empty |
| Join | `join_reason` |

Routing `rationale` and payload shape (`N msgs · tools · chars`) stay on
hover / title, not first-class columns. Per-row route is shown only when
it differs from the card route.

No separate Active table. An idle session still appears if it is in the
last five. Empty state: “No sessions yet.” Poll every 1s. Clear logs
unchanged.

## Edge cases

- Two chats on the same route inside 5s: a `task` does not use the time
  guess; it joins only via contained opening text, else `unkeyed`.
- Same opening text, no header: one `opening_hash` group.
- Header present: never hash-group that request.
- Ring eviction: dropping old rows can shrink or remove a session from
  the last five until it is active again.
- `session_final` does not remove a Live card.
- Clear logs: `sessions` is empty; dashboard counters reset.
- In-flight rows stay in their session with streaming / `…` tokens.

## Testing

Rust unit tests on `LiveFeed` plus existing admin integration tests. No
Playwright.

Required cases:

1. Different `session_id` headers produce different sessions; same header
   groups, `join_reason = session_header`.
2. Chat turns with the same opening text and no header group with
   `join_reason = opening_hash`; different openings do not.
3. A `task` whose prompt contains a known opening joins that session with
   `task_contains_opening`.
4. A `task` with exactly one recent same-route chat and no contained
   opening joins with `task_recent_same_route`.
5. Two recent chats on the same route: a `task` without contained opening
   is `unkeyed`.
6. Header wins over opening hash when both exist.
7. Snapshot returns at most 5 sessions, newest activity first; requests
   inside a session are newest first.
8. `begin` marks the session `active` until `finish`.
9. Dashboard `active_requests` equals in-flight HTTP calls after grouping
   exists.
10. Reset clears sessions.
11. Finished aggregate / streamed responses with `ToolCall` / 
    `ToolCallDelta` populate row and session `tool_names` with names only.
    Advertised request tools do not appear there.

## Implementation notes

Likely touch list (not a commit plan):

- `crates/switchyard-server/src/live.rs` — record identity fields, tool
  names, snapshot grouping
- `crates/switchyard-server/src/lib.rs` — pass metadata / opening text
  into `begin`
- `crates/switchyard-server/src/usage_metrics.rs` — collect tool names on
  aggregate finish and stream deltas
- `crates/switchyard-server/src/admin/mod.rs` — dashboard still counts
  in-flight requests
- `crates/switchyard-server/assets/admin/live.html` — session cards
- `crates/switchyard-server/assets/admin/app.css` — card layout
- `crates/switchyard-server/tests/admin.rs` — live JSON shape if covered
- `crates/switchyard-server/README.md` — Live describes sessions, not a
  flat request table

`mkdocs.yml` already excludes `superpowers/**`.

Do not teach Live grouping as a routing feature in algorithm docs.

## Later products (not this spec)

1. Per-turn or per-session quality ratings (ignore `task_*` and `unkeyed`
   rows when scoring answers).
2. Full tool-call arguments / results.
3. Durable session history beyond the in-memory ring.
4. Align routing-log `proxy_x_session_id` with `Metadata::session_id`.

## Key decisions

- Observability grouping is independent of session affinity.
- Prefer real session headers; hash opening text only for `chat`; attach
  Open WebUI `task` calls by contained opening or a 5s single-chat guess.
- Last 5 sessions by last activity; prompts newest first.
- `join_reason` on every prompt row.
- Tool **names** only, from invoked calls, not advertised schemas.
- Journal stays request-shaped; grouping is a snapshot view.

## Open questions

None. Remaining choices were resolved in design review:

- Session = client conversation, not a single user turn
- Fallback stack: header → opening hash → attach nearby `task` → unkeyed
- `join_reason` on every nested row
- Nested prompts newest first
- Display inventory as specified above, including invoked tool names
