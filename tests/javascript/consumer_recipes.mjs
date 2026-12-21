import assert from "node:assert/strict";
import { readFileSync } from "node:fs";
import { inspectBindings, runJson } from "../../examples/inspect.mjs";

// The Rust test supplies actual production CLI envelopes, not a second schema.
const fixture = JSON.parse(readFileSync(process.argv[2], "utf8"));
const realRow = () => structuredClone(fixture.bindings.result.rows.find(row => row.current));
const scope = fixture.bindings.result.scope;
const at = (row, pane) => { row.address.pane_id = pane; return row; };

function runner(change = value => value) {
  return (_executable, args, input) => {
    if (args[0] === "bindings") return change(structuredClone(fixture.bindings), "bindings");
    assert.equal(args[0], "inspect");
    const row = realRow();
    assert.deepEqual(JSON.parse(input), { address: row.address, launch_id: row.launch_id, binding_id: row.binding_id });
    return change(structuredClone(fixture.inspect), "inspect");
  };
}

const options = { attention: "/attention", socket: "/synthetic.sock" };

// `bindings` exits 1 on an incomplete answer; runJson accepts that exit only
// when acceptExit lists it.
const exitOne = [process.execPath, ["-e", "console.log(JSON.stringify({ok:1})); process.exit(1)"]];
assert.deepEqual(runJson(...exitOne, undefined, undefined, { acceptExit: [0, 1] }), { ok: 1 });
assert.throws(() => runJson(...exitOne));

const facts = inspectBindings({ ...options, run: runner() });
assert.deepEqual(facts.panes[0], fixture.inspect.result);
assert.deepEqual(facts.uncertain, []);

// An unconfirmed current row in a complete answer is reported under `uncertain`
// rather than inspected.
let inspected = false;
const unconfirmed = inspectBindings({ ...options, run: (_exe, args) => {
  if (args[0] === "inspect") inspected = true;
  const response = structuredClone(fixture.bindings);
  response.complete = true;
  response.result.rows.find(row => row.current).reader_confidence = "unconfirmed";
  return response;
} });
assert.equal(inspected, false);
assert.deepEqual(unconfirmed.panes, []);
assert.deepEqual(unconfirmed.uncertain, [{ pane_id: realRow().address.pane_id, reason: "reader_confidence_unconfirmed" }]);

assert.throws(() => inspectBindings({ ...options, run: runner((value, command) => {
  if (command === "inspect") { value.complete = false; value.result.scope_relation = "binding_changed"; }
  return value;
}) }));

inspected = false;
assert.throws(() => inspectBindings({ ...options, run: (_exe, args) => {
  if (args[0] === "inspect") inspected = true;
  return { ...fixture.bindings, complete: false };
} }));
assert.equal(inspected, false, "an incomplete answer that no diagnostic explains stops before inspection");

const conflicted = value => {
  value.complete = false;
  value.status = "findings";
  value.result.rows.push(at(realRow(), "99"));
  for (const row of value.result.rows) if (row.current) row.binding_health = "conflicted";
  value.diagnostics.push({
    code: "binding_conflict",
    message: "provider session is bound to multiple pane addresses",
    context: {
      provider: realRow().provider,
      provider_session_id: realRow().provider_session_id,
      addresses: [realRow().address.pane_id, "99"].map(pane => ({ ...scope, pane_id: pane })),
    },
  });
  return value;
};
inspected = false;
assert.throws(() => inspectBindings({ ...options, run: (_exe, args) => {
  if (args[0] === "inspect") inspected = true;
  return conflicted(structuredClone(fixture.bindings));
} }), /incomplete/);
assert.equal(inspected, false, "inspection stops on an incomplete conflicted answer");

console.log("Consumer recipes: runJson acceptExit, exact inspection, uncertain unconfirmed row and three inspection refusals passed");
