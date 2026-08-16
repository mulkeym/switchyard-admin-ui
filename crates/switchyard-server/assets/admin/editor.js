/* SPDX-FileCopyrightText: Copyright (c) 2026 NVIDIA CORPORATION & AFFILIATES. All rights reserved. */
/* SPDX-License-Identifier: Apache-2.0 */

function emptyDocument() {
  return { schema_version: 1, llm_clients: {}, targets: {}, routes: {} };
}

function quoteToml(value) {
  return JSON.stringify(String(value));
}

function encodeTomlValue(value) {
  if (value === null || value === undefined || value === "") return null;
  if (typeof value === "boolean") return value ? "true" : "false";
  if (typeof value === "number") return Number.isFinite(value) ? String(value) : null;
  if (Array.isArray(value)) return "[ " + value.map((item) => typeof item === "number" ? String(item) : quoteToml(item)).join(", ") + " ]";
  if (typeof value === "object") return quoteToml(JSON.stringify(value));
  return quoteToml(value);
}

function writeTable(lines, header, fields) {
  const entries = Object.entries(fields).filter(([, value]) => value !== null && value !== undefined && value !== "");
  if (!entries.length && header.startsWith("[")) return;
  lines.push(header);
  for (const [key, value] of entries) {
    const encoded = encodeTomlValue(value);
    if (encoded !== null) lines.push(`${key} = ${encoded}`);
  }
  lines.push("");
}

function documentToToml(doc) {
  const lines = [`schema_version = ${Number(doc.schema_version) || 1}`, ""];
  for (const [name, client] of Object.entries(doc.llm_clients || {})) {
    const extra = client.extra_headers && Object.keys(client.extra_headers).length
      ? client.extra_headers
      : null;
    writeTable(lines, `[llm_clients.${name}]`, {
      format: client.format,
      base_url: client.base_url,
      api_key_env: client.api_key_env || null,
      max_retries: client.max_retries === "" || client.max_retries === undefined ? null : Number(client.max_retries),
      extra_headers: extra ? undefined : null,
    });
    if (extra) {
      lines.pop();
      lines.push("extra_headers = { " + Object.entries(extra).map(([k, v]) => `${k} = ${quoteToml(v)}`).join(", ") + " }");
      lines.push("");
    }
  }
  if (!Object.keys(doc.targets || {}).length) {
    lines.push("[targets]", "");
  }
  for (const [name, target] of Object.entries(doc.targets || {})) {
    writeTable(lines, `[targets.${name}]`, {
      id: target.id,
      llm_client: target.llm_client,
    });
    if (target.extra_body && typeof target.extra_body === "object" && Object.keys(target.extra_body).length) {
      lines.pop();
      lines.push("extra_body = { " + Object.entries(target.extra_body).map(([key, value]) => `${key} = ${encodeTomlValue(value)}`).join(", ") + " }");
      lines.push("");
    }
  }
  for (const [name, route] of Object.entries(doc.routes || {})) {
    const common = {
      id: route.id,
      type: route.type,
      context_window: route.context_window === "" || route.context_window == null ? null : Number(route.context_window),
      tool_calling: boolOrNull(route.tool_calling),
      reasoning: boolOrNull(route.reasoning),
    };
    const fields = Object.assign({}, common, routeFields(route));
    writeTable(lines, `[routes.${name}]`, fields);
    if (route.type === "llm_classifier" && route.mode === "escalation" && route.escalation) {
      writeTable(lines, `[routes.${name}.escalation]`, {
        confirmations: numOrNull(route.escalation.confirmations),
        recent_turn_window: numOrNull(route.escalation.recent_turn_window),
        window_message_chars: numOrNull(route.escalation.window_message_chars),
      });
    }
    if (route.type === "llm_classifier" && route.mode === "custom" && route.policy) {
      writeTable(lines, `[routes.${name}.policy]`, {
        type: "target_selector",
        selector: route.policy.selector,
      });
    }
    if (route.type === "stage_router") {
      if (route.handoff_notes && route.handoff_notes.escalation_note) {
        writeTable(lines, `[routes.${name}.handoff_notes]`, {
          escalation_note: route.handoff_notes.escalation_note,
          deescalation_note: route.handoff_notes.deescalation_note || null,
          only_on_wrong_signal_escalation: boolOrNull(route.handoff_notes.only_on_wrong_signal_escalation),
        });
      }
      if (route.classifier && route.classifier.target) {
        writeTable(lines, `[routes.${name}.classifier]`, {
          target: route.classifier.target,
          base_threshold: numOrNull(route.classifier.base_threshold),
          threshold_step: numOrNull(route.classifier.threshold_step),
          session_affinity: boolOrNull(route.classifier.session_affinity),
          message_hash_fallback: boolOrNull(route.classifier.message_hash_fallback),
          recent_turn_window: numOrNull(route.classifier.recent_turn_window),
          prompt: route.classifier.prompt || null,
          max_output_tokens: numOrNull(route.classifier.max_output_tokens),
        });
      }
    }
  }
  return lines.join("\n").replace(/\n{3,}/g, "\n\n");
}

