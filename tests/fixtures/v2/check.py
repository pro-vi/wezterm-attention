#!/usr/bin/env python3
"""Independent standard-library checker for the shared v2 protocol fixture."""

from __future__ import annotations

import argparse
import copy
import hashlib
import json
import re
import sys
from pathlib import Path
from typing import Any


HERE = Path(__file__).resolve().parent
ROOT = HERE.parents[2]
MANIFEST_PATH = ROOT / "protocol" / "v2.json"
FIXTURE_PATH = HERE / "protocol-cases.json"

HEX64 = re.compile(r"^[0-9a-f]{64}$")
UUID = re.compile(
    r"^[0-9a-f]{8}-[0-9a-f]{4}-[0-9a-f]{4}-[0-9a-f]{4}-[0-9a-f]{12}$"
)
DECIMAL_NS20 = re.compile(r"^[0-9]{20}$")
CANONICAL_DECIMAL = re.compile(r"^(0|[1-9][0-9]*)$")
HOLD_ANSWER = re.compile(r"[a-z][a-z0-9_]*")
HOLD_NAME = re.compile(r"[a-z][a-z0-9_-]*")


class InvalidRecord(ValueError):
    pass


def load_json(path: Path) -> Any:
    with path.open("r", encoding="utf-8") as handle:
        return json.load(handle)


def enum_set(manifest: dict[str, Any], name: str) -> set[str]:
    return set(manifest["enums"][name])


def is_control(char: str) -> bool:
    # C0, DEL and C1: the characters Rust's char::is_control rejects. A C1
    # character such as U+009B is a terminal control sequence on its own.
    code = ord(char)
    return code < 32 or 127 <= code <= 159


def is_safe_text(value: Any, maximum: int) -> bool:
    return (
        isinstance(value, str)
        and 0 < len(value.encode("utf-8")) <= maximum
        and not any(is_control(char) for char in value)
    )


def validate_address(value: Any, manifest: dict[str, Any]) -> None:
    if not isinstance(value, dict) or set(value) != {
        "realm_id",
        "incarnation_id",
        "pane_id",
    }:
        raise InvalidRecord("address must contain exactly realm_id, incarnation_id, pane_id")
    if not isinstance(value["realm_id"], str) or not HEX64.fullmatch(value["realm_id"]):
        raise InvalidRecord("invalid realm_id")
    if not isinstance(value["incarnation_id"], str) or not HEX64.fullmatch(
        value["incarnation_id"]
    ):
        raise InvalidRecord("invalid incarnation_id")
    pane_id = value["pane_id"]
    if (
        not isinstance(pane_id, str)
        or not CANONICAL_DECIMAL.fullmatch(pane_id)
        or len(pane_id) > manifest["limits"]["pane_id_max_digits"]
    ):
        raise InvalidRecord("invalid pane_id")


def validate_target(value: Any) -> None:
    if not isinstance(value, dict) or value.get("kind") not in {"binding", "launch"}:
        raise InvalidRecord("invalid activity target")
    if value["kind"] == "launch":
        if set(value) != {"kind"}:
            raise InvalidRecord("launch target has extra fields")
        return
    if set(value) != {"kind", "binding_id"} or not HEX64.fullmatch(
        str(value.get("binding_id", ""))
    ):
        raise InvalidRecord("invalid binding target")


def _check(condition: bool, message: str) -> None:
    if not condition:
        raise InvalidRecord(message)


def _validate_hold_note(value: Any, manifest: dict[str, Any], _kind: str | None) -> None:
    validate_shape(value, manifest["lifecycle_shapes"]["hold_note"], manifest, None)
    xor = (value.get("hold") is True and "quiet" not in value) or (
        value.get("quiet") is True and "hold" not in value
    )
    _check(xor and bool(HOLD_ANSWER.fullmatch(value["answer"])), "invalid hold note")


def _validate_hold_notes(value: Any, manifest: dict[str, Any], _kind: str | None) -> None:
    _check(isinstance(value, dict) and bool(value), "invalid hold notes")
    limit = manifest["limits"]["safe_label_max_bytes"]
    for name, note in value.items():
        _check(is_safe_text(name, limit) and bool(HOLD_NAME.fullmatch(name)), "invalid hold name")
        _validate_hold_note(note, manifest, None)


