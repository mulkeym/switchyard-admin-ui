/* SPDX-FileCopyrightText: Copyright (c) 2026 NVIDIA CORPORATION & AFFILIATES. All rights reserved. */
/* SPDX-License-Identifier: Apache-2.0 */

function liveEsc(s) {
  return String(s || "").replace(/&/g,"&amp;").replace(/</g,"&lt;").replace(/"/g,"&quot;");
}
function liveWhen(iso) {
  if (!iso) return "—";
  return iso.replace("T", " ").replace("Z", "").slice(11, 23);
}
function livePayload(r) {
  const kind = r.kind || "chat";
  return `${kind} · ${r.messages ?? 0} msgs · ${r.tools ?? 0} tools · sys ${Number(r.system_chars || 0).toLocaleString()} · tools ${Number(r.tool_chars || 0).toLocaleString()} · ${Number(r.context_chars || 0).toLocaleString()} chars`;
}
function liveTokenParts(r) {
  if (r.active) {
    return { inn: "…", out: "…", title: r.streaming ? "streaming" : "in flight" };
  }
  const inn = Number(r.prompt_tokens || 0);
  const out = Number(r.completion_tokens || 0);
  const cached = Number(r.cached_tokens || 0);
  const neu = Math.max(0, inn - cached);
  const title = cached
    ? `${neu.toLocaleString()} new + ${cached.toLocaleString()} cached in · ${out.toLocaleString()} out`
    : `${inn.toLocaleString()} in · ${out.toLocaleString()} out`;
  return {
    inn: `${inn.toLocaleString()} in`,
    out: `${out.toLocaleString()} out`,
    title,
  };
}
function liveSessionTokens(s) {
  const inn = Number(s.prompt_tokens || 0);
  const out = Number(s.completion_tokens || 0);
  return `${inn.toLocaleString()} in / ${out.toLocaleString()} out`;
}
function liveTools(names) {
  if (!names || !names.length) return "";
  return names.join(", ");
}
const LIVE_PIE_COLORS = ["#76b900", "#5aa0d4", "#d4b45a", "#e07050", "#9a7ad4", "#9aa386"];
function livePie(title, map) {
  const slices = Object.entries(map || {})
    .filter(([, n]) => Number(n) > 0)
    .sort((a, b) => Number(b[1]) - Number(a[1]) || a[0].localeCompare(b[0]));
  const total = slices.reduce((sum, [, n]) => sum + Number(n), 0);
  if (!total) {
    return `<div class="pie-block"><dt>${liveEsc(title)}</dt><dd class="desc">—</dd></div>`;
  }
  let acc = 0;
  const stops = slices.map(([, n], i) => {
    const start = (acc / total) * 100;
    acc += Number(n);
    const end = (acc / total) * 100;
    return `${LIVE_PIE_COLORS[i % LIVE_PIE_COLORS.length]} ${start}% ${end}%`;
  }).join(", ");
  const legend = slices.map(([name, n], i) => {
    const pct = Math.round((Number(n) / total) * 100);
    return `<li><span class="swatch" style="background:${LIVE_PIE_COLORS[i % LIVE_PIE_COLORS.length]}"></span>${liveEsc(name)} ${pct}%</li>`;
  }).join("");
  return `<div class="pie-block">
    <dt>${liveEsc(title)}</dt>
    <dd>
      <div class="pie" style="background:conic-gradient(${stops})"></div>
      <ul class="pie-legend">${legend}</ul>
    </dd>
  </div>`;
}
function liveReply(r) {
  if (r.active) return "…";
  return r.response || "—";
}
function liveRow(session, r) {
  const kind = r.route && r.route !== session.route
    ? `${r.kind || "chat"} · ${r.route}`
    : (r.kind || "chat");
  const toolCell = liveTools(r.tool_names);
  const status = r.active ? "—" : (r.status ?? "—");
  const dur = r.active
    ? (r.streaming ? "streaming" : "in flight")
    : `${Math.round(r.duration_ms)} ms`;
  const user = r.prompt || "";
  const model = liveReply(r);
  const tok = liveTokenParts(r);
  return `<tr title="${liveEsc(r.rationale || "")} ${liveEsc(livePayload(r))} · ${liveEsc(dur)}">
    <td class="c-time">${liveEsc(liveWhen(r.finished_at || r.started_at))}</td>
    <td class="c-status">${liveEsc(String(status))}</td>
    <td class="c-kind clip" title="${liveEsc(kind)}">${liveEsc(kind)}</td>
    <td class="c-model clip" title="${liveEsc(r.selected_model)}"><code>${liveEsc(r.selected_model) || "…"}</code></td>
    <td class="c-prompt" title="${liveEsc(user)} / ${liveEsc(model)}">
      <div class="turn turn-user" title="${liveEsc(user)}">${liveEsc(user)}</div>
      <div class="turn turn-model" title="${liveEsc(model)}">${liveEsc(model)}</div>
    </td>
    <td class="c-tokens" title="${liveEsc(tok.title)}">
      <div class="turn turn-user">${liveEsc(tok.inn)}</div>
      <div class="turn turn-model">${liveEsc(tok.out)}</div>
    </td>
    <td class="c-tools clip" title="${liveEsc(toolCell)}">${liveEsc(toolCell)}</td>
    <td class="c-join clip" title="${liveEsc(r.join_reason)}"><code>${liveEsc(r.join_reason)}</code></td>
  </tr>`;
}
function liveCard(s) {
  const badge = s.active
    ? `<span class="badge on">active</span>`
    : `<span class="badge">idle</span>`;
  const rows = (s.requests || []).map((r) => liveRow(s, r)).join("")
    || `<tr><td colspan="8" class="desc">None.</td></tr>`;
  return `<section class="card session" data-id="${liveEsc(s.id)}">
    <header class="session-head">
      <h2>${badge} <span title="${liveEsc(s.started_at)}">${liveEsc(s.label)}</span></h2>
      <p class="session-meta">
        ${liveEsc(s.key_kind)} · <code>${liveEsc(s.route)}</code> · ${liveEsc(liveSessionTokens(s))}
        · ${liveEsc(liveWhen(s.last_activity_at))}
      </p>
    </header>
    <div class="counters">
      <div class="pie-block">
        <dt>Prompts</dt>
        <dd>${s.request_count || 0}</dd>
      </div>
      ${livePie("Kind", s.kinds)}
      ${livePie("Models", s.model_counts)}
      ${livePie("Tools", s.tool_counts)}
      ${livePie("Join", s.joins)}
    </div>
    <div class="table-wrap">
      <table class="data live">
        <colgroup>
          <col class="c-time">
          <col class="c-status">
          <col class="c-kind">
          <col class="c-model">
          <col class="c-prompt">
          <col class="c-tokens">
          <col class="c-tools">
          <col class="c-join">
        </colgroup>
        <thead>
          <tr>
            <th class="c-time">Time</th>
            <th class="c-status">Status</th>
            <th class="c-kind">Kind</th>
            <th class="c-model">Selected</th>
            <th class="c-prompt">Prompt</th>
            <th class="c-tokens">Tokens</th>
            <th class="c-tools">Tools</th>
            <th class="c-join">Join</th>
          </tr>
        </thead>
        <tbody>${rows}</tbody>
      </table>
    </div>
  </section>`;
}

/// Renders the live session snapshot into `root`, preserving table scroll.
function renderLiveSessions(root, live) {
  const list = (live && live.sessions) || [];
  const scrolls = {};
  root.querySelectorAll(".session .table-wrap").forEach((el) => {
    const id = el.closest(".session")?.dataset.id;
    if (id) scrolls[id] = el.scrollTop;
  });
  root.innerHTML = list.length
    ? list.map(liveCard).join("")
    : `<p class="lede">No sessions yet.</p>`;
  root.querySelectorAll(".session .table-wrap").forEach((el) => {
    const id = el.closest(".session")?.dataset.id;
    if (id != null && Object.hasOwn(scrolls, id)) el.scrollTop = scrolls[id];
  });
}