function routeFields(route) {
  switch (route.type) {
    case "passthrough":
      return { target: route.target };
    case "random":
      return {
        targets: splitList(route.targets),
        weights: route.weights ? splitList(route.weights).map(Number) : null,
        seed: numOrNull(route.seed),
        session_affinity: boolOrNull(route.session_affinity),
        message_hash_fallback: boolOrNull(route.message_hash_fallback),
      };
    case "llm_classifier":
      return classifierFields(route);
    case "stage_router":
      return {
        capable_target: route.capable_target,
        efficient_target: route.efficient_target,
        picker: route.picker,
        confidence_threshold: numOrNull(route.confidence_threshold),
        recent_turn_window: numOrNull(route.recent_turn_window),
        capable_system_prompt: route.capable_system_prompt || null,
        efficient_system_prompt: route.efficient_system_prompt || null,
      };
    default:
      return {};
  }
}

function classifierFields(route) {
  const shared = {
    mode: route.mode || "capability",
    classifier_target: route.classifier_target,
    prompt: route.prompt || null,
    max_output_tokens: numOrNull(route.max_output_tokens),
  };
  if (route.mode === "custom") {
    return Object.assign(shared, {
      targets: splitList(route.targets),
      default_target: route.default_target,
      response_schema: route.response_schema,
      session_affinity: boolOrNull(route.session_affinity),
      message_hash_fallback: boolOrNull(route.message_hash_fallback),
      recent_turn_window: numOrNull(route.recent_turn_window),
    });
  }
  return Object.assign(shared, {
    strong_target: route.strong_target,
    weak_target: route.weak_target,
    base_threshold: route.mode === "escalation" ? null : numOrNull(route.base_threshold),
    threshold_step: route.mode === "escalation" ? null : numOrNull(route.threshold_step),
    session_affinity: route.mode === "escalation" ? null : boolOrNull(route.session_affinity),
    message_hash_fallback: route.mode === "escalation" ? null : boolOrNull(route.message_hash_fallback),
    recent_turn_window: route.mode === "escalation" ? null : numOrNull(route.recent_turn_window),
  });
}

function splitList(value) {
  if (Array.isArray(value)) return value;
  if (!value) return [];
  return String(value).split(",").map((part) => part.trim()).filter(Boolean);
}

function numOrNull(value) {
  if (value === "" || value === undefined || value === null) return null;
  const number = Number(value);
  return Number.isFinite(number) ? number : null;
}

function boolOrNull(value) {
  if (value === true || value === "true") return true;
  if (value === false || value === "false") return false;
  return null;
}

function parseToml(text) {
  const doc = emptyDocument();
  let current = null;
  const lines = text.replace(/\r\n/g, "\n").split("\n");
  for (let i = 0; i < lines.length; i += 1) {
    let line = lines[i].trim();
    if (!line || line.startsWith("#")) continue;
    const table = line.match(/^\[([^\]]+)\]$/);
    if (table) {
      current = openTable(doc, table[1]);
      continue;
    }
    const eq = line.indexOf("=");
    if (eq < 0 || !current) continue;
    const key = line.slice(0, eq).trim();
    let raw = line.slice(eq + 1).trim();
    if (raw.startsWith('"""')) {
      const chunk = [raw.slice(3)];
      if (!raw.endsWith('"""') || raw.length === 3) {
        i += 1;
        while (i < lines.length && !lines[i].includes('"""')) {
          chunk.push(lines[i]);
          i += 1;
        }
        if (i < lines.length) chunk.push(lines[i].replace(/"""$/, ""));
      } else {
        chunk[0] = raw.slice(3, -3);
      }
      current[key] = chunk.join("\n");
      continue;
    }
    current[key] = parseTomlScalar(raw);
  }
  return doc;
}

function openTable(doc, path) {
  const parts = path.split(".");
  if (parts[0] === "llm_clients") {
    doc.llm_clients[parts[1]] ||= {};
    return doc.llm_clients[parts[1]];
  }
  if (parts[0] === "targets") {
    if (parts.length === 1) return doc.targets;
    doc.targets[parts[1]] ||= {};
    return doc.targets[parts[1]];
  }
  if (parts[0] === "routes") {
    const route = doc.routes[parts[1]] ||= { type: "passthrough" };
    if (parts.length === 2) return route;
    route[parts[2]] ||= {};
    return route[parts[2]];
  }
  return doc;
}

function parseTomlScalar(raw) {
  if (raw === "true") return true;
  if (raw === "false") return false;
  if (/^-?\d+(\.\d+)?$/.test(raw)) return Number(raw);
  if (raw.startsWith("[")) {
    return raw.slice(1, -1).split(",").map((part) => parseTomlScalar(part.trim())).filter((part) => part !== "");
  }
  if (raw.startsWith("{")) {
    const obj = {};
    raw.slice(1, -1).split(",").forEach((part) => {
      const idx = part.indexOf("=");
      if (idx > 0) obj[part.slice(0, idx).trim()] = parseTomlScalar(part.slice(idx + 1).trim());
    });
    return obj;
  }
  if ((raw.startsWith('"') && raw.endsWith('"')) || (raw.startsWith("'") && raw.endsWith("'"))) {
    try { return JSON.parse(raw.startsWith("'") ? `"${raw.slice(1, -1)}"` : raw); } catch { return raw.slice(1, -1); }
  }
  return raw;
}