def _validate_hold_checks(value: Any, manifest: dict[str, Any], _kind: str | None) -> None:
    _check(isinstance(value, list), "invalid check array")
    shape = manifest["lifecycle_shapes"]["hold_check_outcome"]
    for check in value:
        validate_shape(check, shape, manifest, None)
        bypassed = check["stage"] == "not_dispatched"
        _check(
            bool(HOLD_NAME.fullmatch(check["name"]))
            and bypassed == ("reason" in check)
            and bypassed == ("check_id" not in check)
            and not (bypassed and check["elapsed_ms"] != 0)
            and not ((bypassed or check["stage"] == "not_started") and "exit_code" in check)
            and not (check["stage"] == "completed" and check.get("exit_code") != 0)
            and not ("note" in check and (check["stage"] != "completed" or check.get("exit_code") != 0)),
            "invalid check outcome",
        )


def _validate_turn_end(value: Any, manifest: dict[str, Any], _kind: str | None) -> None:
    validate_shape(value, manifest["lifecycle_shapes"]["turn_end"], manifest, None)
    names = [check["name"] for check in value["hold_checks"]]
    held = any(check.get("note", {}).get("hold") is True for check in value["hold_checks"])
    _check(len(names) == len(set(names)), "duplicate check name")
    if value["status"] == "unconfirmed":
        _check("held" not in value, "unconfirmed hold claim")
    else:
        _check(value.get("held") is (value["status"] == "recorded" and held), "hold state disagrees")


def _validate_actor(value: Any, manifest: dict[str, Any], _kind: str | None) -> None:
    _check(isinstance(value, dict) and value.get("kind") in {"lead", "child"}, "invalid actor")
    validate_shape(value, manifest["lifecycle_shapes"][value["kind"]], manifest, value["kind"])


def _validate_observations(value: Any, manifest: dict[str, Any], _kind: str | None) -> None:
    _check(
        isinstance(value, list) and len(value) <= manifest["limits"]["lifecycle_pool_max_count"],
        "invalid observation array",
    )
    variants = manifest["lifecycle_variants"]
    for item in value:
        _check(isinstance(item, dict) and item.get("kind") in variants, "invalid observation kind")
        validate_shape(item, variants[item["kind"]], manifest, item["kind"])


def _shape_array(shape_name: str, max_key: str | None, message: str) -> Any:
    def check(value: Any, manifest: dict[str, Any], _kind: str | None) -> None:
        _check(isinstance(value, list) and (max_key is None or len(value) <= manifest["limits"][max_key]), message)
        shape = manifest["lifecycle_shapes"][shape_name]
        for item in value:
            validate_shape(item, shape, manifest, None)
    return check


def _pred(fn: Any, message: str) -> Any:
    return lambda value, manifest, kind: _check(bool(fn(value, manifest, kind)), message)


