# Dashboard recovered vs failed errors

Date: 2026-08-16
Status: approved
Scope: admin Dashboard and `/v1/stats` accounting for context-window and
unavailable fallbacks

## Problem

A context-window or unavailable hop that then succeeds on another target is
counted as an error on the overflowing model. Gemma 4-26 looks unhealthy after
a recovered overflow even though the client got HTTP 200 from Qwen.

## Goals

- Recovered context-window and unavailable hops are **fallbacks**, not errors.
- Only unrecovered failures increment Errors and affect model / headline health.
- A model with only recovered fallbacks stays healthy.
- Dashboard shows a Fallbacks column.

## Non-goals

- Breaking fallbacks down by reason (context window vs unavailable).
- Changing Live, Prometheus gauges, or the leftover `routing_fallbacks` object
  (it stays at zero).
- Pre-routing by estimated token count.

## Behavior

Each answer-call observation carries an optional failure kind. The per-request
stats observer holds the latest recoverable failure:

- Next answer call (success or another failure) records that pending model as a
  fallback — the router moved on.
- If the algorithm run fails with a pending recoverable failure, that last
  model is an error (no remaining target).
- HTTP 4xx such as a bad system prompt stays an error.

Accounting:

| Event | Model A (overflowed) | Model B (served or last) |
|---|---|---|
| A overflow → B success | fallbacks +1, healthy | calls +1 |
| A overflow → B overflow, done | fallbacks +1, healthy | errors +1 |
| A overflow → B 400 | fallbacks +1, healthy | errors +1 |

`total_requests` counts successes and unrecovered errors only. Recovered hops
do not increment it.

## Dashboard

Model table: Calls, Errors, **Fallbacks**, then tokens and latency.
Headline Health still uses `total_errors` only. The health note mentions
fallback count when it is non-zero.

Clear logs still resets all counters.
