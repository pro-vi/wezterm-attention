#!/usr/bin/env node
// Bounded public discovery followed by exact address/launch/binding inspection
// of the trusted current rows; the other current rows are named, not inspected.
import { spawnSync } from "node:child_process";
import { isAbsolute, resolve } from "node:path";
import { pathToFileURL } from "node:url";

// Resource budgets only; neither timeout nor missing output means no agent.
function runCommand(executable, args, input, env) {
  if (!isAbsolute(executable)) throw new Error("executable must be absolute");
  return spawnSync(executable, args, { input, env, encoding: "utf8", timeout: 10000, maxBuffer: 8 * 1024 * 1024 });
}

export function runJson(executable, args, input, env, { acceptExit = [0], exec = runCommand } = {}) {
  const result = exec(executable, args, input, env);
  if (result.error || !acceptExit.includes(result.status)) throw new Error("command failed or was unavailable");
  try { return JSON.parse(result.stdout); } catch { throw new Error("command returned invalid JSON"); }
}

function validScope(scope) {
  return scope && typeof scope === "object" && !Array.isArray(scope)
    && Object.keys(scope).length === 2
    && /^[a-f0-9]{64}$/.test(scope.realm_id) && /^[a-f0-9]{64}$/.test(scope.incarnation_id);
}

function paneNumber(value) {
  const text = typeof value === "number" && Number.isSafeInteger(value) ? String(value) : value;
  if (typeof text !== "string" || !/^(0|[1-9][0-9]{0,19})$/.test(text)) throw new Error("pane number is not canonical");
  return text;
}

const sessionKey = row => `${row.provider}:${row.provider_session_id}`;

// A `bindings` envelope this recipe can read: an incomplete answer is allowed
// here, a truncated one is not.
function bindingsEnvelope(response) {
  return response?.schema === 1 && response.command === "bindings" && ["ok", "findings"].includes(response.status)
    && typeof response.complete === "boolean" && Array.isArray(response.diagnostics)
    && Array.isArray(response.result?.rows) && response.result.truncated === false;
}

const inScope = (address, scope) => address && address.realm_id === scope.realm_id && address.incarnation_id === scope.incarnation_id;

// Why discovery would not trust a pane's current row, most specific first;
// empty when it would.
function distrust(rows, conflicted) {
  const [row] = rows;
  return [
    ...(rows.length > 1 ? ["duplicate_current"] : []),
    ...(conflicted ? ["binding_conflict"] : []),
    ...(row.binding_health !== "valid" ? [`binding_health_${row.binding_health}`] : []),
    ...(row.reader_confidence !== "confirmed" ? [`reader_confidence_${row.reader_confidence}`] : []),
    ...(row.pane_presence !== "present" ? [`pane_presence_${row.pane_presence}`] : []),
  ];
}

function bindings(attention, socket, run = runJson, limit) {
  const args = ["bindings", "--socket", socket, "--json"];
  if (limit !== undefined) args.push("--limit", limit);
  const response = run(attention, args, undefined, undefined, { acceptExit: [0, 1] });
  if (!bindingsEnvelope(response) || !validScope(response.result.scope)) throw new Error("binding discovery is incomplete or unsupported");
  const scope = response.result.scope;
  const byPane = new Map();
  for (const row of response.result.rows) {
    if (!row || typeof row.current !== "boolean") throw new Error("binding selection is unknown");
    if (!row.current || !inScope(row.address, scope)) continue;
    if (typeof row.launch_id !== "string" || typeof row.binding_id !== "string") throw new Error("binding row is malformed");
    const pane = paneNumber(row.address.pane_id);
    if (!byPane.has(pane)) byPane.set(pane, []);
    byPane.get(pane).push(row);
  }
  const conflicted = new Set();
  for (const diagnostic of response.diagnostics) {
    const context = diagnostic?.context;
    if (diagnostic?.code === "binding_conflict" && Array.isArray(context?.addresses)) {
      const key = sessionKey(context);
      const holders = context.addresses.filter(address => inScope(address, scope)).map(address => paneNumber(address.pane_id))
        .filter(pane => (byPane.get(pane) ?? []).some(row => sessionKey(row) === key));
      for (const pane of holders) conflicted.add(pane);
    } else if (!(typeof context?.pane_id === "string" && inScope(context, scope))) {
      const root = typeof context?.state_root === "string" ? ` for ${context.state_root}` : "";
      throw new Error(`binding discovery is incomplete: ${diagnostic?.code ?? "unknown"}${root}`);
    }
  }
  if (!response.complete && !response.diagnostics.length) throw new Error("binding discovery is incomplete or unsupported");
  const current = new Map();
  const uncertain = new Map();
  for (const [pane, rows] of byPane) {
    const reasons = distrust(rows, conflicted.has(pane));
    if (reasons.length) uncertain.set(pane, { reason: reasons[0], reasons, rows });
    else current.set(pane, rows[0]);
  }
  return { scope, complete: response.complete, current, uncertain };
}

export function inspectBindings({ attention, socket, run = runJson, limit = "100" }) {
  const discovery = bindings(attention, socket, run, limit);
  if (!discovery.complete) throw new Error("binding discovery is incomplete; nothing was inspected");
  const panes = [];
  for (const row of discovery.current.values()) {
    const scope = { address: row.address, launch_id: row.launch_id, binding_id: row.binding_id };
    const response = run(attention, ["inspect", "--scope", "-", "--json"], JSON.stringify(scope));
    if (!response || response.schema !== 1 || response.command !== "inspect" || response.status !== "ok"
        || response.complete !== true || response.result?.scope_relation !== "matched") throw new Error("inspection degraded or scope changed; request a new snapshot explicitly");
    const actual = response.result.scope;
    if (!actual || actual.launch_id !== scope.launch_id || actual.binding_id !== scope.binding_id
        || actual.address?.realm_id !== scope.address.realm_id || actual.address?.incarnation_id !== scope.address.incarnation_id
        || actual.address?.pane_id !== scope.address.pane_id) throw new Error("inspection returned a different scope");
    panes.push(response.result);
  }
  const uncertain = [...discovery.uncertain].map(([pane, entry]) => ({ pane_id: pane, reason: entry.reason }));
  return { schema: 1, scope: discovery.scope, panes, uncertain };
}

if (process.argv[1] && import.meta.url === pathToFileURL(resolve(process.argv[1])).href) {
  const [attention, socket, limit] = process.argv.slice(2);
  try {
    if (!attention || !socket) throw new Error("usage: inspect.mjs ATTENTION SOCKET [LIMIT]");
    console.log(JSON.stringify(inspectBindings({ attention, socket, limit })));
  } catch (error) { console.error(error instanceof Error ? error.message : "inspection failed"); process.exitCode = 1; }
}