FIELD_VALIDATORS: dict[str, Any] = {
    "hold_note": _validate_hold_note,
    "hold_notes": _validate_hold_notes,
    "hold_check_array": _validate_hold_checks,
    "turn_end": _validate_turn_end,
    "lifecycle_actor": _validate_actor,
    "observation_array": _validate_observations,
    "pane_address": lambda v, m, _k: validate_address(v, m),
    "activity_target": lambda v, _m, _k: validate_target(v),
    "child_presence_entries": _shape_array("child_presence_entry", None, "live children must be an array"),
    "prompt_answers": _shape_array("prompt_answer", "lifecycle_pool_max_count", "invalid prompt answers"),
    "record_kind": _pred(lambda v, _m, k: v == k, "record kind mismatch"),
    "record_schema": _pred(lambda v, m, _k: v == m["record_schema"], "record schema mismatch"),
    "wire_version": _pred(lambda v, m, _k: v == m["wire_version"], "wire version mismatch"),
    "subagent_ttl_ms": _pred(lambda v, m, _k: v == m["limits"]["subagent_ttl_ms"], "invalid subagent ttl"),
    "boolean": _pred(lambda v, _m, _k: isinstance(v, bool), "invalid boolean"),
    "absolute_path": _pred(lambda v, m, _k: is_safe_text(v, m["limits"]["path_max_bytes"]) and v.startswith("/"), "invalid absolute path"),
    "canonical_decimal": _pred(lambda v, m, _k: isinstance(v, str) and CANONICAL_DECIMAL.fullmatch(v) and len(v) <= m["limits"]["canonical_decimal_max_digits"], "invalid canonical decimal"),
    "child_agent_ids": _pred(lambda v, m, _k: isinstance(v, list) and all(is_safe_text(i, m["limits"]["safe_label_max_bytes"]) for i in v), "invalid child agent ids"),
    **{t: (lambda v, m, _k, s=s: validate_shape(v, m["lifecycle_shapes"][s], m, None)) for t, s in (
        ("lifecycle_pools", "pools"), ("observation_pool", "pool"), ("native_correlation", "correlation"),
        ("child_parent_clear", "child_parent_clear"), ("child_lifetime_end", "child_lifetime_end"),
        ("prompt_reference", "prompt_reference"), ("unseen_stop", "unseen_stop"),
    )},
    **{t: _pred(lambda v, _m, _k, p=p: isinstance(v, str) and p.fullmatch(v), f"invalid {t}") for t, p in (
        ("decimal_ns20", DECIMAL_NS20), ("monotonic_ns20", DECIMAL_NS20), ("unix_ns20", DECIMAL_NS20),
        ("hex64", HEX64), ("uuid", UUID),
    )},
    **{t: _pred(lambda v, m, _k, lim=lim: is_safe_text(v, m["limits"][lim]), msg) for t, lim, msg in (
        ("safe_label", "safe_label_max_bytes", "invalid safe label"),
        ("model", "model_max_bytes", "invalid model"),
        ("writer_version", "writer_version_max_bytes", "invalid writer version"),
    )},
    **{t: _pred(lambda v, m, _k, e=e: isinstance(v, str) and v in enum_set(m, e), msg) for t, e, msg in (
        ("provider", "providers", "invalid provider"),
        ("subagent_provider", "subagent_providers", "invalid subagent provider"),
        ("subagent_status", "subagent_statuses", "invalid subagent status"),
        ("activity_type", "activity_types", "invalid activity type"),
        ("end_reason", "end_reasons", "invalid end reason"),
        ("child_presence_event", "child_presence_events", "invalid child last event"),
        ("child_presence_status", "child_presence_statuses", "invalid child status"),
    )},
    **{t: _pred(lambda v, m, _k, lo=lo, hi=hi: type(v) is int and lo <= v <= (m["limits"][hi] if isinstance(hi, str) else hi), msg) for t, lo, hi, msg in (
        ("unsigned_integer", 0, 2**64 - 1, "invalid unsigned integer"),
        ("exit_code", -(2**31), 2**31 - 1, "invalid exit code"),
        ("nonnegative_integer", 0, "frame_max", "invalid nonnegative integer"),
        ("positive_integer", 1, "ttl_ms_max", "invalid positive integer"),
    )},
}


def validate_typed_field(
    field_type: str,
    value: Any,
    manifest: dict[str, Any],
    expected_kind: str | None,
) -> None:
    if validator := FIELD_VALIDATORS.get(field_type):
        validator(value, manifest, expected_kind)
    elif field_type in manifest.get("lifecycle_enums", {}):
        _check(isinstance(value, str) and value in manifest["lifecycle_enums"][field_type], "unsupported lifecycle enum")
    else:
        raise InvalidRecord(f"manifest names unsupported field type {field_type!r}")


def validate_shape(
    value: Any,
    spec: dict[str, Any],
    manifest: dict[str, Any],
    expected_kind: str | None,
) -> None:
    if not isinstance(value, dict):
        raise InvalidRecord("value must be an object")
    required = set(spec["required"])
    allowed = required | set(spec["optional"])
    if not required.issubset(value):
        raise InvalidRecord("missing required field")
    if not set(value).issubset(allowed):
        raise InvalidRecord("unknown field")
    for field, field_value in value.items():
        validate_typed_field(spec["types"][field], field_value, manifest, expected_kind)


def parse_wire(value: Any, manifest: dict[str, Any]) -> str:
    if isinstance(value, dict) and isinstance(value.get("wire"), int):
        if value["wire"] > manifest["wire_version"]:
            return "future_schema"
    try:
        validate_shape(value, manifest["wire"], manifest, None)
    except InvalidRecord:
        return "record_invalid"
    return "valid"


LIFECYCLE_SNAPSHOT_KINDS = ("lifecycle_snapshot", "child_lifecycle_snapshot")


def parse_record(value: Any, manifest: dict[str, Any]) -> str:
    if not isinstance(value, dict):
        return "record_invalid"
    schema = value.get("schema")
    if value.get("kind") in LIFECYCLE_SNAPSHOT_KINDS and (type(schema) is not int or not 0 <= schema < 2**64):
        return "record_invalid"
    if isinstance(schema, int) and schema > manifest["record_schema"]:
        return "future_schema"
    kind = value.get("kind")
    spec = manifest["records"].get(kind) if isinstance(kind, str) else None
    if spec is None:
        return "record_invalid"
    try:
        validate_shape(value, spec, manifest, kind)
        if kind == "activity" and "hold_notes" in value:
            quiet = all(note.get("quiet") is True for note in value["hold_notes"].values())
            if value["target"]["kind"] != "binding" or not (
                (value["type"] == "stop" and (value["source"] == "claude" or (value["source"] in {"codex", "agy"} and quiet)))
                or (value["type"] == "thinking" and quiet and value["source"] in {"claude", "codex", "agy"})
            ):
                raise InvalidRecord("hold notes require a binding stop, or a quiet note on Claude, Codex or Agy thinking")
        if kind == "activity" and "unseen_stop" in value and (
            value["target"]["kind"] != "binding"
            or (value["type"] != "thinking" and not any(
                note.get("quiet") is True for note in value.get("hold_notes", {}).values()
            ))
        ):
            raise InvalidRecord("an unseen stop is kept only under a quiet activity or a thinking")
        if kind in LIFECYCLE_SNAPSHOT_KINDS:
            validate_lifecycle(value, manifest)
        if kind == "child_presence_set":
            validate_child_presence_set(value)
    except InvalidRecord:
        return "record_invalid"
    if kind == "subagent_presence" and hashlib.sha256(
        value["agent_id"].encode("utf-8")
    ).hexdigest() != value["agent_key"]:
        return "record_invalid"
    if kind == "review" and hashlib.sha256(value["owner_id"].encode("utf-8")).hexdigest() != value[
        "owner_key"
    ]:
        return "record_invalid"
    if kind in ("claim", "host") and not claim_owner_is_whole(value):
        return "record_invalid"
    return "valid"


def validate_child_presence_set(value: dict[str, Any]) -> None:
    """One entry per child in the live set, and one per child a parent stop removed."""
    live = [child["agent_id"] for child in value["live"]]
    if len(live) != len(set(live)):
        raise InvalidRecord("a child appears twice in the live set")
    removed = value.get("parent_clear", {}).get("removed", [])
    if len(removed) != len(set(removed)):
        raise InvalidRecord("a child appears twice among those a parent stop removed")


CLAIM_OWNER_FIELDS = ("owner_pid", "owner_started_sec", "owner_started_usec", "owner_boot_session_id")


def claim_owner_is_whole(value: dict[str, Any]) -> bool:
    """A claim or a host record names its owning process with all four owner fields or none."""
    present = [field for field in CLAIM_OWNER_FIELDS if field in value]
    if not present:
        return True
    if len(present) != len(CLAIM_OWNER_FIELDS):
        return False
    return (
        0 < int(value["owner_pid"]) <= 2**31 - 1
        and int(value["owner_started_sec"]) < 2**64
        and int(value["owner_started_usec"]) < 1_000_000
    )


def compact_size(value: Any) -> int:
    return len(json.dumps(value, ensure_ascii=False, separators=(",", ":")).encode("utf-8"))


def validate_lifecycle(value: dict[str, Any], manifest: dict[str, Any]) -> None:
    if type(value["schema"]) is not int:
        raise InvalidRecord("lifecycle schema must be an integer")
    limits = manifest["limits"]
    keys: set[tuple[Any, ...]] = set()
    ids: set[str] = set()
    for name, pool in value["pools"].items():
        if compact_size(pool) > limits["lifecycle_pool_max_bytes"]:
            raise InvalidRecord("pool byte bound")
        prior: tuple[str, str] | None = None
        for item in pool["observations"]:
            kind, actor, correlation = item["kind"], item["actor"], item.get("correlation", {})
            if item["source_event"] not in manifest["lifecycle_sources"].get(value["provider"], {}).get(kind, []):
                raise InvalidRecord("unsupported native source")
            if "mcp_server_name" in correlation and kind not in {"elicitation_requested", "elicitation_action_selected"}:
                raise InvalidRecord("unexpected MCP namespace")
            if kind in {"tool_preflight", "tool_result", "approval_requested", "automatic_denial"}:
                namespace = "tool_call_id"
            elif kind in {"elicitation_requested", "elicitation_action_selected"}:
                namespace = "elicitation_id"
            else:
                namespace = "message_id" if "message_id" in correlation else "turn_id"
            if namespace not in correlation:
                namespace = "observation_id"
            key = (kind, actor["kind"], actor.get("agent_id"), namespace, correlation.get(namespace, item["observation_id"]), correlation.get("turn_id"), correlation.get("mcp_server_name"))
            if "elicitation_id" in correlation and "mcp_server_name" not in correlation:
                raise InvalidRecord("elicitation namespace is missing")
            order = (item["observed_mono_ns"], item["observation_id"])
            if key in keys or item["observation_id"] in ids or (prior and prior > order):
                raise InvalidRecord("duplicate or unordered observation")
            keys.add(key)
            ids.add(item["observation_id"])
            prior = order
            request = kind in {"approval_requested", "automatic_denial", "elicitation_requested", "elicitation_action_selected", "notice"}
            if kind in {"tool_preflight", "tool_result"}:
                request = item["tool_class"] != "generic"
                entry = manifest["tool_classification"].get(value["provider"], {}).get(item["tool_name"])
                expected = (entry["tool_class"], entry.get("question_mode")) if entry else ("generic", None)
                if (item["tool_class"], item.get("question_mode")) != expected:
                    raise InvalidRecord("tool classification mismatch")
                if item.get("question_mode") == "nonblocking":
                    if actor["kind"] != "lead":
                        raise InvalidRecord("async question is root only")
                    if kind == "tool_result" and (item["source_event"] != "PostToolUse" or item["result_surface"] != "post_hook" or item.get("is_error") is True or item.get("interrupted") is True):
                        raise InvalidRecord("invalid publication result")
            native = {key: field for key, field in item.items() if key != "turn_end"}
            if compact_size(native) > limits["lifecycle_native_observation_max_bytes"]:
                raise InvalidRecord("native observation bound")
            if "turn_end" in item:
                end = item["turn_end"]
                sources = manifest["turn_end_sources"].get(value["provider"], {}).get(kind, [])
                if (actor["kind"] != "lead" or item["source_event"] not in sources
                    or compact_size(item) - compact_size(native) > limits["lifecycle_envelope_max_bytes"]
                    or any("note" in check and (item["source_event"] != "Stop"
                        or kind != "response_finished"
                        or (check["note"].get("hold") and value["provider"] != "claude")
                        or (check["note"].get("quiet") and value["provider"] not in {"claude", "codex", "agy"}))
                        for check in end["hold_checks"])):
                    raise InvalidRecord("invalid annotated turn end")
            if name != ("requests" if request else "general") or compact_size(item) > limits["lifecycle_observation_max_bytes"]:
                raise InvalidRecord("observation membership or bound")
            if item["observed_mono_ns"] <= pool.get("retention_floor_mono_ns", ""):
                raise InvalidRecord("observation below pool floor")
            if value["kind"] == "child_lifecycle_snapshot" and actor["kind"] != "child":
                raise InvalidRecord("the children's snapshot holds only children's observations")
            if actor["kind"] == "child" and (value["provider"] == "pi" or hashlib.sha256(actor["agent_id"].encode("utf-8")).hexdigest() != actor["agent_key"]):
                raise InvalidRecord("child identity mismatch")
    size = compact_size(value) + 1
    envelope = size - sum(compact_size(pool) for pool in value["pools"].values())
    if size > limits["lifecycle_max_json_bytes"] or envelope > limits["lifecycle_envelope_max_bytes"]:
        raise InvalidRecord("snapshot byte bound")


def assign_path(value: dict[str, Any], dotted: str, replacement: Any) -> None:
    parts = dotted.split(".")
    cursor: Any = value
    for part in parts[:-1]:
        if isinstance(cursor, list):
            cursor = cursor[int(part)]
        else:
            nested = cursor.get(part)
            if not isinstance(nested, (dict, list)):
                nested = {}
                cursor[part] = nested
            cursor = nested
    last = parts[-1]
    if isinstance(cursor, list):
        cursor[int(last)] = copy.deepcopy(replacement)
    else:
        cursor[last] = copy.deepcopy(replacement)


def remove_path(value: dict[str, Any], dotted: str) -> None:
    parts = dotted.split(".")
    cursor: Any = value
    for part in parts[:-1]:
        if isinstance(cursor, list):
            cursor = cursor[int(part)]
        elif isinstance(cursor, dict) and part in cursor:
            cursor = cursor[part]
        else:
            return
    if isinstance(cursor, dict):
        cursor.pop(parts[-1], None)


def expand_lifecycle_cases(
    lifecycle: dict[str, Any],
) -> list[tuple[dict[str, Any], dict[str, Any]]]:
    snapshot_defaults = lifecycle["snapshot_defaults"]
    observation_defaults = lifecycle["observation_defaults"]
    by_id: dict[str, dict[str, Any]] = {}
    expanded: list[tuple[dict[str, Any], dict[str, Any]]] = []
    for case in lifecycle["cases"]:
        cid = case["id"]
        assert cid not in by_id, f"duplicate lifecycle fixture id: {cid}"
        if "base" in case:
            assert not any(
                key in case for key in ("kind", "schema", "provider", "requests", "general")
            ), cid
            value = copy.deepcopy(by_id[case["base"]])
        else:
            value = copy.deepcopy(snapshot_defaults)
            for field in ("kind", "schema", "provider"):
                if field in case:
                    value[field] = copy.deepcopy(case[field])
            for pool_name in ("requests", "general"):
                if pool_name in case:
                    value["pools"][pool_name]["observations"] = [
                        {**copy.deepcopy(observation_defaults), **copy.deepcopy(obs)}
                        for obs in case[pool_name]
                    ]
        for dotted, replacement in case.get("patch", {}).items():
            assert replacement is not None, f"use set_null instead of null patch at {cid}.{dotted}"
            assign_path(value, dotted, replacement)
        for dotted in case.get("remove", []):
            remove_path(value, dotted)
        for dotted in case.get("set_null", []):
            assign_path(value, dotted, None)
        by_id[cid] = value
        expanded.append((case, value))
    return expanded


def case_value(case: dict[str, Any], fixture: dict[str, Any]) -> Any:
    if "raw" in case:
        value = json.loads(case["raw"])
    elif "value" in case:
        value = copy.deepcopy(case["value"])
    elif case["parser"] == "wire":
        value = copy.deepcopy(fixture["wire_sample"])
    else:
        value = copy.deepcopy(fixture["record_samples"][case["sample"]])
    if isinstance(value, dict):
        for dotted, replacement in case.get("patch", {}).items():
            assign_path(value, dotted, replacement)
        for dotted, repeated in case.get("repeat_patch", {}).items():
            assign_path(
                value,
                dotted,
                repeated.get("prefix", "") + repeated["text"] * repeated["count"],
            )
        for dotted in case.get("remove", []):
            remove_path(value, dotted)
    return value


def ends_binding(end: dict[str, Any], binding: dict[str, Any]) -> bool:
    """An end ends the binding event it names, or any binding it was observed at or after."""
    named = "binding_event_id" in end and end["binding_event_id"] == binding["event_id"]
    return named or end["observed_mono_ns"] >= binding["observed_mono_ns"]


UNCERTAIN_COVERAGE = {"invalid", "unsupported", "unavailable"}


def patched(sample: dict[str, Any], patch: dict[str, Any]) -> dict[str, Any]:
    value = copy.deepcopy(sample)
    value.update(copy.deepcopy(patch))
    return value


def children_facet(case: dict[str, Any], fixture: dict[str, Any], manifest: dict[str, Any]) -> dict[str, Any]:
    """The children a tab shows for one coverage row, decided independently of both readers."""
    samples = fixture["record_samples"]
    binding = patched(samples["binding"], case["binding"])
    if case["end"] == "absent":
        end, end_status = None, "missing"
    elif case["end"] == "unavailable":
        end, end_status = None, "unavailable"
    else:
        end = patched(samples["binding_end"], case["end"])
        end_status = parse_record(end, manifest)
        if end_status != "valid":
            end = None
    children = case["children"]
    if children == "absent":
        read, status = None, "missing"
    elif children == "unavailable":
        # The plugin keeps the set it read last and counts it again when the
        # file cannot be read now; inspect has no earlier read.
        previous = case.get("previous_children")
        if previous is None:
            read, status = None, "unavailable"
        else:
            read, status = patched(samples["child_presence_set"], previous), "valid"
    else:
        read = patched(samples["child_presence_set"], children)
        status = parse_record(read, manifest)
    facet = {"count": 0, "waiting": 0}
    if end is not None and ends_binding(end, binding):
        facet["coverage"] = "ended"
    elif binding["provider"] not in enum_set(manifest, "subagent_providers"):
        facet["coverage"] = "none"
    # Which children count depends on the end, so an end that could not be
    # read leaves the count unknown.
    elif end_status == "unavailable":
        facet["coverage"] = "unavailable"
    elif end_status == "future_schema":
        facet["coverage"] = "unsupported"
    elif end_status not in ("valid", "missing"):
        facet["coverage"] = "invalid"
    elif status == "missing":
        facet["coverage"] = "known"
    elif status == "unavailable":
        facet["coverage"] = "unavailable"
    elif status == "future_schema":
        facet["coverage"] = "unsupported"
    elif status != "valid" or read["provider"] != binding["provider"]:
        facet["coverage"] = "invalid"
    else:
        facet["coverage"] = "known"
        # A set that has not applied the binding's end was written before it.
        applied = end is None or read.get("lifetime_end", {}).get("event_id") == end["event_id"]
        for child in read["live"] if applied else []:
            facet["count"] += 1
            facet["waiting"] += child["status"] == "waiting"
    if facet["count"] > 0:
        facet["renders"] = f"+{facet['count']}"
    elif facet["coverage"] in UNCERTAIN_COVERAGE:
        facet["renders"] = "+?"
    else:
        facet["renders"] = ""
    return facet


def check_path_identity(path: str, record: dict[str, Any]) -> None:
    parts = Path(path).parts
    kind = record["kind"]
    address = record.get("address")
    if kind == "realm":
        if parts[-2] != record["realm_id"]:
            raise InvalidRecord("realm path mismatch")
        return
    if kind == "incarnation":
        if parts[-2] != record["incarnation_id"] or parts[-4] != record["realm_id"]:
            raise InvalidRecord("incarnation path mismatch")
        return
    if isinstance(address, dict):
        if (
            parts[2] != address["realm_id"]
            or parts[4] != address["incarnation_id"]
            or parts[6] != address["pane_id"]
        ):
            raise InvalidRecord("pane address path mismatch")
    if "launch_id" in record and "launches" in parts:
        launch_index = parts.index("launches") + 1
        if parts[launch_index] != record["launch_id"]:
            raise InvalidRecord("launch path mismatch")
    if "binding_id" in record and "bindings" in parts:
        binding_index = parts.index("bindings") + 1
        if parts[binding_index] != record["binding_id"]:
            raise InvalidRecord("binding path mismatch")
    if kind == "review" and Path(path).stem != record["owner_key"]:
        raise InvalidRecord("review owner path mismatch")
    if kind == "subagent_presence" and Path(path).stem != record["agent_key"]:
        raise InvalidRecord("subagent path mismatch")


def run(render: bool) -> int:
    manifest = load_json(MANIFEST_PATH)
    fixture = load_json(FIXTURE_PATH)
    failures: list[str] = []

    if manifest.get("digests") != {
        "algorithm": "sha256",
        "encoding": "lowercase_hex",
        "agent_key_input": "utf8(agent_id)",
        "owner_key_input": "utf8(owner_id)",
        "realm_id_input": "utf8(canonical_socket_path)",
        "incarnation_id_input": "lp64be(realm_id,socket_device,socket_inode,socket_ctime_ns_decimal)",
        "tty_fingerprint_input": "lp64be(tty_device,tty_inode,tty_rdevice)",
        "binding_id_input": "utf8(provider) || 0x00 || utf8(provider_session_id) || 0x00 || utf8(launch_id)",
        "session_key_input": "utf8(provider) || 0x00 || utf8(provider_session_id)",
        "session_entry_key_input": "utf8(v2/realms/<realm_id>/incarnations/<incarnation_id>/panes/<pane_id>/launches/<launch_id>/bindings/<binding_id>/binding.json)",
    }:
        failures.append("manifest digest contract is not the supported SHA-256 relationship")

    for case in fixture["parse_cases"]:
        value = case_value(case, fixture)
        actual = (
            parse_wire(value, manifest)
            if case["parser"] in {"wire", "wire_json"}
            else parse_record(value, manifest)
        )
        if actual != case["expected"]:
            failures.append(f"{case['id']}: expected {case['expected']}, got {actual}")

    samples = fixture["record_samples"]
    for case in fixture["ends_binding_cases"]:
        actual = ends_binding(
            patched(samples["binding_end"], case["end"]),
            patched(samples["binding"], case["binding"]),
        )
        if actual is not case["expected"]:
            failures.append(f"{case['id']}: expected {case['expected']}, got {actual}")

    coverage: dict[str, dict[str, Any]] = {}
    for case in fixture["children_coverage_cases"]:
        actual = children_facet(case, fixture, manifest)
        coverage[case["id"]] = actual
        if actual != case["expected"]:
            failures.append(f"{case['id']}: expected {case['expected']}, got {actual}")

    state = fixture["state_case"]
    for entry in state["files"]:
        record = fixture["record_samples"][entry["sample"]]
        actual = parse_record(record, manifest)
        if actual != "valid":
            failures.append(f"state {entry['path']}: parser returned {actual}")
            continue
        try:
            check_path_identity(entry["path"], record)
        except InvalidRecord as error:
            failures.append(f"state {entry['path']}: {error}")

    if failures:
        for failure in failures:
            print(f"not ok - {failure}", file=sys.stderr)
        return 1

    print(
        f"ok - {len(fixture['parse_cases'])} protocol rows; "
        f"{len(fixture['ends_binding_cases'])} binding end rows; "
        f"{len(fixture['children_coverage_cases'])} child coverage rows"
    )
    if render:
        print("\nprotocol fixture state tree")
        for entry in state["files"]:
            print(f"  {entry['path']}  [{entry['sample']}]")
        print("\nexpected AttentionView")
        print(json.dumps(state["expected_view"], indent=2, sort_keys=True))
        print("\nexpected render")
        print(json.dumps(state["expected_render"], indent=2, sort_keys=True))
        print("\nchild coverage")
        print(json.dumps(coverage, indent=2, sort_keys=True))
    return 0


def main() -> int:
    parser = argparse.ArgumentParser()
    parser.add_argument("--render", action="store_true")
    args = parser.parse_args()
    result = run(args.render)
    manifest = load_json(MANIFEST_PATH)
    lifecycle = load_json(ROOT / "tests/fixtures/lifecycle/observations.json")
    expanded = expand_lifecycle_cases(lifecycle)
    for case, value in expanded:
        actual = parse_record(value, manifest)
        if actual != case["expected"]:
            print(f"not ok - lifecycle {case['id']}: {actual}", file=sys.stderr)
            result = 1
    print(f"checked {len(expanded)} lifecycle protocol rows")
    for case in lifecycle["raw_cases"]:
        actual = parse_record(json.loads(case["raw"]), manifest)
        if actual != case["expected"]:
            print(f"not ok - lifecycle raw {case['id']}: {actual}", file=sys.stderr)
            result = 1
    print(f"checked {len(lifecycle['raw_cases'])} lifecycle raw JSON rows")
    return result


if __name__ == "__main__":
    raise SystemExit(main())
