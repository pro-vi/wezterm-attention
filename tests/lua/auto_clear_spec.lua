local source = debug.getinfo(1, "S").source:sub(2)
local repo_root = source:match("^(.*)/tests/lua/auto_clear_spec.lua$") or "."

-- Default plugin/init.lua indicators without their trailing space.
local MARK = {
  stop = "\u{f00c}", notify = "\u{f06a}", review = "\u{f02e}", held = "\u{f186}", quiet = "↪",
  muted = "\u{f1f6}", frames = { "\u{f167a}", "\u{f06a9}" },
}
local HOLD_JEV = { jev = { hold = true, answer = "waiting_on_own_work" } }
local QUIET_WEZPUP = { wezpup = { quiet = true, answer = "wezpup_submitted" } }

local function shell_quote(value)
  return "'" .. value:gsub("'", "'\\''") .. "'"
end
-- LuaJIT's os.execute returns the exit status, or true when it was built with
-- Lua 5.2 compatibility, as Debian and Ubuntu build it.
local function run_shell(command)
  local result = os.execute(command)
  assert(result == 0 or result == true, "shell command failed: " .. command)
end
local function mkdir_p(path)
  run_shell("mkdir -p " .. shell_quote(path))
end
local function hex64(ch)
  return string.rep(ch, 64)
end

local function merge(base, extra)
  for key, value in pairs(extra or {}) do base[key] = value end
  return base
end

local test_dir = os.tmpname()
os.remove(test_dir)
mkdir_p(test_dir)

-- The plugin reads WEZTERM_UNIX_SOCKET as its own GUI's socket. A run from
-- inside a WezTerm pane inherits that pane's socket, which no test describes,
-- so every test starts from a GUI with none; a test that needs one supplies it.
do
  local inherited_getenv = os.getenv
  os.getenv = function(name)
    if name == "WEZTERM_UNIX_SOCKET" then return nil end
    return inherited_getenv(name)
  end
end

-- Warnings are captured apart from errors: an unexpected error fails a test,
-- a warning is only what a test chooses to assert.
local logged_errors, logged_warnings = {}, {}

local function drain(list)
  local drained = {}
  for i, message in ipairs(list) do
    drained[i] = message
    list[i] = nil
  end
  return drained
end

local function drain_warnings()
  return drain(logged_warnings)
end
local function drain_errors()
  return drain(logged_errors)
end

local function assert_log(drained, expected_count, needle, message)
  if expected_count then
    assert(#drained == expected_count,
      (message or "unexpected log count") .. ", got " .. #drained .. ": " .. tostring(drained[1]))
  else
    assert(#drained >= 1, (message or "expected log entry") .. ", got 0")
  end
  if needle then
    local haystack = expected_count == 1 and tostring(drained[1]) or table.concat(drained, "\n")
    assert(haystack:find(needle, 1, true),
      (message or ("expected " .. needle)) .. ", got " .. haystack)
  end
  return drained
end

local function assert_errors_contain(needle, count, message)
  return assert_log(drain_errors(), count, needle, message)
end

local function assert_warnings_contain(needle, count, message)
  return assert_log(drain_warnings(), count, needle, message)
end

local function assert_warnings_all(needles, message)
  local warnings = table.concat(drain_warnings(), "\n")
  for _, needle in ipairs(needles) do
    assert(warnings:find(needle, 1, true), (message or ("expected " .. needle)) .. ": " .. warnings)
  end
  return warnings
end

local function with_override(target, field, replacement, callback)
  local previous = target[field]
  target[field] = replacement
  local ok, result = pcall(callback, previous)
  target[field] = previous
  assert(ok, result)
  return result
end

local function with_overrides(specs, callback)
  local saved = {}
  for index, spec in ipairs(specs) do
    saved[index] = spec[1][spec[2]]
    spec[1][spec[2]] = spec[3]
  end
  local ok, result = pcall(callback, saved)
  for index = #specs, 1, -1 do specs[index][1][specs[index][2]] = saved[index] end
  assert(ok, result)
  return result
end

local function with_clock(callback)
  local real_time = os.time
  local offset = 0
  return with_override(os, "time", function() return real_time() + offset end, function()
    return callback(function(seconds) offset = offset + seconds end, real_time)
  end)
end

--- Small strict JSON decoder for the LuaJIT harness. Production uses
--- wezterm.json_parse; this decoder lets the same nested protocol fixture run
--- here without weakening it into the old regular-expression double.
local function decode_json(content)
  local index = 1

  local function skip_space()
    local _, finish = content:find("^[ \t\r\n]*", index)
    index = (finish or index - 1) + 1
  end

  local parse_value

  local function parse_string()
    assert(content:sub(index, index) == '"', "expected JSON string")
    index = index + 1
    local parts = {}
    while index <= #content do
      local char = content:sub(index, index)
      if char == '"' then
        index = index + 1
        return table.concat(parts)
      end
      if char == "\\" then
        local escaped = content:sub(index + 1, index + 1)
        local simple = {
          ['"'] = '"', ["\\"] = "\\", ["/"] = "/",
          b = "\b", f = "\f", n = "\n", r = "\r", t = "\t",
        }
        if escaped == "u" then
          local function hex_at(at)
            local hex = content:sub(at, at + 3)
            assert(hex:match("^[0-9a-fA-F][0-9a-fA-F][0-9a-fA-F][0-9a-fA-F]$"),
              "invalid JSON unicode escape")
            return tonumber(hex, 16)
          end
          local code = hex_at(index + 2)
          index = index + 6
          if code >= 0xD800 and code <= 0xDBFF then
            assert(content:sub(index, index + 1) == "\\u", "unpaired JSON surrogate")
            local low = hex_at(index + 2)
            assert(low >= 0xDC00 and low <= 0xDFFF, "unpaired JSON surrogate")
            code = 0x10000 + (code - 0xD800) * 0x400 + (low - 0xDC00)
            index = index + 6
          end
          assert(code < 0xD800 or code > 0xDFFF, "unpaired JSON surrogate")
          -- UTF-8, as serde_json and WezTerm's decoder produce it.
          if code < 0x80 then
            parts[#parts + 1] = string.char(code)
          elseif code < 0x800 then
            parts[#parts + 1] = string.char(0xC0 + math.floor(code / 0x40), 0x80 + code % 0x40)
          elseif code < 0x10000 then
            parts[#parts + 1] = string.char(0xE0 + math.floor(code / 0x1000),
              0x80 + math.floor(code / 0x40) % 0x40, 0x80 + code % 0x40)
          else
            parts[#parts + 1] = string.char(0xF0 + math.floor(code / 0x40000),
              0x80 + math.floor(code / 0x1000) % 0x40,
              0x80 + math.floor(code / 0x40) % 0x40, 0x80 + code % 0x40)
          end
        else
          assert(simple[escaped], "invalid JSON escape")
          parts[#parts + 1] = simple[escaped]
          index = index + 2
        end
      else
        assert(char:byte() >= 32, "control character in JSON string")
        parts[#parts + 1] = char
        index = index + 1
      end
    end
    error("unterminated JSON string", 0)
  end

  local function parse_number()
    local token = content:match("^-?%d+%.?%d*[eE]?[+-]?%d*", index)
    assert(token and token ~= "", "invalid JSON number")
    local value = tonumber(token)
    assert(value, "invalid JSON number")
    index = index + #token
    return value
  end

  local function parse_array()
    index = index + 1
    local result = {}
    skip_space()
    if content:sub(index, index) == "]" then
      index = index + 1
      return result
    end
    while true do
      result[#result + 1] = parse_value()
      skip_space()
      local char = content:sub(index, index)
      if char == "]" then
        index = index + 1
        return result
      end
      assert(char == ",", "expected comma in JSON array")
      index = index + 1
      skip_space()
    end
  end

  local function parse_object()
    index = index + 1
    local result = {}
    skip_space()
    if content:sub(index, index) == "}" then
      index = index + 1
      return result
    end
    while true do
      assert(content:sub(index, index) == '"', "expected JSON object key")
      local key = parse_string()
      skip_space()
      assert(content:sub(index, index) == ":", "expected colon in JSON object")
      index = index + 1
      skip_space()
      result[key] = parse_value()
      skip_space()
      local char = content:sub(index, index)
      if char == "}" then
        index = index + 1
        return result
      end
      assert(char == ",", "expected comma in JSON object")
      index = index + 1
      skip_space()
    end
  end

  parse_value = function()
    skip_space()
    local char = content:sub(index, index)
    if char == '"' then return parse_string() end
    if char == "{" then return parse_object() end
    if char == "[" then return parse_array() end
    if content:sub(index, index + 3) == "true" then
      index = index + 4
      return true
    end
    if content:sub(index, index + 4) == "false" then
      index = index + 5
      return false
    end
    if content:sub(index, index + 3) == "null" then
      index = index + 4
      return nil
    end
    return parse_number()
  end

  local value = parse_value()
  skip_space()
  assert(index > #content, "trailing content after JSON value")
  return value
end

local handlers = {}
-- The mux windows this test has built, which the mux double lists: the plugin
-- asks the mux which windows still exist. Cleared per test, so one test's
-- windows cannot vouch for another's.
-- Keyed by window id, because a test builds a fresh double for each poll and a
-- mux window has one current content, not one per time it was looked at.
local mux_windows_by_id = {}
-- Defined with the fixtures below; the mux double hands out its panes.
local mux_pane

local wezterm = {
  home_dir = test_dir,
  -- WezTerm keeps this one table across config reloads, while every module
  -- the plugin loads starts afresh; a reload here is a second dofile.
  GLOBAL = {},
  mux = {
    all_windows = function()
      local all = {}
      for _, mux_window in pairs(mux_windows_by_id) do all[#all + 1] = mux_window end
      return all
    end,
    -- A pane in one of this test's mux windows, else a local pane: a tab the
    -- GUI draws always has its panes in the mux, and most tests draw local ones.
    get_pane = function(pane_id)
      for _, mux_window in pairs(mux_windows_by_id) do
        for _, mux_tab in ipairs(mux_window.tabs()) do
          local ok, panes = pcall(mux_tab.panes, mux_tab)
          for _, candidate in ipairs(ok and panes or {}) do
            if candidate.pane_id() == pane_id then return candidate end
          end
        end
      end
      return mux_pane(pane_id)
    end,
    -- Raises for a tab no mux window double holds, as WezTerm does (as of
    -- 20260905-195314-b99b1ca2); a tab's marks and its published order then
    -- fall back to the panes the bar was handed.
    get_tab = function(tab_id)
      for _, mux_window in pairs(mux_windows_by_id) do
        for _, mux_tab in ipairs(mux_window.tabs()) do
          if mux_tab.tab_id() == tab_id then return mux_tab end
        end
      end
      error("tab id " .. tostring(tab_id) .. " not found in mux")
    end,
  },
  action_callback = function(callback) return callback end,
  action = {
    -- Recorded, not executed. What the real action does to a live WezTerm is
    -- the subject of the focused-window rehearsal, not of this file.
    ActivateTabRelative = function(delta) return { ActivateTabRelative = delta } end,
  },
  json_parse = decode_json,
  glob = function(pattern)
    local directory, extension = pattern:match("^(.*)/%*%.(%w+)$")
    if not directory then return {} end
    local pipe = io.popen("find " .. shell_quote(directory)
      .. " -maxdepth 1 -type f -name '*." .. extension .. "' -print 2>/dev/null")
    if not pipe then return {} end
    local paths = {}
    for path in pipe:lines() do paths[#paths + 1] = path end
    pipe:close()
    table.sort(paths)
    return paths
  end,
  log_error = function(message) logged_errors[#logged_errors + 1] = message end,
  log_warn = function(message) logged_warnings[#logged_warnings + 1] = message end,
  on = function(event, callback)
    handlers[event] = handlers[event] or {}
    handlers[event][#handlers[event] + 1] = callback
  end,
}

package.preload.wezterm = function() return wezterm end

-- Integration root with the writer installed: publication and tab source identity
-- run only once the writer is present, so tests avoid depending on checkout builds.
local writer_root = test_dir .. "/writer-root"
mkdir_p(writer_root .. "/bin")

local function latest_handler(event)
  local list = handlers[event]
  return list and list[#list]
end

local function load_protocol(path)
  return dofile(repo_root .. "/plugin/protocol.lua")({
    wezterm = wezterm, protocol_path = path or (repo_root .. "/protocol/v2.json"),
  })
end

local function write_file(path, content)
  local file = assert(io.open(path, "w"))
  assert(file:write(content))
  assert(file:close())
end

--- What install-cli.sh leaves in `root`: a command, and beside it what the
--- command answers to --version, or no version file when `answer` is nil.
local function install_writer(root, answer)
  mkdir_p(root .. "/libexec")
  local command = root .. "/libexec/attention-rs"
  write_file(command, "")
  os.remove(command .. ".version")
  if answer then write_file(command .. ".version", answer) end
end
install_writer(writer_root, "attention " .. load_protocol().protocol.writer_version .. " (0123456789ab)\n")

local function load_key_plugin(options, config)
  local opts = merge({ auto_poll = false, dir = test_dir, integration_root = writer_root }, options)
  local cfg = config or {}
  -- Every poll reads every pane, so a test sees a changed record by polling
  -- again. with_gui, whose tests are of when panes are read, undoes this.
  cfg.status_update_interval = cfg.status_update_interval or 0
  local instance = dofile(repo_root .. "/plugin/init.lua")
  instance.apply_to_config(cfg, opts)
  return instance, cfg
end

local function load_test_plugin(options, config)
  return load_key_plugin(merge({ review_key = false }, options), config)
end

local function load_observing_plugin(options, config)
  local messages = {}
  local opts = merge({ on_view_change = function(m) messages[#messages + 1] = m end }, options)
  local instance, cfg = load_test_plugin(opts, config)
  return instance, messages, cfg
end

local attention = load_test_plugin()
local get_attention = attention.get_attention

local format_tab_title = assert(
  handlers["format-tab-title"] and handlers["format-tab-title"][1],
  "format-tab-title handler was not registered"
)

-- WezTerm emits no "pane-destroyed" event. Registering for one was a handler
-- that could never fire, so the plugin must not register it any more.
assert(handlers["pane-destroyed"] == nil,
  "the plugin must not register a handler for an event WezTerm never emits")

local internal = assert(attention._internal, "internal seams were not exposed")
local fixtures = dofile(repo_root .. "/tests/lua/support/protocol_fixtures.lua")(internal)

local function path_exists(path)
  local file = io.open(path, "r")
  if not file then return false end
  file:close()
  return true
end

local function read_path(path)
  local file = io.open(path, "r")
  if not file then return nil end
  local content = file:read("*a")
  file:close()
  return content
end

local function read_json_fixture(path)
  return decode_json(assert(read_path(path)))
end

local function read_lifecycle_fixture()
  local path = repo_root .. "/tests/fixtures/lifecycle/observations.json"
  return fixtures.lifecycle_cases(read_json_fixture(path))
end

local protocol_fixture = read_json_fixture(repo_root .. "/tests/fixtures/v2/protocol-cases.json")
local SAMPLES = protocol_fixture.record_samples
local WIRE_SAMPLE = protocol_fixture.wire_sample

local function encode_json_string(value)
  return '"' .. value:gsub('[%z\1-\31\\"]', function(char)
    local escapes = {
      ['"'] = '\\"', ["\\"] = "\\\\", ["\b"] = "\\b", ["\f"] = "\\f",
      ["\n"] = "\\n", ["\r"] = "\\r", ["\t"] = "\\t",
    }
    return escapes[char] or string.format("\\u%04x", char:byte())
  end) .. '"'
end

local function encode_json(value)
  local kind = type(value)
  if kind == "string" then return encode_json_string(value) end
  if kind == "number" or kind == "boolean" then return tostring(value) end
  if value == nil then return "null" end
  assert(kind == "table", "unsupported JSON fixture value")
  local parts = {}
  if #value > 0 then
    for _, item in ipairs(value) do parts[#parts + 1] = encode_json(item) end
    return "[" .. table.concat(parts, ",") .. "]"
  end
  for key, item in pairs(value) do
    parts[#parts + 1] = encode_json_string(key) .. ":" .. encode_json(item)
  end
  table.sort(parts)
  return "{" .. table.concat(parts, ",") .. "}"
end
-- The plugin uses wezterm.json_encode to serialize a tab order's source.
wezterm.json_encode = encode_json

local function copy_json(value)
  return decode_json(encode_json(value))
end

local function record_at(address, sample)
  local record = copy_json(SAMPLES[sample])
  if record.realm_id then record.realm_id = address.realm_id end
  if record.incarnation_id then record.incarnation_id = address.incarnation_id end
  if record.address then record.address = copy_json(address) end
  return record
end

local function dirname(path)
  return assert(path:match("^(.*)/[^/]+$"), "path has no parent: " .. path)
end

local function write_json_file(path, value)
  write_file(path, encode_json(value))
end

local function write_json_path(path, value)
  mkdir_p(dirname(path))
  write_json_file(path, value)
end

local function wire_for(pane_id, realm_id, launch_id)
  local wire = copy_json(WIRE_SAMPLE)
  if pane_id ~= nil then wire.address.pane_id = tostring(pane_id) end
  if realm_id then wire.address.realm_id = realm_id end
  if launch_id then wire.launch_id = launch_id end
  return wire
end

local function write_sample(path, sample, patch)
  local record = copy_json(SAMPLES[sample])
  for key, value in pairs(patch or {}) do
    record[key] = key == "address" and copy_json(value) or value
  end
  write_json_path(path, record)
  return record
end

local function has_diagnostic(diagnostics, code)
  for _, item in ipairs(diagnostics or {}) do
    if item.code == code then return true end
  end
  return false
end

-- Replacing realm or pane id keeps the shared fixture's incarnation in every path.
local function materialize_state_case(address)
  local original_realm = WIRE_SAMPLE.address.realm_id
  local files = protocol_fixture.state_case.files
  local paths = {}
  local directories = {}
  local seen = {}
  for index, entry in ipairs(files) do
    local path = entry.path
    if address then
      path = path:gsub(original_realm, address.realm_id, 1)
        :gsub("/panes/42/", "/panes/" .. address.pane_id .. "/", 1)
    end
    path = test_dir .. "/" .. path
    local parent = dirname(path)
    if not seen[parent] then
      directories[#directories + 1] = shell_quote(parent)
      seen[parent] = true
    end
    paths[index] = path
  end
  run_shell("mkdir -p " .. table.concat(directories, " "))
  for index, entry in ipairs(files) do
    write_json_file(paths[index],
      address and record_at(address, entry.sample) or SAMPLES[entry.sample])
  end
end

local function fixture_pane_dir(address, dir)
  address = address or SAMPLES.claim.address
  return (dir or test_dir) .. "/v2/realms/" .. address.realm_id .. "/incarnations/"
    .. address.incarnation_id .. "/panes/" .. address.pane_id
end

local function fixture_binding_dir(wire, binding_id)
  wire = wire or SAMPLES.claim
  return fixture_pane_dir(wire.address) .. "/launches/" .. wire.launch_id
    .. "/bindings/" .. (binding_id or SAMPLES.binding.binding_id)
end

-- Harness encode_json writes empty Lua tables as {}; force empty child lists back to [].
local function write_child_set(path, set)
  mkdir_p(dirname(path))
  write_file(path,
    encode_json(set):gsub('"live":{}', '"live":[]'):gsub('"removed":{}', '"removed":[]'))
end

local function materialize_v2_fixture(pane_id, realm_id)
  local wire = wire_for(pane_id, realm_id)
  materialize_state_case(wire.address)
  return wire
end

-- ── Fixtures ────────────────────────────────────────────────────────────────

local function update_json(path, patch)
  local record = decode_json(assert(read_path(path)))
  if type(patch) == "function" then patch(record) else merge(record, patch) end
  write_json_path(path, record)
  return record
end

local function call_with_denied_open(path, message, callback, ...)
  local open = io.open
  io.open = function(target, mode)
    if target == path then return nil, message end
    return open(target, mode)
  end
  local ok, result = pcall(callback, ...)
  io.open = open
  return ok, result
end

-- Default poll clock for fixture reads, also wired into wezterm.time.now
-- so polls started by the plugin itself read on the same clock.
local fixture_now = protocol_fixture.state_case.now_unix_ns

local function fixture_poll_options(extra)
  return merge({ now_unix_ns = fixture_now, call_after = function() end }, extra)
end

wezterm.time = {
  now = function()
    return {
      format_utc = function()
        return (fixture_now:gsub("^0+", ""))
      end,
    }
  end,
}

-- Isolated from the shared fixture's realm ("a"), so tests seeding pane 42
-- here never collide with materialized protocol-fixture directories.
local seeded_realm = hex64("e")
local seeded_wires = {}

local function seeded_wire(pane_id)
  local key = tostring(pane_id)
  local wire = seeded_wires[key]
  if wire then return wire end
  wire = wire_for(key, seeded_realm)
  seeded_wires[key] = wire
  return wire
end

local function seeded_pane_root(pane_id)
  return fixture_pane_dir(seeded_wire(pane_id).address)
end
local function seeded_records_root(pane_id)
  return fixture_binding_dir(seeded_wire(pane_id))
end
local function seeded_key(pane_id)
  return internal.address_cache_key(seeded_wire(pane_id).address)
end
local function user_review_path(pane_id)
  return seeded_pane_root(pane_id) .. "/reviews/" .. internal.sha256("user") .. ".json"
end
local function seeded_record(pane_id, sample)
  return record_at(seeded_wire(pane_id).address, sample)
end

local event_counter = 0
local function next_event_id()
  event_counter = event_counter + 1
  return string.format("00000000-0000-4000-a000-%012d", event_counter)
end

local function write_claimed_pane(dir, wire)
  local address = wire.address
  local pane_root = fixture_pane_dir(address, dir)
  local realm_root = dir .. "/v2/realms/" .. address.realm_id
  local launch_root = pane_root .. "/launches/" .. wire.launch_id
  local binding_root = launch_root .. "/bindings/" .. SAMPLES.binding.binding_id
  run_shell("rm -rf " .. shell_quote(pane_root))
  -- binding_root sits beneath every parent directory written below, so one mkdir_p suffices.
  mkdir_p(binding_root)
  write_json_file(realm_root .. "/realm.json", record_at(address, "realm"))
  write_json_file(realm_root .. "/incarnations/" .. address.incarnation_id .. "/incarnation.json",
    record_at(address, "incarnation"))
  write_json_file(pane_root .. "/claim.json", record_at(address, "claim"))
  write_json_file(launch_root .. "/current-binding.json", record_at(address, "current_binding"))
  write_json_file(binding_root .. "/binding.json", record_at(address, "binding"))
  return binding_root
end

local function seed_pane(pane_id)
  local wire = seeded_wire(pane_id)
  write_claimed_pane(test_dir, wire)
  return wire
end

local function write_activity(pane_id, activity_type, frame, label, extra)
  if not path_exists(seeded_pane_root(pane_id) .. "/claim.json") then seed_pane(pane_id) end
  if activity_type == "review" then
    local review = seeded_record(pane_id, "review")
    review.event_id = next_event_id()
    write_json_path(user_review_path(pane_id), review)
    return review.event_id
  end
  local activity = seeded_record(pane_id, "activity")
  activity.type = activity_type
  activity.label = label
  activity.frame = frame
  activity.event_id = next_event_id()
  activity.observed_mono_ns = string.format("%020d", 3000000000 + event_counter)
  merge(activity, extra)
  write_json_path(seeded_records_root(pane_id) .. "/activity.json", activity)
  return activity.event_id
end

local function activity_exists(pane_id)
  return path_exists(seeded_records_root(pane_id) .. "/activity.json")
end
local function clear_activity(pane_id)
  os.remove(seeded_records_root(pane_id) .. "/activity.json")
end
local function acknowledgement_exists(pane_id)
  return path_exists(seeded_records_root(pane_id) .. "/ack.json")
end

local function write_acknowledgement(pane_id, event_id)
  local ack = seeded_record(pane_id, "acknowledgement")
  ack.activity_event_id = event_id
  ack.event_id = next_event_id()
  write_json_path(seeded_records_root(pane_id) .. "/ack.json", ack)
end

local function write_subagents(pane_id, count, status)
  if not path_exists(seeded_pane_root(pane_id) .. "/claim.json") then seed_pane(pane_id) end
  local set = seeded_record(pane_id, "child_presence_set")
  set.revision = next_event_id()
  set.parent_clear = nil
  set.lifetime_end = nil
  set.live = {}
  for index = 1, count do
    set.live[index] = {
      agent_id = "agent-" .. index, last_event = status == "waiting" and "permission" or "tool",
      status = status or "running", last_mono_ns = string.format("%020d", 300000000000 + index),
    }
  end
  write_child_set(seeded_records_root(pane_id) .. "/children.json", set)
end

local function plugin_ok(command, disposition, event_id)
  local event = event_id and encode_json_string(event_id) or "null"
  return true, '{"schema":1,"command":' .. encode_json_string(command)
    .. ',"status":"ok","complete":true,"result":{"disposition":'
    .. encode_json_string(disposition or "applied")
    .. ',"diagnostic":null,"event_id":' .. event .. '},"diagnostics":[]}'
end

local function plugin_err(command, code, message)
  return false, '{"schema":1,"command":' .. encode_json_string(command)
    .. ',"status":"unavailable","complete":false,"result":{},"diagnostics":[{"code":'
    .. encode_json_string(code) .. ',"message":' .. encode_json_string(message)
    .. ',"context":{},"help":""}]}'
end

local function applied_answer(argv)
  local action = table.concat(argv, " "):match(" plugin ([%w%-]+)") or "unknown"
  return plugin_ok("plugin " .. action, "applied", "00000000-0000-4000-a000-999999999999")
end

local function key_entry(config, key)
  for _, entry in ipairs(config.keys or {}) do
    if entry.key == key then return entry end
  end
  return nil
end

local function with_plugin_command(answer, callback)
  local spawned = {}
  with_override(wezterm, "run_child_process", function(argv)
    spawned[#spawned + 1] = argv
    return (answer or applied_answer)(argv)
  end, callback)
  return spawned
end

local function plugin_arguments(argv)
  for index, value in ipairs(argv) do
    if value:sub(-#"/bin/attention") == "/bin/attention" then
      return table.concat(argv, " ", index + 1)
    end
  end
  return nil
end

local function parse_address_flags(arguments)
  local function flag(name)
    return assert(arguments:match("%-%-" .. name .. " (%S+)"), name)
  end
  local address = {
    realm_id = flag("realm%-id"), incarnation_id = flag("incarnation%-id"),
    pane_id = flag("pane%-id"),
  }
  return address, flag
end

local flag_files = {
  review = { file = "/reviews/" .. internal.sha256("user") .. ".json", sample = "review" },
  mute = { file = "/mute.json", sample = "mute" },
}

local function flag_answer(argv)
  local arguments = assert(plugin_arguments(argv), "not an attention command line")
  local action = assert(arguments:match("^plugin (%S+)"))
  local change, flag = assert(action:match("^(%a+)%-(%a+)$"))
  local address = parse_address_flags(arguments)
  local path = fixture_pane_dir(address) .. flag_files[flag].file
  local disposition = "applied"
  if change == "set" then
    local record = copy_json(SAMPLES[flag_files[flag].sample])
    record.address = address
    record.event_id = next_event_id()
    write_json_path(path, record)
  elseif path_exists(path) then
    os.remove(path)
  else
    disposition = "skipped"
  end
  return plugin_ok("plugin " .. action, disposition)
end

mux_pane = function(pane_id, spec)
  spec = spec or {}
  -- Models a handle whose mux entry vanished: pane_id() still answers from
  -- the handle while domain, user vars, and title fail through the mux.
  if spec.unresolvable then
    return {
      pane_id = function() return pane_id end,
      get_domain_name = function() error("pane " .. pane_id .. " not found in mux") end,
      get_user_vars = function() error("pane " .. pane_id .. " not found in mux") end,
      get_title = function() error("pane " .. pane_id .. " not found in mux") end,
    }
  end
  return {
    pane_id = function() return pane_id end,
    get_domain_name = function() return spec.domain or "local" end,
    -- As `spec` stands when it is asked, so a test can change who the pane is.
    get_user_vars = function()
      local user_vars = {}
      if spec.published ~= nil then user_vars.WEZTERM_PANE = tostring(spec.published) end
      if spec.attention ~= nil then
        user_vars.WEZTERM_ATTENTION = type(spec.attention) == "string"
          and spec.attention or encode_json(spec.attention)
      end
      return user_vars
    end,
    get_title = function() return spec.title end,
  }
end

-- Bare numeric ids resolve as local panes unless seeded in seeded_wires,
-- in which case they stand for a "unix" mux-client pane publishing that wire.
local function pane_from_entry(entry)
  local seeded = type(entry) ~= "table" and seeded_wires[tostring(entry)]
  if seeded then return mux_pane(entry, { domain = "unix", attention = seeded }) end
  if type(entry) == "table" then return mux_pane(entry.id, entry) end
  return mux_pane(entry)
end

local function pane_view(entry, instance)
  return (instance or attention).get_attention_view(pane_from_entry(entry))
end
local gui_objects = dofile(repo_root .. "/tests/lua/support/format_tab_title_objects.lua")
local function gui_pane(pane_id)
  return gui_objects.pane_information({ pane_id = pane_id, title = "pane-" .. pane_id })
end
local function mux_tab(tab_id, panes)
  return { tab_id = tab_id, panes = panes }
end
local function gone_tab(tab_id)
  return { tab_id = tab_id, gone = true }
end

local next_window_id = 0

local function window_double(spec)
  next_window_id = next_window_id + 1
  local assigned_window_id = spec.window_id or next_window_id
  local mux_tabs = {}
  -- Tab entries: pane list, mux_tab(id, panes) for stable ids across polls, or
  -- gone_tab(id) (WezTerm keeps the tab listed after mux drop: tab_id works, panes() raises).
  for index, entry in ipairs(spec.tabs or {}) do
    local tab_id = index
    local pane_ids = entry
    local gone = false
    if type(entry) == "table" and entry.tab_id then
      tab_id = entry.tab_id
      pane_ids = entry.panes or {}
      gone = entry.gone or false
    end
    local panes = {}
    if not gone then
      for _, pane_entry in ipairs(pane_ids) do panes[#panes + 1] = pane_from_entry(pane_entry) end
    end
    mux_tabs[#mux_tabs + 1] = {
      tab_id = function() return tab_id end,
      panes = function()
        if gone then error("tab id " .. tab_id .. " not found in mux") end
        return panes
      end,
    }
  end

  local w = { actions = {}, status_writes = {}, title_writes = {}, active_pane_calls = 0,
    action_calls = 0 }
  local mux_window = {
    tabs = function() return mux_tabs end, window_id = function() return assigned_window_id end,
  }
  mux_windows_by_id[assigned_window_id] = mux_window

  function w.mux_window()
    return mux_window
  end
  function w.window_id()
    return assigned_window_id
  end
  function w.is_focused()
    if spec.on_focus_check then spec.on_focus_check() end
    return spec.focused == true
  end
  function w.active_pane()
    w.active_pane_calls = w.active_pane_calls + 1
    return spec.active_pane_id ~= nil and pane_from_entry(spec.active_pane_id) or nil
  end
  function w.perform_action(_, action, pane)
    w.action_calls = w.action_calls + 1
    if spec.action_error then error(spec.action_error, 0) end
    w.actions[#w.actions + 1] = { action = action, pane_id = pane and pane:pane_id() }
    if spec.on_action then spec.on_action(w, action, pane) end
  end
  function w.set_left_status(_, text)
    w.status_writes[#w.status_writes + 1] = text
  end
  function w.set_right_status(_, text)
    w.status_writes[#w.status_writes + 1] = text
  end
  function w.set_title(_, text)
    w.title_writes[#w.title_writes + 1] = text
  end
  return w
end

local function v2_pane(id, wire, extra)
  return merge({ id = id, domain = "unix", attention = wire or WIRE_SAMPLE }, extra)
end

local function tab_window(panes, spec)
  return window_double(merge({ tabs = { panes }, focused = false }, spec))
end

local function pane_window(pane, spec)
  if spec == true then spec = { focused = true, active_pane_id = pane } end
  return tab_window({ pane }, spec)
end

local function poll_win(window, extra, instance)
  (instance or attention).poll(window, fixture_poll_options(extra))
  return window
end

local function poll_tabs(window_id, tabs, options)
  attention.poll(window_double({ window_id = window_id, tabs = tabs, focused = false }), options)
end

local function poll(pane_ids, spec)
  return poll_win(tab_window(pane_ids, spec))
end

local function poll_view(pane_ids, target, spec)
  poll(pane_ids, spec)
  return assert(pane_view(target or pane_ids[1]))
end

local function poll_v2(pane, opts, instance)
  local window = pane_window(pane)
  local target = instance or attention
  target.poll(window, opts or fixture_poll_options())
  return window
end

local function assert_poll_denied(path, window, opts, instance, message)
  local ok, err = call_with_denied_open(path, "permission denied",
    (instance or attention).poll, window, opts or fixture_poll_options())
  assert(ok, (message or "read failure escaped") .. ": " .. tostring(err))
end

local function read_v2_view(pane_id, wire, now)
  local pane = mux_pane(pane_id, { domain = "unix", attention = wire or WIRE_SAMPLE })
  local read = internal.resolve_pane_read(pane)
  return internal.read_attention_view(read, now or fixture_now,
    { dir = test_dir, glob = wezterm.glob })
end

local function cached_view(target, instance)
  local cache = (instance or attention)._internal.attention_cache
  local key = type(target) == "table"
    and internal.address_cache_key(target.address or target) or seeded_key(target)
  return cache[key]
end

local function visible_for(pane_ids, instance, opts)
  local keys = {}
  for index, pane_id in ipairs(pane_ids) do
    keys[index] = type(pane_id) == "number" and seeded_key(pane_id)
      or type(pane_id) == "table" and internal.address_cache_key(pane_id.address or pane_id)
      or pane_id
  end
  return (instance or attention)._internal.resolve_visible_attention(keys, opts)
end

local function poll_focused(spec)
  if type(spec) == "number" then spec = { tabs = { { spec } }, active_pane_id = spec } end
  local win_spec = merge({ focused = true }, spec)
  if spec.panes then win_spec.tabs = { spec.panes } end
  local w = window_double(win_spec)
  attention.poll(w, merge({ now_unix_ns = fixture_now }, spec.opts))
  return w
end

local function tab(active_pane_id, sibling_pane_id, is_active)
  local active_pane = gui_pane(active_pane_id)
  local sibling_pane = gui_pane(sibling_pane_id)
  return gui_objects.tab_information({
    active_pane = active_pane, is_active = is_active,
    panes = { active_pane, sibling_pane }, tab_index = 0,
  })
end

local function formatter_attention(active_pane_id, sibling_pane_id)
  local seen
  attention.wrap_title_formatter(function(_, ctx)
    seen = ctx.attention
    return "base"
  end)(tab(active_pane_id, sibling_pane_id, false))
  return seen
end

local function press_flag_key(config, key, window, target, answer)
  local entry = key_entry(config, key)
  local action = assert(entry and entry.action, key .. " key was not registered")
  return with_plugin_command(answer or flag_answer,
    function() action(window, pane_from_entry(target)) end)
end

local passed, failed = 0, 0

local function test(name, callback)
  drain_errors()
  drain_warnings()
  for key in pairs(mux_windows_by_id) do mux_windows_by_id[key] = nil end
  -- A silent command flags the whole plugin until a later answer arrives;
  -- reset it per test so one failure cannot leak into the next.
  attention._writer_outdated = false
  local ok, err = pcall(callback)
  if ok and #logged_errors > 0 then
    ok = false
    err = "unexpected wezterm.log_error: " .. tostring(logged_errors[1])
  end
  if ok then
    passed = passed + 1
    io.write("ok - " .. name .. "\n")
  else
    failed = failed + 1
    io.write("not ok - " .. name .. "\n  " .. tostring(err) .. "\n")
  end
end

local function test_cases(cases, run)
  for _, case in ipairs(cases) do
    test(case.name, function()
      run(case)
    end)
  end
end

local ABSENT = {}

local function unwrap(value)
  if value == ABSENT then return nil end
  return value
end

local function assert_fields(actual, expected, context)
  assert(actual ~= nil, (context or "value") .. " was nil")
  for field, want in pairs(expected) do
    local expected_value = unwrap(want)
    assert(actual[field] == expected_value,
      (context and (context .. ".") or "") .. tostring(field)
        .. ": expected " .. tostring(expected_value)
        .. ", got " .. tostring(actual[field]))
  end
end

-- ── Visible-attention projection ────────────────────────────────────────────

test("held turn ends keep a fixed indicator and cannot be automatically acknowledged", function()
  local pane_id = 710
  seed_pane(pane_id)
  write_activity(pane_id, "stop", nil, nil, { source = "claude", hold_notes = HOLD_JEV })
  local w = pane_window(pane_id, true)
  local spawned = with_override(attention, "_active_acknowledge_set",
    { stop = true, thinking = true, notify = true }, function()
      return with_plugin_command(
        function() error("held activity tried to acknowledge") end,
        function()
        poll_win(w, { now_ms = 1000 })
        poll_win(w, { now_ms = 2000 })
      end)
    end)
  assert(#spawned == 0, "held activity launched an acknowledgement")
  local view = assert(pane_view(pane_id))
  assert(view.activity_type == "stop" and view.type == "thinking" and view.turn_end_held == true)
  assert(view.frame == nil, "held activity must not acquire a spinner frame")
  local visible = visible_for({ pane_id })
  assert(visible.indicator == MARK.held .. " " and visible.still_indicator == MARK.held .. " ")
  assert(visible.color == "#1c1730")
  for _, frame in ipairs(attention._active_indicators.thinking_frames) do
    assert(frame ~= visible.indicator, "a held tab must not pass for a running one")
  end
end)

test("projection returns the highest-priority cached pane and ignores uncached ones", function()
  write_activity(711, "thinking")
  write_activity(712, "notify")
  poll({ 711, 712 })
  local visible = visible_for({ 711, 712, "799" })
  assert(visible.type == "notify", "notify outranks thinking, got " .. tostring(visible.type))
  assert(visible.indicator == MARK.notify .. " ", "indicator should be the notify glyph")
  assert(visible.color == "#240f16", "color should be the notify tint")
  local empty = visible_for({ "799" })
  assert(empty.type == nil and empty.indicator == "" and empty.color == nil,
    "a pane with no cache entry should project no attention")
end)

test("generated thinking frames are stable inside one wall-clock bucket", function()
  write_activity(731, "thinking")
  local w = pane_window(731)
  local function frame_at(ms)
    poll_win(w, { now_ms = ms })
    return select(2, get_attention(731))
  end
  local f0 = frame_at(1000)
  local f1 = frame_at(1500)
  local f2 = frame_at(1999)
  assert(f0 == 1 and f1 == 1 and f2 == 1,
    "one bucket should keep one frame but got " .. f0 .. "," .. f1 .. "," .. f2)
  local next_frame = frame_at(2000)
  assert(next_frame ~= f2,
    "crossing the bucket should advance to the next frame, got " .. tostring(next_frame))
end)

test("time-derived frames preserve the public get_attention return shape", function()
  write_activity(732, "thinking")
  local w = poll_win(pane_window(732), { now_ms = 3000 })
  local state, frame = get_attention(732)
  assert(state == "thinking", "the first return remains the marker type")
  assert(frame == 3 % #MARK.frames,
    "the second return remains the derived frame, got " .. tostring(frame))
  local view = assert(pane_view(732), "the pane has a view")
  assert(view.type == state and view.frame == frame,
    "the view carries the same type and frame, got " .. tostring(view.frame))
  poll_win(w, { now_ms = 4000 })
  assert(select(2, get_attention(732)) == 4 % #MARK.frames, "the frame should follow the clock")
end)

test("a turning spinner sends no view message, and messages leave the frame out", function()
  write_activity(733, "thinking")
  local instance, messages = load_observing_plugin()
  local w = poll_win(pane_window(733), { now_ms = 1000 }, instance)
  assert(#messages == 1 and messages[1].kind == "initial", "precondition: one initial view")
  assert(messages[1].view.frame == nil, "a message's view leaves the frame out")
  poll_win(w, { now_ms = 2000 }, instance)
  assert(#messages == 1, "the spinner turning alone is not a change to report, got " .. #messages)
  assert(pane_view(733, instance).frame == select(2, instance.get_attention(733)),
    "get_attention_view carries the frame the spinner is on now")
end)

-- ── Read-only rendering ─────────────────────────────────────────────────────

test("neither renderer clears a marker, even on the active tab", function()
  write_activity(101, "stop")
  write_activity(102, "notify")
  poll({ 101, 102 })
  format_tab_title(tab(101, 102, true))
  attention.wrap_title_formatter(function() return "custom title" end)(tab(101, 102, true))
  assert(activity_exists(101), "the active pane's marker must survive rendering")
  assert(activity_exists(102), "the sibling pane's marker must survive rendering")
  assert(get_attention(101) == "stop", "rendering must not touch the cache")
  assert(get_attention(102) == "notify", "rendering must not touch the cache")
end)

test("the tab renders the highest-priority pane, sibling included", function()
  write_activity(111, "review")
  write_activity(112, "stop")
  poll({ 111, 112 })
  local rendered = format_tab_title(tab(111, 112, true))
  assert(type(rendered) == "table", "an attention tab should carry a tint")
  assert(rendered[1].Background.Color == "#12271c", "tint should be the stop color")
  assert(rendered[2].Text:find(MARK.stop .. " ", 1, true),
    "stop outranks review and should be shown")
end)

test("both renderers project the same attention for the same tab", function()
  write_activity(741, "review")
  write_activity(742, "stop")
  poll({ 741, 742 })
  local wrapper_attention
  local wrapper = attention.wrap_title_formatter(function(_, ctx)
    wrapper_attention = ctx.attention
    return "custom title"
  end)
  local default_rendered = format_tab_title(tab(741, 742, false))
  local wrapped_rendered = wrapper(tab(741, 742, false))
  assert(type(default_rendered) == "table" and type(wrapped_rendered) == "table",
    "both renderers should tint the tab")
  assert(default_rendered[1].Background.Color == wrapped_rendered[1].Background.Color,
    "both renderers should pick the same tint")
  assert(default_rendered[2].Text:find(MARK.stop .. " ", 1, true),
    "default renderer should show stop")
  assert(wrapped_rendered[2].Text:find(MARK.stop .. " ", 1, true), "wrapper should show stop")
  assert(wrapper_attention[1] == MARK.stop .. " " and wrapper_attention[2] == "stop"
    and wrapper_attention[3] == "#12271c",
    "ctx.attention should still be indicator, type, color")
end)

-- The glyphs below are the codepoints WezTerm's own `pct_to_glyph` draws.

test("a percentage on the active pane draws WezTerm's gauge before the base, in both renderers", function()
  local drawn = tab(761, 762, false)
  drawn.active_pane.progress = { Percentage = 37 }
  local rendered = format_tab_title(drawn)
  assert(type(rendered) == "table", "the gauge has its own color, so the title is a list")
  assert(rendered[1].Text == " 1: ", "the index comes first, got " .. tostring(rendered[1].Text))
  assert(rendered[2].Foreground.AnsiColor == "Green", "a percentage is green")
  assert(rendered[3].Text == "\u{f0aa0} ", "37% is WezTerm's 37.5% slice")
  assert(rendered[4].Foreground == "Default", "the color stops after the gauge")
  assert(rendered[5].Text == "pane-761 ",
    "the base follows the gauge, got " .. tostring(rendered[5].Text))
  local wrapped = attention.wrap_title_formatter(function() return "base" end)(drawn)
  assert(wrapped[3].Text == "\u{f0aa0} " and wrapped[5].Text == "base ",
    "a manual renderer draws it too")
end)

test("the gauge uses WezTerm's percentage bands", function()
  local bands = {
    { 0, "\u{f0130}" }, { 5, "\u{f0130}" }, { 6, "\u{f0a9e}" }, { 50, "\u{f0aa1}" },
    { 94, "\u{f0aa4}" }, { 95, "\u{f0aa5}" }, { 100, "\u{f0aa5}" },
  }
  for _, band in ipairs(bands) do
    local drawn = tab(763, 764, false)
    drawn.active_pane.progress = { Percentage = band[1] }
    assert(format_tab_title(drawn)[3].Text == band[2] .. " ", band[1] .. "% drew the wrong glyph")
  end
end)

test("an error draws the gauge red and the tab keeps its attention tint", function()
  write_activity(765, "stop")
  poll({ 765, 766 })
  local drawn = tab(765, 766, false)
  drawn.active_pane.progress = { Error = 0 }
  local rendered = format_tab_title(drawn)
  assert(rendered[1].Background.Color == "#12271c", "the stop tint stays")
  assert(rendered[2].Text:find(MARK.stop .. " ", 1, true),
    "the attention indicator stays before the gauge")
  assert(rendered[3].Foreground.AnsiColor == "Red", "an error is red")
  assert(rendered[4].Text == "\u{f0130} ", "an error at 0% is the empty circle")
end)

test("the spinning form, no progress and a sibling's progress draw no gauge", function()
  local plain = format_tab_title(tab(767, 768, false))
  assert(type(plain) == "string", "an untinted tab without a gauge is plain text")
  for _, progress in ipairs({ "Indeterminate", "None" }) do
    local drawn = tab(767, 768, false)
    drawn.active_pane.progress = progress
    assert(format_tab_title(drawn) == plain, progress .. " should draw nothing")
  end
  local drawn = tab(767, 768, false)
  drawn.panes[2].progress = { Percentage = 50 }
  assert(format_tab_title(drawn) == plain, "only the active pane's progress is drawn")
end)

test("a pane that raises on its missing progress field still gets its title", function()
  -- As of WezTerm 20240203-110809-5046fc22, format-tab-title gets a pane object
  -- that has no progress field and raises on the read.
  local drawn = tab(769, 770, false)
  assert(not pcall(function() return drawn.active_pane.progress end), "the double must raise")
  assert(format_tab_title(drawn) == " 1: pane-769 ", "the title is drawn without a gauge")
  local base = function() return "base" end
  assert(attention.wrap_title_formatter(base)(drawn) == " 1: base ",
    "a manual renderer keeps its title too")
end)

test("visible_attention resolves a tab from its GUI pane ids as the renderer does", function()
  write_activity(751, "thinking")
  write_activity(752, "notify")
  poll({ 751, 752 })
  local visible = attention.visible_attention({ 751, "752" })
  local rendered = format_tab_title(tab(751, 752, false))
  assert(visible.type == "notify", "notify outranks thinking, got " .. tostring(visible.type))
  assert(rendered[2].Text:find(visible.indicator, 1, true), "the renderer draws the same indicator")
  assert(visible.glyph == MARK.notify,
    "the glyph is the notify indicator without its space, got " .. tostring(visible.glyph))
  assert(type(visible.priority) == "number" and visible.priority > 0,
    "a typed tab carries its priority")
  local none = attention.visible_attention({ 799 })
  assert(none.type == nil and none.glyph == "" and none.priority == -1,
    "an unwalked pane gives nothing")
end)

test("a thinking tab's glyph is its first frame whatever frame the spinner is on", function()
  write_activity(753, "thinking")
  -- Frame 1 of the wall-clock spinner, so the drawn frame is not the first.
  attention.poll(pane_window(753), fixture_poll_options({ now_ms = 1000 }))
  local frames = attention._active_indicators.thinking_frames
  local visible = attention.visible_attention({ 753 })
  assert(visible.indicator ~= frames[1], "the spinner should be past its first frame")
  assert(visible.glyph == frames[1]:gsub("%s+$", ""),
    "glyph " .. tostring(visible.glyph) .. " is not the first frame")
end)

-- ── Publishing the drawn tab order ─────────────────────────────────────────

-- GUI tab double carrying WezTerm's window_id and tab_id alongside the drawn
-- tab_index, which diverge when tabs are reordered or closed.
local function gui_tab(spec, tab_id, pane_ids, extra)
  if type(spec) == "number" then
    spec = merge({ window_id = spec, tab_id = tab_id, panes = pane_ids }, extra)
  end
  local panes = {}
  for index, pane_id in ipairs(spec.panes) do panes[index] = gui_pane(pane_id) end
  local tab_obj = gui_objects.tab_information({
    tab_id = spec.tab_id, window_id = spec.window_id, tab_index = spec.tab_index or 0,
    is_active = spec.is_active == true, active_pane = panes[1], panes = panes,
    tab_title = spec.tab_title,
  })
  assert(type(tab_obj) == "userdata",
    "the double must be userdata, the way WezTerm's TabInformation is")
  return tab_obj
end

local function draw_single(window_id, tab_id, panes, extra, handler)
  local t = gui_tab(window_id, tab_id, panes, extra)
  return (handler or format_tab_title)(t, { t }), t
end

local function tab_order_path(window_id, incarnation)
  local prefix = incarnation and (#incarnation == 64 and incarnation or hex64(incarnation))
    .. "-" or ""
  return test_dir .. "/tabs/" .. prefix .. window_id .. ".json"
end

local function read_tab_order(window_id, incarnation)
  local content = read_path(tab_order_path(window_id, incarnation))
  return content and decode_json(content) or nil
end

local function rendered_text(rendered)
  if type(rendered) == "string" then return rendered end
  for _, item in ipairs(rendered) do
    if type(item) == "table" and type(item.Text) == "string" then return item.Text end
  end
  return nil
end

local function tab_source_response(socket, incarnation)
  local inc = incarnation
    and (#incarnation == 64 and incarnation or hex64(incarnation)) or hex64("a")
  return '{"schema":1,"command":"tab-source","status":"ok","complete":true,"result":{'
    .. '"socket_path":' .. encode_json_string(socket) .. ',"realm_id":"' .. internal.sha256(socket)
    .. '","incarnation_id":"' .. inc .. '"},"diagnostics":[]}'
end

local function tab_source_from_command(argv)
  return true, tab_source_response(argv[4]), ""
end

-- Expose WEZTERM_UNIX_SOCKET (stripped at startup) so tab-source acquisition runs.
local function with_gui_socket(socket, callback)
  local real_getenv = os.getenv
  return with_override(os, "getenv", function(name)
    if name == "WEZTERM_UNIX_SOCKET" then return socket end
    return real_getenv(name)
  end, callback)
end

local function with_tab_source(run_fn, callback, socket)
  local real_getenv = os.getenv
  local specs = {}
  if run_fn then specs[#specs + 1] = { wezterm, "run_child_process", run_fn } end
  if socket then
    specs[#specs + 1] = { os, "getenv", function(name)
      if name == "WEZTERM_UNIX_SOCKET" then return socket end
      return real_getenv(name)
    end }
  end
  internal.reset_tab_source()
  local ok, err = pcall(with_overrides, specs, callback)
  internal.reset_tab_source()
  assert(ok, err)
end

test("tab source parsing refuses when the plugin manifest is unavailable", function()
  local function unloaded_manifest_runtime(values)
    values.protocol_api = { now_ms = function() return os.time() * 1000 end }
    values.overlays = { report_error_once = function() end }
    values.reader = {}
    values.titles = {}
    return dofile(repo_root .. "/plugin/runtime.lua")().bind(values)
  end
  local degraded = unloaded_manifest_runtime({ M = {} })
  assert(degraded.parse_tab_source_response(tab_source_response("/test/gui.sock")) == nil)
  local writer = unloaded_manifest_runtime({
    M = { _active_integration_root = writer_root, _active_writer_installed = true },
    wezterm = { run_child_process = function() return true, tab_source_response("/test/gui.sock"),
      "" end },
  })
  writer.acquire_tab_source("/test/gui.sock")
  assert(writer.tab_source_status() == "unavailable")
end)

test("tab source acquisition is single flight and rejects stale completion", function()
  local calls = 0
  with_tab_source(function(args)
    calls = calls + 1
    internal.acquire_tab_source("/test/gui.sock")
    assert(calls == 1, "another window must not start overlapping acquisition")
    return true, tab_source_response(args[4]), ""
  end, function()
    internal.acquire_tab_source("/test/gui.sock")
    assert(calls == 1 and internal.tab_source().socket_path == "/test/gui.sock")
    internal.acquire_tab_source("/test/gui.sock")
    assert(calls == 1, "successful identity is reused")
  end)
  with_tab_source(function(args)
    internal.reset_tab_source()
    return true, tab_source_response(args[4]), ""
  end, function()
    internal.acquire_tab_source("/test/gui.sock")
    assert(internal.tab_source() == nil, "a late completion cannot revive a previous generation")
  end)
end)

test("a failed source acquisition backs off before it runs again", function()
  local calls = 0
  with_tab_source(function()
    calls = calls + 1
    return false, "", "unused failure text"
  end, function()
    internal.acquire_tab_source("/test/failed.sock")
    internal.acquire_tab_source("/test/failed.sock")
    assert(calls == 1 and internal.tab_source() == nil, "retry waits for its backoff")
    local sample = tab_source_response("/test/gui.sock")
    assert(not internal.parse_tab_source_response(
      sample:gsub('"complete":true', '"complete":false')))
    assert(not internal.parse_tab_source_response(sample:gsub('"realm_id":"[a-f0-9]+"',
      '"realm_id":"' .. hex64("0") .. '"')))
    assert(not internal.parse_tab_source_response("{}"))
  end)
  drain_errors()
end)

test_cases({
  { name = "a window drawn before its source is answered is published once, under the source",
    win = { 9793, 9794, 9795 }, socket = "/test/gui.sock", run_fn = tab_source_from_command,
    schema = 2, after = function(pub, before_draw)
      assert(pub.published_at_ms >= before_draw and pub.published_at_ms <= os.time() * 1000)
      local foreign = tab_order_path(9793, "b")
      write_file(foreign, "foreign")
      local polling = window_double({ window_id = 9799, tabs = {} })
      attention.poll(polling, { gui_windows = { polling } })
      assert(not path_exists(tab_order_path(9793, "a")) and read_path(foreign) == "foreign")
      os.remove(foreign)
    end },
  { name = "a window drawn while a failed source run waits for its retry is published under the source",
    win = { 9837, 9838, 9839 }, socket = "/test/retried.sock", fail_until = 1,
    redraw_after_first = true, waits = { 60 }, calls = 2, schema = 2,
    err = "wait for a retry", err_count = 1 },
  -- The first run, then one retry after each of the 2, 5, 10 and 30 s waits.
  { name = "a held tab order is published without a source once every retry has failed",
    win = { 9843, 9844, 9845 }, socket = "/test/never-answers.sock", fail_until = 5,
    waits = { 60, 60, 60, 60, 60 }, calls = 5, schema = 1,
    err = "without source identity", err_count = 2,
    after = function(_, _, advance)
      advance(300)
      internal.acquire_tab_source("/test/never-answers.sock")
      assert(internal.tab_source(), "a later retry still answers")
      draw_single(9846, 9847, { 9848 })
      assert(path_exists(tab_order_path(9846, "a")))
      os.remove(tab_order_path(9846, "a"))
    end },
  { name = "a held tab order is published without a source once no answer can come",
    win = { 9840, 9841, 9842 }, socket = "/test/unanswered.sock", drop_child_process = true,
    run_fn = function() error("the tab source is not asked for in this case") end, schema = 1 },
}, function(case)
  local window_id = case.win[1]
  local unsourced = tab_order_path(window_id)
  local sourced = tab_order_path(window_id, "a")
  local calls = 0
  local run_fn = case.run_fn
  if case.fail_until then
    run_fn = function(args)
      calls = calls + 1
      if calls <= case.fail_until then return false, "", "unused failure text" end
      return true, tab_source_response(args[4]), ""
    end
  end
  local before_draw = math.floor(os.time() * 1000)
  with_clock(function(advance)
    with_tab_source(run_fn, function()
      local drawn = gui_tab(window_id, case.win[2], { case.win[3] })
      format_tab_title(drawn, { drawn })
      assert(not path_exists(unsourced) and not path_exists(sourced), "held before source")
      if case.drop_child_process then wezterm.run_child_process = nil end
      if case.redraw_after_first then
        internal.acquire_tab_source(case.socket)
        format_tab_title(drawn, { drawn })
        assert(not path_exists(unsourced), "held while retry waits")
      end
      for _, wait_seconds in ipairs(case.waits or { 0 }) do
        assert(not path_exists(unsourced), "held before source run")
        if wait_seconds > 0 then advance(wait_seconds) end
        internal.acquire_tab_source(case.socket)
      end
      if case.calls then assert(calls == case.calls, "got " .. calls .. " calls") end
      local pub = assert(read_tab_order(window_id, case.schema == 2 and "a" or nil))
      assert(pub.schema == case.schema)
      if case.schema == 2 then
        assert(pub.source.socket_path == case.socket and not path_exists(unsourced))
      else
        assert(pub.source == nil)
      end
      if case.after then case.after(pub, before_draw, advance) end
    end, case.socket)
  end)
  if case.err then
    local errors = assert_errors_contain(case.err, case.err_count)
    if case.err_count == 2 then assert(errors[2]:find(case.err, 1, true)) end
  end
  os.remove(unsourced)
  os.remove(sourced)
end)

test("a legacy tab order this process never wrote survives its window's sourced one", function()
  local foreign = tab_order_path(9796)
  write_file(foreign, "from an exited GUI")
  with_tab_source(tab_source_from_command, function()
    internal.acquire_tab_source("/test/gui.sock")
    draw_single(9796, 9797, { 9798 })
  end)
  assert(path_exists(tab_order_path(9796, "a")))
  assert(read_path(foreign) == "from an exited GUI", "a file this process did not write is sweep's")
  os.remove(foreign)
end)

test("a window first published without a source keeps that one file after the source arrives", function()
  local drawn = gui_tab(9830, 9831, { 9832 })
  local legacy = tab_order_path(9830)
  with_tab_source(nil, function()
    format_tab_title(drawn, { drawn })
    assert(path_exists(legacy), "with no source to wait for, the first draw publishes unsourced")
    with_override(wezterm, "run_child_process", tab_source_from_command, function()
      internal.acquire_tab_source("/test/gui.sock")
    end)
    write_activity(9832, "stop")
    poll({ 9832 })
    format_tab_title(drawn, { drawn })
    draw_single(9829, 9828, { 9827 })
  end)
  assert(not path_exists(tab_order_path(9830, "a")), "the window is not given a second file")
  local publication = assert(read_tab_order(9830))
  assert(publication.schema == 1 and publication.tabs[1].text:find(MARK.stop .. " ", 1, true),
    "the changed bar is written to the window's one file")
  assert(path_exists(tab_order_path(9829, "a")),
    "a window first drawn after the answer is published under the source")
  os.remove(legacy)
  os.remove(tab_order_path(9829, "a"))
  os.remove(test_dir .. "/9832")
end)

test("a config reload moves a window to its sourced tab order and removes its own unsourced one", function()
  -- Without an installed writer the plugin has no source to wait for and publishes unsourced.
  local bare_root = test_dir .. "/root-before-install"
  mkdir_p(bare_root)
  load_test_plugin({ integration_root = bare_root })
  local draw_before = latest_handler("format-tab-title")
  drain_warnings()
  local _, own = draw_single(9870, 9871, { 9872 }, nil, draw_before)
  local _, rewritten = draw_single(9873, 9874, { 9875 }, nil, draw_before)
  assert(path_exists(tab_order_path(9870)) and path_exists(tab_order_path(9873)),
    "precondition: both windows are published unsourced")
  write_file(tab_order_path(9873), "another GUI's window 9873")
  with_override(wezterm, "run_child_process", tab_source_from_command, function()
    local after = load_test_plugin()
    local draw_after = latest_handler("format-tab-title")
    after._internal.acquire_tab_source("/test/gui.sock")
    draw_after(own, { own })
    draw_after(rewritten, { rewritten })
  end)
  local owned_path = tab_order_path(9870, "a")
  local rewritten_path = tab_order_path(9873, "a")
  assert(path_exists(owned_path) and path_exists(rewritten_path),
    "after the reload both windows are published under the source")
  assert(not path_exists(tab_order_path(9870)),
    "the unsourced file this GUI wrote before the reload is removed")
  assert(read_path(tab_order_path(9873)) == "another GUI's window 9873",
    "a file another GUI rewrote is not this GUI's to remove")
  for _, path in ipairs({ owned_path, rewritten_path, tab_order_path(9873) }) do os.remove(path) end
end)

local function tab_orders_naming(window_id, pane_id)
  local found = {}
  for _, path in ipairs(wezterm.glob(test_dir .. "/tabs/*.json")) do
    local ok, pub = pcall(decode_json, read_path(path) or "")
    if ok and type(pub) == "table" and pub.window_id == window_id
        and pub.tabs[1] and pub.tabs[1].marker_ids[1] == tostring(pane_id) then
      found[#found + 1] = path
    end
  end
  return found
end

test("two GUIs drawing the same window id never remove each other's tab order", function()
  -- Second GUI has no writer/source, so it shares the unsourced path (window ids restart per GUI).
  local other_root = test_dir .. "/root-without-writer"
  mkdir_p(other_root)
  local other = load_test_plugin({ integration_root = other_root })
  local other_format = assert(latest_handler("format-tab-title"))
  drain_warnings()
  poll({ 9862 })
  other.poll(pane_window(9863))
  local mine = gui_tab(9860, 9861, { 9862 })
  local theirs = gui_tab(9860, 9861, { 9863 })
  local shared = tab_order_path(9860)
  local sourced = tab_order_path(9860, "a")
  local other_drew = false
  local real_remove = os.remove
  with_tab_source(tab_source_from_command, function()
    -- Race: the other GUI rewrites the shared path between this process's read and remove.
    with_override(os, "remove", function(target)
      if target == shared and not other_drew then
        other_drew = true
        other_format(theirs, { theirs })
      end
      return real_remove(target)
    end, function()
      format_tab_title(mine, { mine })
      internal.acquire_tab_source("/test/gui.sock")
      format_tab_title(mine, { mine })
      if not other_drew then
        other_drew = true
        other_format(theirs, { theirs })
      end
    end)
  end, "/test/gui.sock")
  local their_order = read_path(shared)
  assert(their_order and decode_json(their_order).tabs[1].marker_ids[1] == "9863",
    "the other GUI's tab order must survive this one's draws")
  assert(path_exists(sourced), "this GUI's window is published under its source")
  local listed = tab_orders_naming(9860, 9862)
  assert(#listed == 1 and listed[1] == sourced,
    "this GUI's window must be listed once, got " .. #listed)
  os.remove(shared)
  os.remove(sourced)
end)

test("a window publishes its drawn order once every one of its tabs is drawn", function()
  write_activity(9820, "stop")
  poll({ 9820, 9821 })
  local first = gui_tab(9800, 9810, { 9820 })
  local second = gui_tab(9800, 9811, { 9821 }, { tab_index = 1 })
  local bar = { first, second }
  local first_drawn = format_tab_title(first, bar)
  assert(not path_exists(tab_order_path(9800)),
    "a window with a tab still undrawn publishes nothing")
  local second_drawn = format_tab_title(second, bar)
  local published = assert(read_tab_order(9800), "the drawn window should be published")
  assert(published.schema == 1, "the file carries its own schema")
  assert(published.window_id == 9800, "the file names the window it describes")
  assert(type(published.published_at_ms) == "number", "the file says when it was written")
  assert(#published.tabs == 2, "both tabs should be there, got " .. tostring(#published.tabs))
  assert(published.tabs[1].number == 1 and published.tabs[2].number == 2,
    "the numbers are the ones the bar draws")
  assert(published.tabs[1].text == rendered_text(first_drawn)
      and published.tabs[2].text == rendered_text(second_drawn),
      "the text is what those calls drew")
  assert(published.tabs[1].marker_ids[1] == seeded_key(9820)
      and published.tabs[2].marker_ids[1] == "9821",
    "each tab carries the keys its panes are cached under")
  -- Byte-for-byte check: the external reader requires sorted keys and unquoted integers.
  assert(read_path(tab_order_path(9800)) == string.format(
    '{"published_at_ms":%d,"schema":1,"tabs":['
      .. '{"marker_ids":["' .. seeded_key(9820) .. '"],"number":1,"text":%s},'
      .. '{"marker_ids":["9821"],"number":2,"text":%s}],"window_id":9800}\n',
    published.published_at_ms, encode_json_string(published.tabs[1].text),
    encode_json_string(published.tabs[2].text)),
    "the published bytes are sorted keys and unquoted integers")
end)

test("a redraw that draws the same thing writes no file", function()
  write_activity(9822, "stop")
  poll({ 9822 })
  local first = gui_tab(9801, 9812, { 9822 })
  local second = gui_tab(9801, 9813, { 9823 }, { tab_index = 1 })
  local bar = { first, second }
  format_tab_title(first, bar)
  format_tab_title(second, bar)
  assert(path_exists(tab_order_path(9801)), "the first draw publishes")
  assert(os.remove(tab_order_path(9801)), "the published file should be removable")
  format_tab_title(first, bar)
  format_tab_title(second, bar)
  assert(not path_exists(tab_order_path(9801)), "an unchanged bar must not write on the GUI thread")
  write_activity(9823, "notify")
  poll({ 9822, 9823 })
  format_tab_title(first, bar)
  local changed_drawn = format_tab_title(second, bar)
  local published = assert(read_tab_order(9801), "a changed bar publishes the whole window again")
  assert(published.tabs[2].text == rendered_text(changed_drawn),
    "the republished text is the changed one")
  assert(published.tabs[2].text:find(MARK.notify .. " ", 1, true),
    "the changed tab draws the notify glyph")
end)

do
  local function bar_of(window_id, first_tab, tabs)
    local bar = {}
    for index = 1, tabs do
      local id = first_tab + index - 1
      bar[index] = gui_tab(window_id, id, { id }, { tab_index = index - 1 })
    end
    return bar
  end

  local function draw_bar(bar)
    for _, tab in ipairs(bar) do format_tab_title(tab, bar) end
  end

  test("closing a tab writes the published tab order once", function()
    local path = tab_order_path(9890)
    local real_open = io.open
    local writes = 0
    local function redraw(first_tab, tabs)
      writes = 0
      draw_bar(bar_of(9890, first_tab, tabs))
      return read_tab_order(9890).tabs
    end
    with_override(io, "open", function(target, mode)
      if mode == "w" and target:sub(1, #path) == path then writes = writes + 1 end
      return real_open(target, mode)
    end, function()
      redraw(20001, 20)
      assert(writes == 1, "the first draw wrote " .. writes .. " times")
      -- Every tab after the closed one draws a new number.
      local after = redraw(20002, 19)
      assert(writes == 1, "closing the first of 20 tabs wrote " .. writes .. " times")
      assert(#after == 19 and after[1].text == " 1: pane-20002 " and after[19].text == " 19: pane-20020 ",
        "the file is the bar after the close, got " .. after[1].text .. "to" .. after[#after].text)
      local last = redraw(20020, 1)
      assert(writes == 1, "closing all but one tab wrote " .. writes .. " times")
      assert(#last == 1 and last[1].text == " 1: pane-20020 ", "the file is the tab that is left")
    end)
  end)

  test("a new title on a tab that is not the last is published by the same redraw", function()
    local function redraw(title)
      draw_bar({
        gui_tab(9891, 9892, { 9893 }, { tab_title = title }),
        gui_tab(9891, 9894, { 9895 }, { tab_index = 1 }),
      })
      return read_tab_order(9891).tabs[1].text
    end
    assert(redraw("before"):find("before", 1, true), "precondition: the first draw is published")
    local text = redraw("after")
    assert(text:find("after", 1, true), "the file still says " .. text)
  end)

  test("a redraw reads each tab's id no more often when the bar has more tabs", function()
    local function reads_per_tab(window_id, first_tab, tabs)
      local bar = bar_of(window_id, first_tab, tabs)
      local reads = 0
      for _, tab in ipairs(bar) do
        local meta = getmetatable(tab)
        local read = meta.__index
        meta.__index = function(self, key)
          if key == "tab_id" then reads = reads + 1 end
          return read(self, key)
        end
      end
      draw_bar(bar)
      reads = 0
      draw_bar(bar)
      return reads / tabs
    end
    local few, many = reads_per_tab(9896, 21001, 10), reads_per_tab(9897, 22001, 60)
    assert(few > 0, "precondition: the reads are counted")
    assert(many <= few, string.format("%.1f reads a tab with 60 tabs, %.1f with 10", many, few))
  end)

  test("a bar is not published while one of its tabs has never been drawn", function()
    local first = gui_tab(9902, 9903, { 9904 })
    local last = gui_tab(9902, 9905, { 9906 }, { tab_index = 1 })
    -- WezTerm logs a title callback that raises and goes on to the next tab
    -- (`call_format_tab_title`, as of WezTerm 20260905-195314-b99b1ca2).
    format_tab_title(last, { first, last })
    assert(not path_exists(tab_order_path(9902)), "a bar without its first tab was published")
    draw_bar({ first, last })
    local published = read_tab_order(9902)
    assert(published and #published.tabs == 2, "the next whole redraw is not published")
  end)

  -- A write that fills the file's buffer can fail in `write`. A shorter one
  -- fails only in `close`, which writes the buffer out.
  local function open_on_full_disk(failing)
    return function(real_open, target, mode)
      local file = assert(real_open(target, mode))
      local function step(name, ...)
        local done, err = file[name](file, ...)
        if name == failing then return nil, "disk full" end
        return done, err
      end
      return {
        write = function() return step("write", "{") end,
        close = function() return step("close") end,
      }
    end
  end

  test_cases({
    { name = "a long tab order that does not fit on the disk is written by the next redraw",
      window_id = 9907, owner = io, field = "open", err = "failed to finish",
      fail = open_on_full_disk("write") },
    { name = "a short tab order that does not fit on the disk is written by the next redraw",
      window_id = 9918, owner = io, field = "open", err = "failed to finish",
      fail = open_on_full_disk("close") },
    { name = "a tab order that cannot be moved into place is written by the next redraw",
      window_id = 9912, owner = os, field = "rename", err = "failed to place",
      fail = function() return nil, "refused" end },
    { name = "a window's first tab order that cannot be written is written by the next redraw",
      window_id = 9915, never_published = true, owner = io, field = "open", err = "failed to write",
      fail = function() return nil, "refused" end },
  }, function(case)
    local window_id = case.window_id
    local path = tab_order_path(window_id)
    local function redraw(title)
      draw_bar({
        gui_tab(window_id, window_id + 1, { window_id + 1 }, { tab_title = title }),
        gui_tab(window_id, window_id + 2, { window_id + 2 }, { tab_index = 1 }),
      })
    end
    if not case.never_published then redraw("before") end
    local before = read_path(path)
    assert((before == nil) == (case.never_published == true),
      "precondition: only a window never published starts without a file")
    local real = case.owner[case.field]
    -- The second argument is a mode for io.open and the new name for os.rename.
    with_override(case.owner, case.field, function(target, second)
      if (second == "w" or second == path) and target:sub(1, #path) == path then
        return case.fail(real, target, second)
      end
      return real(target, second)
    end, function() redraw("after") end)
    assert(read_path(path) == before, "a write that failed changed the file")
    assert_errors_contain(case.err, 1)
    redraw("after")
    local published = read_tab_order(window_id)
    assert(published and published.tabs[1].text:find("after", 1, true),
      "the redraw after it did not write")
  end)
end

test("a zoomed tab publishes every pane and draws the mark of a pane the zoom hides", function()
  write_activity(9852, "stop")
  -- The mux tab holds both panes; WezTerm hands format-tab-title only the zoomed one.
  poll_tabs(9850, { mux_tab(9851, { 9852, 9853 }) }, { now_unix_ns = fixture_now })
  local drawn, zoomed = draw_single(9850, 9851, { 9853 })
  local rendered = rendered_text(drawn)
  local ids = assert(read_tab_order(9850), "the window should be published").tabs[1].marker_ids
  assert(#ids == 2 and ids[1] == seeded_key(9852) and ids[2] == "9853",
    "the published tab names both panes in the mux's order, got " .. encode_json(ids))
  assert(rendered:find(MARK.stop, 1, true),
    "the bar should draw the hidden pane's mark, got " .. rendered)
  local wrapped = rendered_text(
    attention.wrap_title_formatter(function() return "base" end)(zoomed))
  assert(wrapped:find(MARK.stop, 1, true),
    "a wrapped title formatter should draw the hidden pane's mark, got " .. wrapped)
end)

test("a mux-client pane drawn before any poll shows no other pane's attention", function()
  write_activity(9746, "stop")
  -- Poll twice so pane 9747's settled title locks in under marker id 9746.
  for _ = 1, 2 do
    attention.poll(pane_window({
      id = 9747, published = 9746, domain = "unix", title = "server-job",
    }))
  end
  -- Distinct unpolled client pane whose GUI-local id happens to be 9746.
  pane_window({ id = 9746, domain = "unix" }, { window_id = 9748 })
  local text = rendered_text(draw_single(9748, 9749, { 9746 }))
  assert(not text:find(MARK.stop, 1, true),
    "the local number names another pane's markers, got " .. text)
  assert(not text:find("server-job", 1, true), "nor the other pane's settled title, got " .. text)
  assert(#assert(read_tab_order(9748)).tabs[1].marker_ids == 0,
    "and is not published as this tab's")
  os.remove(test_dir .. "/9746")
end)

test("two windows publish their own orders into their own files", function()
  local right_first = gui_tab(9804, 9816, { 9825 })
  local right_second = gui_tab(9804, 9817, { 9826 }, { tab_index = 1 })
  poll({ 9824, 9825, 9826 })
  draw_single(9803, 9815, { 9824 })
  format_tab_title(right_first, { right_first, right_second })
  assert(not path_exists(tab_order_path(9804)),
    "one window's complete bar does not complete another's")
  format_tab_title(right_second, { right_first, right_second })
  local one = assert(read_tab_order(9803), "the one-tab window should be published")
  local two = assert(read_tab_order(9804), "the two-tab window should be published")
  assert(#one.tabs == 1 and #two.tabs == 2, "each file holds only the tabs of its own window")
  assert(one.tabs[1].marker_ids[1] == "9824" and two.tabs[1].marker_ids[1] == "9825",
    "each file holds its own window's panes")
end)

local function publish_window(window_id, tab_id, pane_id)
  draw_single(window_id, tab_id, { pane_id })
  assert(path_exists(tab_order_path(window_id)), "the window should be published")
end

-- A closed window's own bar never redraws, so a surviving window's poll
-- detects closure from both gui_windows() and mux.all_windows().
local function poll_with_inventory(polling_window_id, live_window_ids)
  for id in pairs(mux_windows_by_id) do mux_windows_by_id[id] = nil end
  local live = {}
  for index, id in ipairs(live_window_ids) do
    live[index] = window_double({ window_id = id, tabs = {} })
  end
  attention.poll(pane_window(9899, { window_id = polling_window_id }),
    { gui_windows = function() return live end })
end

test_cases({
  { name = "a window that has closed has its tab order withdrawn by a surviving window's poll",
    target = 9805, publish = { { 9805, 9818, 9827 }, { 9806, 9819, 9828 } },
    steps = {
      { { 9805, 9806 }, true, 9806 }, { { 9806 }, false, 9806 }, { { 9806 }, false },
    } },
  { name = "a tab order this process did not write is left for sweep",
    target = 9807, write = '{"published_at_ms":1,"schema":1,"tabs":[],"window_id":9807}\n',
    steps = { { { 9806 }, true } } },
  { name = "a closed window's tab order another process rewrote is not withdrawn",
    target = 9833, poller = 9836, reset = true, publish = { { 9833, 9834, 9835 } },
    write = "another GUI's window 9833", steps = { { { 9836 }, true } } },
  { name = "an unreadable window inventory withdraws nothing",
    target = 9808, publish = { { 9808, 9820, 9829 } },
    steps = { { "inventory_error", true }, { { 9806 }, false } } },
  { name = "a window id reused after withdrawal publishes again",
    target = 9809, publish = { { 9809, 9821, 9830 } },
    steps = { { { 9806 }, false }, { "republish", true }, { { 9806 }, false } } },
}, function(case)
  if case.reset then internal.reset_tab_source() end
  local target_path = tab_order_path(case.target)
  for _, spec in ipairs(case.publish or {}) do publish_window(spec[1], spec[2], spec[3]) end
  if case.write then write_file(target_path, case.write) end
  local poller = case.poller or 9806
  for index, step in ipairs(case.steps) do
    if step[1] == "republish" then
      local first = case.publish[1]
      publish_window(first[1], first[2], first[3])
    elseif step[1] == "inventory_error" then
      attention.poll(pane_window(9899, { window_id = poller }),
        { gui_windows = function() error("inventory unavailable") end })
    else
      poll_with_inventory(poller, step[1])
    end
    assert(path_exists(target_path) == step[2], "step " .. index)
    if step[3] then assert(path_exists(tab_order_path(step[3]))) end
  end
  if case.write then
    assert(read_path(target_path) == case.write)
    os.remove(target_path)
  end
end)

test_cases({
  { name = "the published ids are the translated ones, not the window's local ids",
    win = { 9802, 9814, 9830 }, translated = 9840 },
  { name = "a claimed pane publishes its cache key, not the local pane id",
    win = { 9805, 9818, 9850 }, claimed = true },
}, function(case)
  local expected
  if case.claimed then
    materialize_state_case()
    poll_v2(v2_pane(case.win[3]))
    expected = internal.address_cache_key(WIRE_SAMPLE.address)
  else
    write_activity(case.translated, "stop")
    attention.poll(pane_window({ id = case.win[3], published = case.translated, domain = "mux" }))
    expected = tostring(case.translated)
  end
  draw_single(case.win[1], case.win[2], { case.win[3] })
  local published = assert(read_tab_order(case.win[1]))
  assert(published.tabs[1].marker_ids[1] == expected)
end)

-- ── Focus-aware acknowledgement ─────────────────────────────────────────────

-- Mirrors the real command's lock check: writes ack.json only if event_id is still current.
local function acknowledge_in(dir, arguments)
  local address, flag = parse_address_flags(arguments)
  local launch_id = flag("launch%-id")
  local event_id = flag("activity%-event%-id")
  local launch_root = fixture_pane_dir(address, dir) .. "/launches/" .. launch_id
  local binding_id = decode_json(read_path(launch_root .. "/current-binding.json")).binding_id
  local records_root = launch_root .. "/bindings/" .. binding_id
  local current = read_path(records_root .. "/activity.json")
  local disposition = "ignored"
  if current and decode_json(current).event_id == event_id then
    write_sample(records_root .. "/ack.json", "acknowledgement", {
      address = address, launch_id = launch_id, target = decode_json(current).target,
      activity_event_id = event_id, event_id = next_event_id(),
      written_at_unix_ns = "00000000020000000000",
    })
    disposition = "applied"
  end
  return plugin_ok("plugin acknowledge", disposition)
end

local function acknowledging_answer(argv)
  return acknowledge_in(test_dir, assert(plugin_arguments(argv), "not an attention command line"))
end

local function poll_acks(spec)
  local window
  local spawned = with_plugin_command(acknowledging_answer,
    function() window = poll_focused(spec) end)
  return spawned, window
end

test("a focused poll acknowledges only the active pane", function()
  local event_id = write_activity(801, "notify")
  write_activity(802, "stop")
  local spawned, w = poll_acks({ panes = { 801, 802 }, active_pane_id = 801 })
  assert(#spawned == 1, "one acknowledgement runs, got " .. #spawned)
  local wire = seeded_wire(801)
  assert(spawned[1][1] == "env" and spawned[1][2] == "WEZTERM_ATTENTION_DIR=" .. test_dir,
    "the state directory is handed to the command")
  assert(plugin_arguments(spawned[1]) == table.concat({
    "plugin", "acknowledge", "--realm-id", wire.address.realm_id,
    "--incarnation-id", wire.address.incarnation_id, "--pane-id", "801",
    "--launch-id", wire.launch_id, "--activity-event-id", event_id,
  }, " "), "the command names the pane, its launch and the event shown: "
    .. tostring(plugin_arguments(spawned[1])))
  assert(activity_exists(801), "acknowledgement must never remove the activity")
  assert(get_attention(801) == nil, "the acknowledged activity is gone from the tab at once")
  assert(get_attention(802) == "stop", "the sibling cache entry should remain")
  assert(#w.status_writes == 0 and #w.title_writes == 0,
    "the plugin must not write status or title text")
end)

test_cases({
  { name = "an unfocused poll acknowledges nothing and performs no action",
    seed = { { 811, "notify" }, { 812, "stop" } }, panes = { 811, 812 },
    win_spec = { active_pane_id = 811 }, check_pane = 811, no_actions = true },
  { name = "a stale update-status pane is never acknowledgement authority",
    seed = { { 951, "notify" } }, panes = { 951, 952 },
    win_spec = { focused = true, active_pane_id = 952 }, stale_event_pane = 951, check_pane = 951 },
  { name = "a focused window with no active pane acknowledges nothing",
    seed = { { 821, "notify" } }, panes = { 821 },
    win_spec = { focused = true, active_pane_id = nil }, check_pane = 821, no_actions = true },
  { name = "a stop hidden behind a higher-ranked review flag is not acknowledged",
    review_ranked = 83 },
}, function(case)
  local window, opts, instance
  if case.review_ranked then
    local wire = materialize_v2_fixture(case.review_ranked)
    instance = load_test_plugin({
      renderer = "manual", priority = { "thinking", "stop", "notify", "review" },
    })
    window = pane_window(v2_pane(case.review_ranked, wire), true)
  else
    for _, entry in ipairs(case.seed) do write_activity(entry[1], entry[2]) end
    window = tab_window(case.panes, case.win_spec)
    opts = case.stale_event_pane and { active_pane = pane_from_entry(case.stale_event_pane) } or nil
  end
  local spawned = with_plugin_command(acknowledging_answer, function()
    poll_win(window, opts, instance)
  end)
  assert(#spawned == 0, "expected no acknowledgement command, got " .. #spawned)
  if case.check_pane then assert(get_attention(case.check_pane) == "notify") end
  if case.no_actions then assert(#window.actions == 0) end
end)

test_cases({
  { name = "visiting the sibling pane acknowledges its activity",
    seed = { { 401, "stop" }, { 402, "notify" } }, panes = { 401, 402 }, active = 401,
    visit_sibling = 402 },
  { name = "a new activity is shown again after an older one was acknowledged",
    seed = { { 931, "notify" } }, panes = { 930, 931 }, active = 931, rewrite = 931 },
  { name = "an acknowledgement survives a plugin reload",
    seed = { { 947, "notify" } }, panes = { 940, 947 }, active = 947, reload = 947 },
}, function(case)
  local events = {}
  for _, entry in ipairs(case.seed) do events[entry[1]] = write_activity(entry[1], entry[2]) end
  poll_acks({ panes = case.panes, active_pane_id = case.active })
  if case.visit_sibling then
    assert(not acknowledgement_exists(case.visit_sibling))
    local spawned = poll_acks({ panes = case.panes, active_pane_id = case.visit_sibling })
    assert(#spawned == 1 and plugin_arguments(spawned[1]):find(
      "--activity-event-id " .. events[case.visit_sibling], 1, true))
    assert(get_attention(case.visit_sibling) == nil)
  elseif case.rewrite then
    assert(get_attention(case.rewrite) == nil)
    write_activity(case.rewrite, "notify")
    poll(case.panes)
    assert(get_attention(case.rewrite) == "notify")
  elseif case.reload then
    assert(acknowledgement_exists(case.reload))
    local reloaded = load_test_plugin()
    poll_win(tab_window(case.panes), nil, reloaded)
    assert(activity_exists(case.reload) and reloaded.get_attention(case.reload) == nil)
  end
end)

local function acknowledgement_failed(code, message)
  return plugin_err("plugin acknowledge", code, message)
end

local function ack_refused()
  return acknowledgement_failed("claim_stale",
    "the pane's claim does not name the launch the pane published")
end

local function ack_lock_timeout()
  return acknowledgement_failed("probe_unavailable", "state lock timed out")
end

local function ack_silent()
  return false, ""
end

local function ack_ignored()
  return plugin_ok("plugin acknowledge", "ignored")
end

local function ack_spawn_error()
  error("spawn failed")
end

test_cases({
  -- Past every backoff wait: a refusal stands for this event.
  { name = "a refused acknowledgement leaves the activity visible, says why once, and is not retried",
    panes = { 943 }, steps = { 0, 0, 600 }, answer = ack_refused,
    runs = 1, state = "notify", err = "claim_stale", err_count = 1, replace_with_stop = true },
  { name = "an acknowledgement that failed in a way that can pass is tried again after a wait",
    panes = { 9431, 9432, 9433 }, steps = { 0, 0, 60 }, check_step2 = 1,
    answers_by_pane = {
      [9431] = { ack_lock_timeout, acknowledging_answer },
      [9432] = { ack_spawn_error, acknowledging_answer },
      [9433] = { ack_silent, acknowledging_answer },
    },
    runs = 2, state = ABSENT, err_count = 1 },
  -- The reader and the command can disagree about which activity is shown. An
  -- answer is an answer: asking again on every poll would change nothing.
  { name = "an acknowledgement the command answered is not asked again for that event",
    panes = { 9434 }, steps = { 0, 0, 0 }, runs = 1, state = "notify", answer = ack_ignored },
  { name = "a command that answers nothing is said to predate the plugin",
    panes = { 9435 }, steps = { 0 }, runs = 1, answer = ack_silent,
    err = "may predate this plugin", err_count = 1,
    error_parts = { { 1, "scripts/install-cli.sh" }, { 1, writer_root } } },
  { name = "each different failure of a pane's command is logged once",
    panes = { 9436 }, steps = { 0, 60, 60 }, runs = 3, err_count = 2,
    answers = { ack_lock_timeout, ack_silent, ack_silent },
    error_parts = { { 2, "may predate this plugin" } } },
}, function(case)
  for _, pane_id in ipairs(case.panes) do
    write_activity(pane_id, "notify")
    local runs = 0
    local answers = case.answers_by_pane and case.answers_by_pane[pane_id] or case.answers
    with_clock(function(advance)
      with_plugin_command(function(argv)
        runs = runs + 1
        return (answers and answers[runs] or case.answer)(argv)
      end, function()
        for index, wait_seconds in ipairs(case.steps) do
          if wait_seconds > 0 then advance(wait_seconds) end
          poll_focused(pane_id)
          if index == 2 and case.check_step2 then assert(runs == case.check_step2) end
        end
      end)
    end)
    assert(runs == case.runs, "pane " .. pane_id .. ": expected " .. case.runs .. ", got " .. runs)
    if case.state ~= nil then assert(get_attention(pane_id) == unwrap(case.state)) end
    if case.err_count then
      local errors = assert_errors_contain(case.err, case.err_count)
      for _, part in ipairs(case.error_parts or {}) do
        assert(errors[part[1]]:find(part[2], 1, true), tostring(errors[part[1]]))
      end
    end
    if case.replace_with_stop then
      write_activity(pane_id, "stop")
      local spawned = poll_acks(pane_id)
      assert(#spawned == 1 and get_attention(pane_id) == nil)
    end
  end
end)

test("the focused tab says to rebuild while the command answers nothing, until it answers", function()
  local warning = "⚠ rebuild attention · "
  write_activity(9437, "notify")
  with_plugin_command(function() return false, "" end, function() poll_focused(9437) end)
  drain_errors()
  local focused = gui_tab(9830, 9831, { 9437 }, { is_active = true })
  local other = gui_tab(9830, 9832, { 9438 }, { tab_index = 1 })
  local bar = { focused, other }
  local focused_drawn = rendered_text(format_tab_title(focused, bar))
  local other_drawn = rendered_text(format_tab_title(other, bar))
  assert(focused_drawn:find(warning, 1, true),
    "the focused tab carries the warning, got " .. focused_drawn)
  assert(not other_drawn:find(warning, 1, true), "only the focused tab does, got " .. other_drawn)
  local published = assert(read_tab_order(9830), "the drawn window should be published")
  assert(not published.tabs[1].text:find(warning, 1, true),
    "the published order names tabs, not the warning, got " .. published.tabs[1].text)
  local wrapped = rendered_text(
    attention.wrap_title_formatter(function() return "base" end)(focused, bar))
  assert(wrapped:find(warning .. "base", 1, true),
    "a manual renderer draws it too, got " .. wrapped)
  write_activity(9439, "notify")
  poll_acks(9439)
  local after = rendered_text(format_tab_title(focused, bar))
  assert(not after:find(warning, 1, true), "a command that answers clears it, got " .. after)
end)

test("the published tab order leaves the progress gauge out", function()
  -- Use "stop": an empty tab or advancing spinner redraws on publish anyway and masks leaks.
  write_activity(9852, "stop")
  poll({ 9852 })
  local drawn = gui_tab(9850, 9851, { 9852 })
  drawn.active_pane.progress = { Percentage = 50 }
  local rendered = format_tab_title(drawn, { drawn })
  assert(type(rendered) == "table" and rendered[4].Text == "\u{f0aa1} ", "the bar draws the gauge")
  local published = assert(read_tab_order(9850), "the drawn window should be published")
  assert(published.tabs[1].text == " 1: " .. MARK.stop .. " pane-9852 ",
    "the published order names the tab without the gauge, got " .. published.tabs[1].text)
  os.remove(tab_order_path(9850))
end)

test("a pane that vanishes between polls leaves the cache and keeps its records", function()
  seed_pane(940)
  write_activity(945, "notify")
  poll({ 940, 945 }, { window_id = 9450 })
  assert(get_attention(945) == "notify", "precondition: shown")
  -- Keep 940 in the window so the domain stays represented (closed pane, not detached domain).
  poll({ 940 }, { window_id = 9450 })
  assert(activity_exists(945), "the records are the writer's, and stay")
  assert(get_attention(945) == nil, "a closed pane should leave the cache")
  assert(cached_view(945) == nil, "with the view it showed")
end)

-- ── Focus-safe redraw ───────────────────────────────────────────────────────

test_cases({
  { name = "a focused visible change requests exactly one redraw through the active pane",
    panes = { 830, 831 }, active = 830, seed = { { 831, "thinking" } },
    actions = 1, check_action = true },
  -- Hook thinking derives its spinner frame from now_ms; keep both polls inside one second.
  { name = "an unchanged tab bar requests no redraw",
    panes = { 840, 841 }, active = 840, seed = { { 841, "thinking" } },
    pre_poll = { now_ms = 5000 }, opts = { now_ms = 5999 }, actions = 0 },
  -- 852 drops to stop while 851 stays notify (tab unchanged); active 850 has no marker to ack.
  { name = "a masked cache change requests a harmless redraw",
    panes = { 850, 851, 852 }, active = 850, seed = { { 851, "notify" }, { 852, "notify" } },
    pre_poll = {}, change = { "activity", 852, "stop" }, actions = 1,
    expect_attn = { 852, "stop" } },
  { name = "a marker disappearing requests a redraw",
    panes = { 860, 861 }, active = 860, seed = { { 861, "notify" } },
    pre_poll = {}, change = { "clear", 861 }, actions = 1, expect_attn = { 861, ABSENT } },
  -- Active pane 7530 has no records, so nothing acknowledges and 7531's stop stays fixed.
  { name = "a change in the subagent count alone requests a redraw",
    panes = { 7530, 7531 }, active = 7530, seed = { { 7531, "stop" } }, subagents = { 7531, 2 },
    mutate = { "subagents", 7531, 3 }, expect_view = { 7531, { subagents = 3 } } },
  -- Active pane 7670 has no records, so focus never acknowledges 7671's stop.
  { name = "flagging a pane whose stop is already shown requests a redraw",
    panes = { 7670, 7671 }, active = 7670, seed = { { 7671, "stop" } },
    mutate = { "activity", 7671, "review" }, expect_view = { 7671, { review = true } } },
}, function(case)
  local function apply_change(op)
    if op[1] == "activity" then write_activity(op[2], op[3])
    elseif op[1] == "clear" then clear_activity(op[2])
    elseif op[1] == "subagents" then write_subagents(op[2], op[3]) end
  end
  for _, entry in ipairs(case.seed) do write_activity(entry[1], entry[2]) end
  if case.subagents then write_subagents(case.subagents[1], case.subagents[2]) end
  if case.mutate then
    local spec = { focused = true, active_pane_id = case.active }
    local window = poll_win(tab_window(case.panes, spec))
    assert(#window.actions == 1)
    poll_win(window)
    assert(#window.actions == 1)
    apply_change(case.mutate)
    poll_win(window)
    assert(#window.actions == 2)
    assert_fields(pane_view(case.expect_view[1]), case.expect_view[2], "redraw view")
    return
  end
  if case.pre_poll then poll_win(tab_window(case.panes), case.pre_poll) end
  if case.change then apply_change(case.change) end
  local window = poll_focused({
    panes = case.panes, active_pane_id = case.active, opts = case.opts,
  })
  assert(#window.actions == case.actions)
  if case.check_action then
    assert(window.actions[1].action.ActivateTabRelative == 0
      and window.actions[1].pane_id == case.active
      and #window.status_writes == 0 and #window.title_writes == 0)
  end
  if case.expect_attn then
    assert(get_attention(case.expect_attn[1]) == unwrap(case.expect_attn[2]))
  end
end)

test("animation redraws once per wall-clock bucket, not once per poll", function()
  write_activity(871, "thinking")
  local w = tab_window({ 870, 871 }, { focused = true, active_pane_id = 870 })
  poll_win(w, { now_ms = 1000 })
  assert(#w.actions == 1, "the marker appearing is the first visible change")
  poll_win(w, { now_ms = 1000 })
  poll_win(w, { now_ms = 1999 })
  assert(#w.actions == 1, "induced polls in one bucket must not redraw again")
  local old_frame = select(2, get_attention(871))
  poll_win(w, { now_ms = 2000 })
  assert(#w.actions == 2, "the next bucket is a new indicator, so one new redraw")
  assert(select(2, get_attention(871)) ~= old_frame, "the frame should come from the new bucket")
end)

test("a thinking pane animates from the wall clock", function()
  materialize_state_case()
  write_sample(fixture_binding_dir() .. "/activity.json", "activity", { type = "thinking" })
  -- The shared fixture's review flag outranks thinking; remove it so the spinner is shown.
  run_shell("rm -f " .. shell_quote(fixture_pane_dir()) .. "/reviews/*.json")
  local window = pane_window(v2_pane(4261))
  local frames = {}
  for second = 1, 2 do
    poll_win(window, { now_ms = second * 1000 })
    frames[second] = cached_view(WIRE_SAMPLE).frame
  end
  materialize_state_case()
  assert(frames[1] == 1 and frames[2] == 2 % #MARK.frames,
    "a thinking view must carry the wall-clock frame, got " .. frames[1] .. ", " .. frames[2])
end)

test("the spinner's frame does not rewrite the published tab order", function()
  write_activity(9870, "thinking")
  local drawn_tab = gui_tab(9871, 9872, { 9870 })
  local path = tab_order_path(9871)
  local real_open = io.open
  local writes = 0
  local drawn = {}
  local published = {}
  with_override(io, "open", function(target, mode)
    if mode == "w" and target:sub(1, #path) == path then writes = writes + 1 end
    return real_open(target, mode)
  end, function()
    for second = 1, 4 do
      poll_win(pane_window(9870), { now_ms = second * 1000 })
      drawn[second] = rendered_text(format_tab_title(drawn_tab, { drawn_tab }))
      published[second] = read_tab_order(9871).tabs[1].text
    end
  end)
  assert(drawn[1] ~= drawn[2], "the bar itself still animates")
  assert(published[1] == published[4], "the published text must not follow the frame")
  assert(writes == 1, "four seconds of spinning wrote the tab order " .. writes .. " times")
end)

test("a tab order whose write failed is written by the next draw of the same bar", function()
  local path = tab_order_path(9881)
  local real_open = io.open
  local refused, writes = false, 0
  local function draw(title) draw_single(9881, 9882, { 9880 }, { tab_title = title }) end
  with_override(io, "open", function(target, mode)
    if mode == "w" and target:sub(1, #path) == path then
      if refused then return nil, "refused" end
      writes = writes + 1
    end
    return real_open(target, mode)
  end, function()
    draw("before")
    refused = true
    draw("after")
    assert(read_tab_order(9881).tabs[1].text:find("before", 1, true), "the write was refused")
    refused = false
    draw("after")
    assert(read_tab_order(9881).tabs[1].text:find("after", 1, true), "the retry was skipped")
    draw("after")
  end)
  assert(writes == 2, "an unchanged bar wrote again: " .. writes)
  assert(#drain_errors() == 1, "the refused write is reported once")
end)

test("redraw-induced polls terminate inside the current frame bucket", function()
  write_activity(873, "thinking")
  local reentries, current_now = 0, 1000
  local w = tab_window({ 870, 873 }, {
    focused = true, active_pane_id = 870,
    on_action = function(window)
      for _ = 1, 2 do
        reentries = reentries + 1
        poll_win(window, { now_ms = current_now })
      end
    end,
  })
  poll_win(w, { now_ms = 1000 })
  assert(reentries == 2, "the redraw action should induce two nested polls in this double")
  assert(w.action_calls == 1, "neither nested poll may request another action")
  current_now = 2000
  poll_win(w, { now_ms = current_now })
  assert(reentries == 4 and w.action_calls == 2,
    "the next bucket should permit exactly one more action")
end)

test("a failed redraw action leaves marker and cache truth intact", function()
  write_activity(881, "notify")
  local w = poll_focused({
    panes = { 880, 881 }, active_pane_id = 880, action_error = "wezterm exploded",
  })
  assert(#w.actions == 0, "the failed action should record nothing")
  assert(activity_exists(881), "a failed redraw must not touch the marker")
  assert(get_attention(881) == "notify", "a failed redraw must not touch the cache")
  assert_errors_contain("redraw failed", 1, "the failure should be logged once")
  write_activity(881, "stop")
  poll_win(w, { now_ms = 2000 })
  assert(w.action_calls == 1, "a failed window should not retry the redraw action")
  assert(#drain_errors() == 0, "a disabled window should not repeat the runtime error")
end)

-- ── Window scoping and composition root ─────────────────────────────────────

test("polling one window never removes another window's cache entries", function()
  write_activity(901, "thinking")
  write_activity(902, "thinking")
  poll_focused(901)
  assert(get_attention(901) == "thinking", "window A's pane should be cached")
  poll_focused(902)
  assert(get_attention(901) == "thinking", "window A's entry must survive window B's poll")
  assert(get_attention(902) == "thinking", "window B's pane should be cached")
end)

test("poll resolves current pane even when the event pane is supplied", function()
  write_activity(911, "notify")
  local w = pane_window(911, true)
  local spawned = with_plugin_command(nil, function()
    poll_win(w, { active_pane = pane_from_entry(911) })
  end)
  assert(w.active_pane_calls == 1, "acknowledgement authority must be resolved at use time")
  assert(#spawned == 1 and plugin_arguments(spawned[1]):find("--pane-id 911", 1, true),
    "the current active pane should be acknowledged")
end)

test("the registered update-status handler resolves current pane before acknowledgement", function()
  local first_new_handler = #(handlers["update-status"] or {}) + 1
  -- Fresh module instance: apply_to_config registers handlers only once per module load.
  load_test_plugin({ auto_poll = true })
  write_activity(921, "notify")
  local w = pane_window(921, true)
  local spawned = with_plugin_command(nil, function()
    for index = first_new_handler, #handlers["update-status"] do
      handlers["update-status"][index](w, pane_from_entry(921))
    end
  end)
  assert(w.active_pane_calls == 1, "the handler must not trust its captured event pane")
  local acknowledgements = 0
  for _, argv in ipairs(spawned) do
    if (plugin_arguments(argv) or ""):find("plugin acknowledge", 1, true) then
      acknowledgements = acknowledgements + 1
    end
  end
  assert(acknowledgements == 1, "the current active pane should be acknowledged")
end)

test("the review key redraws after the command it runs succeeds, and only then", function()
  local review, config = load_key_plugin()
  write_activity(971, "notify")
  write_activity(972, "review")
  local masked = tab_window({ 971, 972 }, { focused = true, active_pane_id = 972 })
  poll_win(tab_window({ 971, 972 }), nil, review)
  local spawned = press_flag_key(config, "b", masked, 972)
  assert(#spawned == 1
      and plugin_arguments(spawned[1]):find("^plugin clear%-review .*%-%-pane%-id 972"),
    "a flagged tab withdraws the user's flag: " .. tostring(plugin_arguments(spawned[1] or {})))
  assert(masked.action_calls == 1, "a successful review removal should redraw once")

  write_activity(974, "notify")
  local unflagged = pane_window(974, true)
  spawned = press_flag_key(config, "b", unflagged, 974)
  local wire = seeded_wire(974)
  assert(#spawned == 1 and plugin_arguments(spawned[1]) == table.concat({
    "plugin", "set-review", "--realm-id", wire.address.realm_id,
    "--incarnation-id", wire.address.incarnation_id, "--pane-id", "974",
    "--launch-id", wire.launch_id,
  }, " "),
    "an unflagged tab flags the focused pane: " .. tostring(plugin_arguments(spawned[1] or {})))
  assert(unflagged.action_calls == 1, "setting the flag should redraw once")
  assert(pane_view(974, review).review == true, "the flag is in the pane's view at once")

  write_activity(975, "notify")
  local failed = pane_window(975, true)
  local toggle = assert(key_entry(config, "b").action)
  spawned = with_plugin_command(function()
    return plugin_err("plugin set-review", "probe_unavailable", "state lock timed out")
  end, function()
    toggle(failed, pane_from_entry(975))
    toggle(failed, pane_from_entry(975))
  end)
  assert(#spawned == 2, "each press runs the command")
  assert(failed.action_calls == 0, "a failed write must not claim a redraw")
  assert_errors_contain("state lock timed out", 1,
    "the failure should be logged once with the command's reason")
end)

-- ── Which id names the pane ──────────────────────────────────────────

test_cases({
  { name = "a local pane with no user var is named by its own pane id",
    checks = { { 7002, nil, "7002" } } },
  { name = "a non-decimal user var is rejected in favour of the local fallback",
    checks = { { 31, { published = "../escape" }, "31" }, { 32, { published = "007" }, "32" } } },
  { name = "a mux pane that has published nothing has no marker id and is skipped",
    checks = { { 7003, { domain = "unix" }, ABSENT } },
    after = function()
      write_activity(7003, "notify")
      poll({ 7003 })
      assert(get_attention(7003) == "notify")
      -- Unrelated remote pane whose GUI-local id is also 7003 must not touch 7003's cache.
      attention.poll(pane_window({ id = 7003, domain = "unix" }))
      assert(get_attention(7003) == "notify")
      local rendered = format_tab_title(tab(7003, 7003, true))
      assert(type(rendered) == "string" and not rendered:find(MARK.notify .. " ", 1, true))
    end },
  -- A stray WEZTERM_PANE (e.g. catted output or remote prompt) cannot rename a local pane.
  { name = "a local pane's own id outranks a WEZTERM_PANE that disagrees with it",
    checks = {
      { 7010, { published = 7011 }, "7010" }, { 7012, { published = 7012 }, "7012" },
      { 7013, { domain = "unix", published = 7011 }, "7011" },
    } },
  { name = "a pane's published identity is bounded before it is read",
    checks = { { 7014, { domain = "unix", published = string.rep("9", 21) }, ABSENT } },
    after = function()
      local wire = encode_json(WIRE_SAMPLE)
      local _, problem = internal.parse_wire_json(wire:sub(1, -2) .. string.rep(" ", 5000) .. "}")
      assert(problem and problem.code == "record_invalid" and internal.parse_wire_json(wire))
    end },
  { name = "a v2 identity naming another pane is refused in a local pane",
    after = function()
      local wire = copy_json(WIRE_SAMPLE)
      assert(internal.resolve_pane_read(mux_pane(4299, { attention = wire })).kind == "invalid")
      assert(internal.resolve_pane_read(
        mux_pane(tonumber(wire.address.pane_id), { attention = wire })).kind == "claimed")
    end },
  -- Added after apply_to_config, as user configs commonly populate domain tables.
  { name = "exec, WSL and serial domains are local, so their panes need no published id",
    config = { serial_ports = { { name = "serial-dev" } } },
    after_config = function(config) config.exec_domains = { { name = "exec-dev" } } end,
    checks = {
      { 7020, { domain = "exec-dev", published = 7021 }, "7020" },
      { 7020, { domain = "serial-dev", published = 7021 }, "7020" },
      { 7020, { domain = "WSL:Ubuntu", published = 7021 }, "7020" },
      { 7022, { domain = "SSHMUX:host" }, ABSENT },
    },
    extra_config = { wsl_domains = { { name = "my-wsl" } } },
    extra_checks = {
      { 7023, { domain = "my-wsl" }, "7023" }, { 7024, { domain = "WSL:Ubuntu" }, ABSENT },
    } },
}, function(case)
  local function verify(instance, checks)
    for _, check in ipairs(checks or {}) do
      local expected = unwrap(check[3])
      local actual = instance.pane_marker_id(mux_pane(check[1], check[2]))
      assert(actual == expected, "pane " .. check[1] .. ": expected " .. tostring(expected)
        .. ", got " .. tostring(actual))
    end
  end
  local target = attention
  if case.config then
    target = load_test_plugin({ renderer = "manual" }, case.config)
    if case.after_config then case.after_config(case.config) end
  end
  verify(target, case.checks)
  if case.extra_config then
    verify(load_test_plugin({ renderer = "manual" }, case.extra_config), case.extra_checks)
  end
  if case.after then case.after() end
end)

local function republished_sockets(config, domain, triple, environment)
  local spawned = {}
  local real_getenv = os.getenv
  with_overrides({
    { wezterm, "background_child_process", function(argv)
      spawned[#spawned + 1] = argv
      return true
    end },
    { wezterm, "target_triple", triple },
    { os, "getenv", function(name)
      if environment[name] ~= nil then return environment[name] end
      return real_getenv(name)
    end },
  }, function()
    local instance = load_test_plugin({ renderer = "manual" }, config.at_load or {})
    if config.after_load then config.after_load(config.at_load) end
    local window = pane_window({ id = 9981, domain = domain })
    instance.poll(window, { call_after = function() end })
    instance.poll(window, { call_after = function() end })
  end)
  local sockets = {}
  for _, argv in ipairs(spawned) do
    for index, value in ipairs(argv) do
      if value == "--socket" then sockets[#sockets + 1] = argv[index + 1] end
    end
  end
  return sockets
end

local DEFAULT_SOCK = test_dir .. "/.local/share/wezterm/sock"
local MAC_TRIPLE = "aarch64-apple-darwin"
local LINUX_TRIPLE = "x86_64-unknown-linux-gnu"

test_cases({
  { name = "the implicit unix domain republishes through WezTerm's default socket", probes = {
    { {}, "unix", MAC_TRIPLE, {}, DEFAULT_SOCK },
    { {}, "unix", LINUX_TRIPLE, { XDG_RUNTIME_DIR = "/run/user/1000/" },
      "/run/user/1000/wezterm/sock" },
    { {}, "unix", LINUX_TRIPLE, { XDG_RUNTIME_DIR = "run/user" }, DEFAULT_SOCK },
  } },
  { name = "a unix domain listed without a socket path, even after apply_to_config, republishes",
    probes = {
      { { at_load = {}, after_load = function(config)
          config.unix_domains = {
            { name = "dev-mux" }, { name = "pinned", socket_path = "/tmp/pinned.sock" },
          }
        end }, "dev-mux", MAC_TRIPLE, {}, DEFAULT_SOCK },
      { { at_load = { unix_domains = { { name = "dev-mux" } } } }, "unix", MAC_TRIPLE, {} },
    } },
  { name = "a pane with no socket to republish through is named once in the log", probes = {
    { { at_load = { unix_domains = { { name = "remote-mux",
      proxy_command = { "ssh", "host", "wezterm", "cli", "proxy" } } } } },
      "remote-mux", MAC_TRIPLE, {}, nil, "remote-mux" },
    { {}, "SSHMUX:host", MAC_TRIPLE, {}, nil, "SSHMUX:host" },
  } },
}, function(case)
  for _, probe in ipairs(case.probes) do
    local sockets = republished_sockets(probe[1], probe[2], probe[3], probe[4])
    if probe[5] then
      assert(#sockets == 1 and sockets[1] == probe[5],
        probe[2] .. ": expected " .. probe[5] .. ", got " .. tostring(sockets[1]))
    else
      assert(#sockets == 0, probe[2] .. ": expected no socket, got " .. #sockets)
    end
    if probe[6] then assert_warnings_contain(probe[6], 1) end
  end
end)

-- ── A domain whose records are on another machine ───────────────────────────

-- Remote machine double: shares this machine's realm (same home/socket path)
-- under incarnation "b", using /bin/sh -c in place of ssh's remote shell.
local remote_home = test_dir .. "/remote-home"
local remote_state = remote_home .. "/state"
local remote_socket = "/remote/.local/share/wezterm/human-main.sock"
local remote_realm = internal.sha256(remote_socket)
local remote_incarnation = hex64("b")
local remote_calls = remote_home .. "/attention-calls.log"
mkdir_p(remote_home .. "/bin")
write_file(remote_home .. "/tab-source.json", tab_source_response(remote_socket, "b"))
write_file(remote_home .. "/bin/attention", "#!/bin/sh\n"
  .. 'case "$1" in tab-source) cat ' .. shell_quote(remote_home .. "/tab-source.json")
    .. " ;; esac\n"
  .. 'printf "%s %s\\n" "$WEZTERM_ATTENTION_DIR" "$*" >> ' .. shell_quote(remote_calls) .. "\n")
run_shell("chmod 755 " .. shell_quote(remote_home .. "/bin/attention"))

local function write_pane_at(dir, incarnation_id, pane_id, activity_type)
  local wire = copy_json(WIRE_SAMPLE)
  wire.address = { realm_id = remote_realm, incarnation_id = incarnation_id,
    pane_id = tostring(pane_id) }
  local binding_root = write_claimed_pane(dir, wire)
  if activity_type then
    write_sample(binding_root .. "/activity.json", "activity", {
      address = wire.address, type = activity_type, event_id = next_event_id(),
      observed_mono_ns = string.format("%020d", 3000000000 + event_counter),
    })
  end
  return wire
end

local function write_remote_pane(pane_id, activity_type)
  return write_pane_at(remote_state, remote_incarnation, pane_id, activity_type)
end

-- Each file's name, size and modification time. GNU stat reads -c and BSD stat
-- -f; given -f, GNU stat describes the filesystem, which no write here changes.
local function listing(dir)
  local pipe = assert(io.popen("find " .. shell_quote(dir) .. " -type f -exec sh -c '"
    .. [[stat -c "%n %s %Y" "$@" 2>/dev/null || stat -f "%N %z %m" "$@"]] .. "' sh {} + | sort"))
  local text = pipe:read("*a")
  pipe:close()
  assert(text ~= "", "no file was listed under " .. dir)
  return text
end

local function with_remote_plugin(callback, entry, apply)
  os.remove(remote_calls)
  local harness = { commands = {}, scheduled = {}, clock = os.time(), config = {} }
  local function run(argv)
    harness.commands[#harness.commands + 1] = argv
    local words = {}
    for index, value in ipairs(argv) do words[index] = shell_quote(value) end
    local pipe = assert(io.popen(table.concat(words, " ") .. " 2>/dev/null"))
    local output = pipe:read("*a")
    pipe:close()
    return true, output, ""
  end
  function harness.advance(seconds)
    harness.clock = harness.clock + seconds
  end
  function harness.fetch()
    local due = harness.scheduled
    harness.scheduled = {}
    for _, fn in ipairs(due) do fn() end
  end
  local options = merge({
    mute_key = false, renderer = "manual",
    remote_domains = { work = entry or {
      command = { "/bin/sh", "-c" }, socket = remote_socket,
      dir = remote_state, attention = remote_home .. "/bin/attention",
    } },
  }, apply)
  with_overrides({
    { wezterm, "run_child_process", run },
    { wezterm, "background_child_process", function(argv)
      run(argv)
      return true
    end },
    { os, "time", function() return harness.clock end },
  }, function()
    local instance = load_test_plugin(options, harness.config)
    function harness.call_after(_, fn) harness.scheduled[#harness.scheduled + 1] = fn end
    function harness.poll(window)
      poll_win(window, { call_after = harness.call_after }, instance)
    end
    function harness.run(window)
      harness.poll(window)
      harness.fetch()
    end
    function harness.step(window, seconds)
      harness.advance(seconds or 3)
      harness.poll(window)
    end
    function harness.cycle(window, seconds)
      harness.step(window, seconds)
      harness.fetch()
    end
    -- Fetch 1 learns the remote mux's incarnation; the follow-up poll reads panes naming it.
    function harness.settle(window)
      harness.run(window)
      harness.step(window)
    end
    callback(instance, harness)
  end)
  return harness
end

local function work_pane(local_id, wire)
  return { id = local_id, domain = "work", attention = wire }
end

local function remote_acknowledgements(commands)
  local count = 0
  for _, argv in ipairs(commands) do
    if argv[#argv]:find("'acknowledge'", 1, true) then count = count + 1 end
  end
  return count
end

local function answer_remote_acknowledgements(answers)
  local runs = {}
  local run = wezterm.run_child_process
  wezterm.run_child_process = function(argv)
    local ran, output, err = run(argv)
    if not argv[#argv]:find("'acknowledge'", 1, true) then return ran, output, err end
    runs[#runs + 1] = argv
    return (type(answers) == "function" and answers or table.remove(answers, 1))(argv)
  end
  return runs
end

local function acknowledge_there()
  local dir,
  arguments = (read_path(remote_calls) or ""):match("([^\n]*) (plugin acknowledge [^\n]*)\n$")
  os.remove(remote_calls)
  return acknowledge_in(dir, arguments)
end

test("a remote domain's pane shows the state recorded on its own machine, and reading writes nothing", function()
  -- Seed local records for the same realm and pane under incarnation "a" to prove isolation.
  write_pane_at(test_dir, hex64("a"), 83, "stop")
  local wire = write_remote_pane(83, "notify")
  local local_before = listing(test_dir .. "/v2")
  local remote_before = listing(remote_state)
  local harness = with_remote_plugin(function(instance, harness)
    local entry = work_pane(5, wire)
    local window = pane_window(entry)
    harness.poll(window)
    assert(instance.pane_marker_id(pane_from_entry(entry)) == nil,
      "before the other machine says which mux runs there, the identity is not believed")
    harness.fetch()
    harness.step(window)
    assert(instance.pane_marker_id(pane_from_entry(entry)) == "83")
    local view = assert(pane_view(entry, instance), "the first fetch's records were not read")
    assert(view.type == "notify", "the other machine's state is shown, got " .. tostring(view.type))
    assert(view.address.incarnation_id == remote_incarnation)
    assert(view.lifecycle.availability == "absent", "a fetch reads no lifecycle snapshot")
    harness.fetch()
  end)
  for _, argv in ipairs(harness.commands) do
    local line = table.concat(argv, " ")
    assert(not line:find(" plugin ", 1, true), "a remote pane was written to through: " .. line)
    assert(argv[1] == "/bin/sh", "every command ran on the other machine, got " .. argv[1])
  end
  assert(listing(test_dir .. "/v2") == local_before, "this machine's state directory changed")
  assert(listing(remote_state) == remote_before, "the other machine's state directory changed")
end)

test("a fetch's callback holds only the domain and the fetch number until it runs", function()
  -- WezTerm keeps every call_after callback registered until the next config reload,
  -- so any captured table or long string would leak across every fetch.
  local wire = write_remote_pane(87, "stop")
  with_remote_plugin(function(_, harness)
    local window = pane_window(work_pane(10, wire))
    harness.settle(window)
    harness.poll(window)
    assert(#harness.scheduled == 1, "one fetch is waiting to run, got " .. #harness.scheduled)
    local callback = harness.scheduled[1]
    local index = 1
    while true do
      local name, value = debug.getupvalue(callback, index)
      if not name then break end
      assert(type(value) ~= "table" and not (type(value) == "string" and #value > 64),
        "the callback keeps " .. name .. ", a " .. type(value))
      index = index + 1
    end
    assert(index > 1, "the callback captures what names its fetch")
  end)
end)

test("the drawn tab order names no pane of another machine, hidden by a zoom or not, and keeps its text", function()
  local wire = write_remote_pane(88, "notify")
  local hidden = write_remote_pane(89, "stop")
  local window_id = 9871
  with_remote_plugin(function(_, harness)
    -- The mux tab holds both panes; zooming pane 11 hands format-tab-title only pane 11.
    harness.settle(window_double({ window_id = window_id,
      tabs = { mux_tab(9872, { work_pane(11, wire), work_pane(12, hidden) }) } }))
    local handler = latest_handler("format-tab-title")
    local drawn = rendered_text(draw_single(window_id, 9872, { 11 }, nil, handler))
    assert(drawn and drawn:find(MARK.notify, 1, true), "the tab draws the other machine's state")
  end, nil, { renderer = "tab" })
  local publication = assert(read_tab_order(window_id), "the drawn order is published")
  os.remove(tab_order_path(window_id))
  assert(publication.tabs[1].text:find(MARK.notify, 1, true), "the published text carries the mark")
  assert(#publication.tabs[1].marker_ids == 0,
    "the published order names " .. #publication.tabs[1].marker_ids
      .. " panes of the other machine")
end)

test("a fetch that returns after a newer one started does not replace its records", function()
  local wire = write_remote_pane(89, "thinking")
  with_remote_plugin(function(instance, harness)
    local entry = work_pane(12, wire)
    local window = pane_window(entry)
    harness.poll(window)
    assert(#harness.scheduled == 1, "fetch 1 is scheduled")
    local first = harness.scheduled[1]
    harness.scheduled = {}
    local run = wezterm.run_child_process
    wezterm.run_child_process = function(argv)
      wezterm.run_child_process = run
      -- Fetch 1 captures old state then stalls 61s while remote state changes and fetch 2 runs.
      local ok1, out1, err1 = run(argv)
      harness.advance(61)
      write_remote_pane(89, "stop")
      harness.poll(window)
      assert(#harness.scheduled == 1, "fetch 2 is scheduled once fetch 1 is given up on")
      harness.fetch()
      return ok1, out1, err1
    end
    first()
    harness.step(window)
    local view = assert(pane_view(entry, instance), "the pane shows a state")
    assert(view.type == "stop", "the newer fetch's state is kept, got " .. tostring(view.type))
  end)
end)

test("a focused remote pane's activity is acknowledged on its own machine, outside the poll", function()
  local wire = write_remote_pane(90, "stop")
  local local_before = listing(test_dir .. "/v2")
  with_remote_plugin(function(instance, harness)
    local acknowledged = {}
    answer_remote_acknowledgements(function()
      local dir,
      args = (read_path(remote_calls) or ""):match("([^\n]*) (plugin acknowledge [^\n]*)\n$")
      os.remove(remote_calls)
      acknowledged[#acknowledged + 1] = dir .. " " .. args
      return acknowledge_in(dir, args)
    end)
    local entry = work_pane(13, wire)
    local window = pane_window(entry, true)
    harness.settle(window)
    local view = assert(pane_view(entry, instance), "the fetch's records were read")
    assert(view.type == "stop", "the stop recorded there is shown, got " .. tostring(view.type))
    -- Poll only schedules the remote ack via call_after so no poll blocks on ssh.
    assert(remote_acknowledgements(harness.commands) == 0, "a poll ran the acknowledgement itself")
    harness.run(window)
    assert(remote_acknowledgements(harness.commands) == 1,
      "the stop is acknowledged once, got " .. remote_acknowledgements(harness.commands))
    assert(acknowledged[1] == table.concat({ remote_state, "plugin", "acknowledge",
      "--realm-id", remote_realm, "--incarnation-id", remote_incarnation, "--pane-id", "90",
      "--launch-id", wire.launch_id, "--activity-event-id", view.event_id }, " "),
      "the command there names the pane, its launch and the event shown: "
        .. tostring(acknowledged[1]))
    harness.cycle(window)
    harness.step(window)
    assert(remote_acknowledgements(harness.commands) == 1,
      "an answered acknowledgement was asked again")
    local after = pane_view(entry, instance)
    assert(not (after and after.type == "stop"), "the acknowledged stop is still shown")
  end)
  assert(listing(test_dir .. "/v2") == local_before, "this machine's state directory changed")
end)

test("a remote acknowledgement whose ssh failed is tried again after a wait, and a refusal is not", function()
  local failing = write_remote_pane(92, "stop")
  local refused = write_remote_pane(93, "stop")
  with_remote_plugin(function(instance, harness)
    local runs = answer_remote_acknowledgements({
      function() return false, "", "" end,
      acknowledge_there,
      function() return acknowledgement_failed("claim_stale", "the claim names another launch") end,
    })
    local window = pane_window(work_pane(15, failing), true)
    harness.settle(window)
    harness.fetch()
    assert(#runs == 1, "the first run went")
    assert_errors_contain("on the machine behind domain work", 1, "the failure is named once")
    harness.run(window)
    assert(#runs == 1, "the retry waits for its backoff, ran " .. #runs)
    harness.cycle(window)
    assert(#runs == 2, "the failed run is tried once more after the wait, ran " .. #runs)

    window = pane_window(work_pane(16, refused), true)
    harness.settle(window)
    harness.fetch()
    harness.cycle(window)
    assert(#runs == 3, "the refused pane's run went, ran " .. #runs)
    harness.cycle(window, 600)
    harness.cycle(window)
    assert(#runs == 3, "a refusal stands, ran " .. #runs)
    assert(instance.get_attention("93") == "stop", "the refused stop stays")
  end)
  drain_errors()
end)

test("a remote acknowledgement whose ssh hangs is started again after a minute", function()
  local wire = write_remote_pane(94, "stop")
  with_remote_plugin(function(instance, harness)
    local window = pane_window(work_pane(17, wire), true)
    local runs = answer_remote_acknowledgements({
      function()
        -- First ssh hangs 61s while fetches run and a second ack starts and finishes first.
        os.remove(remote_calls)
        harness.cycle(window, 61)
        harness.cycle(window)
        return false, "", ""
      end,
      acknowledge_there,
    })
    harness.settle(window)
    harness.fetch()
    assert(#runs == 2, "a run that hung is started again, ran " .. #runs)
    assert(#drain_errors() == 0, "the late answer of the run given up on is not reported")
    harness.cycle(window)
    harness.step(window)
    assert(#runs == 2, "the answered acknowledgement is not asked again, ran " .. #runs)
    assert(instance.get_attention("94") == nil, "the stop is still shown")
  end)
end)

test("a remote pane that moved on before its acknowledgement ran sends none for the old event", function()
  local wire = write_remote_pane(95, "stop")
  with_remote_plugin(function(instance, harness)
    local runs = answer_remote_acknowledgements({ acknowledge_there, acknowledge_there })
    local entry = work_pane(18, wire)
    local window = pane_window(entry, true)
    harness.settle(window)
    local old_event = pane_view(entry, instance).event_id
    local due = harness.scheduled
    harness.scheduled = {}
    assert(#due == 2, "a fetch and the acknowledgement are scheduled, got " .. #due)
    write_remote_pane(95, "stop")
    due[1]()
    harness.step(window)
    local new_event = pane_view(entry, instance).event_id
    assert(new_event ~= old_event, "the newer stop is shown")
    due[2]()
    assert(#runs == 0, "the old event's acknowledgement ran")
    harness.fetch()
    assert(#runs == 1 and runs[1][#runs[1]]:find(new_event, 1, true),
      "only the newer stop is acknowledged, ran " .. #runs)
  end)
end)

test_cases({
  { name = "a remote pane naming another incarnation of that mux is refused",
    pane = { 6, 84, "stop", hex64("c") }, expect_refused = true,
    err = { "another mux than the one behind domain work", 1 } },
  { name = "a remote pane shows nothing once its records are too old to trust",
    pane = { 7, 85, "thinking" }, stale_after = 31 },
  { name = "an unpublished remote pane is republished on its own machine, through ~ there",
    domain_cfg = {
      command = { "env", "HOME=" .. remote_home, "/bin/sh", "-c" },
      socket = remote_socket, dir = "~/state", attention = "~/bin/attention",
    },
    unpublished_id = 8 },
  { name = "a remote pane's view kept from an earlier fetch is not acknowledged",
    pane = { 14, 91, "stop" }, relaunch_focus = true },
  { name = "the review and mute keys leave a remote pane alone",
    pane = { 9, 86, "stop" }, press_keys = { "b", "m" },
    apply = { review_key = { key = "b", mods = "ALT" }, mute_key = { key = "m", mods = "ALT" } },
    err = { "do not write to", 2 } },
  { name = "a remote_domains entry that cannot be used is named once and left out",
    domain_cfg = { command = "ssh work", socket = "relative.sock" },
    warn = { "remote_domains[work]", 1 } },
}, function(case)
  local entry
  if case.pane then
    local wire = case.pane[4]
      and write_pane_at(remote_state, case.pane[4], case.pane[2], case.pane[3])
      or write_remote_pane(case.pane[2], case.pane[3])
    entry = work_pane(case.pane[1], wire)
  end
  with_remote_plugin(function(instance, harness)
    if case.unpublished_id then
      local window = pane_window({ id = case.unpublished_id, domain = "work" })
      harness.poll(window)
      harness.poll(window)
      return
    end
    if not entry then return end
    local window = pane_window(entry)
    harness.settle(window)
    if case.expect_refused then
      assert(instance.pane_marker_id(pane_from_entry(entry)) == nil
        and pane_view(entry, instance) == nil)
    elseif case.stale_after then
      assert(pane_view(entry, instance).type == case.pane[3])
      harness.step(window, case.stale_after)
      assert(pane_view(entry, instance) == nil)
    elseif case.relaunch_focus then
      assert(pane_view(entry, instance).type == case.pane[3])
      harness.fetch()
      local relaunched = copy_json(entry.attention)
      relaunched.launch_id = relaunched.launch_id:sub(1, -2)
        .. (relaunched.launch_id:sub(-1) == "0" and "1" or "0")
      harness.step(pane_window(work_pane(case.pane[1], relaunched), true))
      assert(instance.get_attention(tostring(case.pane[2])) == case.pane[3])
      harness.fetch()
      assert(remote_acknowledgements(harness.commands) == 0)
    elseif case.press_keys then
      harness.commands = {}
      for _, key in ipairs(case.press_keys) do
        key_entry(harness.config, key).action(window, pane_from_entry(entry))
      end
      assert(#harness.commands == 0 and pane_view(entry, instance).type == case.pane[3])
    end
  end, case.domain_cfg, case.apply)
  if case.unpublished_id then
    local calls = read_path(remote_calls) or ""
    assert(calls:find(
      remote_state .. " hooks publish --socket " .. remote_socket .. " --quiet", 1, true), calls)
    drain_warnings()
  end
  if case.err then assert_errors_contain(case.err[1], case.err[2]) end
  if case.warn then assert_warnings_contain(case.warn[1], case.warn[2]) end
end)

-- ── A closed pane versus a detached domain ──────────────────────────────────

test("a detached domain keeps the attention of panes still running on the server", function()
  write_activity(7101, "notify")
  poll({ v2_pane(5, seeded_wire(7101)), 40 }, { window_id = 7100 })
  assert(get_attention(7101) == "notify", "precondition: the remote pane is cached")
  -- Detach unix domain: all its panes vanish in one tick while pane 40 stays local.
  poll({ 40 }, { window_id = 7100 })
  assert(get_attention(7101) == "notify", "its attention stays visible for the reattach")
end)

-- ── Activity metadata on the public read ──────────────────────────────────────

test("get_attention returns the type and frame alone, and the view carries the source", function()
  write_activity(7201, "notify")
  poll({ 7201 })
  local count = select("#", get_attention(7201))
  assert(count == 2, "get_attention returns two values, got " .. count)
  local atype, frame = get_attention(7201)
  assert(atype == "notify", "the first return is the type, got " .. tostring(atype))
  assert(frame == nil, "a notify activity carries no frame")
  local view = assert(pane_view(7201), "the pane has a view")
  assert(view.source == "claude",
    "the view carries the activity's source, got " .. tostring(view.source))
end)

-- ── Hosts that repaint their own titles ─────────────────────────────────────

test("request_redraw = false performs no action when attention changes", function()
  local quiet = load_test_plugin({ request_redraw = false })
  write_activity(7301, "notify")
  local w = poll_win(tab_window({ 7300, 7301 }, { focused = true, active_pane_id = 7300 }),
    { now_ms = 1000 }, quiet)
  assert(quiet.get_attention(7301) == "notify", "polling still fills the cache")
  assert(w.action_calls == 0, "no redraw action should be attempted at all")
  assert(#w.actions == 0, "and none recorded")
end)

-- ── Subagents ───────────────────────────────────────────────────────────────

test_cases({
  { name = "a held turn end yields to a child waiting on a permission prompt",
    pane = 7590, extra = { source = "claude", hold_notes = HOLD_JEV },
    initial_running = { type = "thinking", turn_end_held = true, label = ABSENT },
    check_visible_notify = true,
    restored = { type = "thinking", turn_end_held = true } },
  { name = "an unheld turn end yields to a child waiting on a permission prompt",
    pane = 7591, restored = { type = "stop", label = "done" } },
}, function(case)
  write_activity(case.pane, "stop", nil, "done", case.extra)
  if case.initial_running then
    write_subagents(case.pane, 1)
    assert_fields(poll_view({ case.pane }), case.initial_running, "initial running child")
  end
  write_subagents(case.pane, 1, "waiting")
  assert_fields(poll_view({ case.pane }),
    { activity_type = "stop", type = "notify", turn_end_held = false, label = ABSENT },
    "waiting child")
  if case.check_visible_notify then
    local visible = visible_for({ case.pane })
    assert(visible.type == "notify" and visible.indicator:find(MARK.notify, 1, true) == 1)
  end
  local spawned = with_plugin_command(function()
    error("focusing while a child waits must not acknowledge")
  end, function()
    poll_win(pane_window(case.pane, true), { now_ms = 1000 })
  end)
  assert(#spawned == 0, "focusing the pane while its child waits launched an acknowledgement")
  write_subagents(case.pane, 1)
  assert_fields(poll_view({ case.pane }), case.restored, "after wait")
end)

local MUTE_MARK = MARK.muted .. " "
local function mute_path(pane_id)
  return seeded_pane_root(pane_id) .. "/mute.json"
end

local function write_mute(pane_id)
  if not path_exists(seeded_pane_root(pane_id) .. "/claim.json") then seed_pane(pane_id) end
  local mute = seeded_record(pane_id, "mute")
  mute.event_id = next_event_id()
  write_json_path(mute_path(pane_id), mute)
end

test("a muted tab shows its bell and nothing of its agent until the agent waits on the user", function()
  local cases = {
    { name = "nothing running" },
    { name = "thinking", activity = "thinking" },
    { name = "finished", activity = "stop" },
    { name = "finished with two sub-agents", activity = "stop", subagents = 2 },
    { name = "only sub-agents", subagents = 2 },
    { name = "needs the user", activity = "notify", indicator = MUTE_MARK .. MARK.notify .. " ",
      type = "notify", color = "#240f16" },
    { name = "a child waits on a permission", activity = "stop", subagents = 1, waiting = true,
      indicator = MUTE_MARK .. MARK.notify .. "+1 ", type = "notify", color = "#240f16" },
    { name = "the user's own flag", activity = "stop", review = true,
      indicator = MUTE_MARK .. MARK.review .. " ", type = "review", color = "#1a1a0c" },
  }
  for index, case in ipairs(cases) do
    local pane_id = 8600 + index
    seed_pane(pane_id)
    if case.activity then write_activity(pane_id, case.activity) end
    if case.subagents then
      write_subagents(pane_id, case.subagents, case.waiting and "waiting" or nil)
    end
    if case.review then write_activity(pane_id, "review") end
    write_mute(pane_id)
    poll({ pane_id })
    local view = assert(pane_view(pane_id), case.name .. ": no view")
    assert(view.muted == true, case.name .. ": the view carries the mute")
    local visible = visible_for({ pane_id })
    local expected = case.indicator or MUTE_MARK
    assert(visible.indicator == expected and visible.muted == true,
      case.name .. ": expected " .. expected .. ", got " .. tostring(visible.indicator))
    assert(visible.type == case.type and visible.color == case.color,
      case.name .. ": got type " .. tostring(visible.type) .. " color " .. tostring(visible.color))
    if not case.type then
      assert(visible.subagents == 0, case.name .. ": a muted pane's sub-agents are not counted")
    end
  end
  local finished = 8603
  os.remove(mute_path(finished))
  poll({ finished })
  local visible = visible_for({ finished })
  assert(visible.indicator == MARK.stop .. " " and visible.type == "stop"
      and visible.muted == false,
    "unmuted, the turn end shows, got " .. tostring(visible.indicator))
end)

local function run_projection_step(step, default_pane, instance)
  if step.clear_review then os.remove(user_review_path(default_pane)) end
  for _, pane_id in ipairs(step.seed_panes or {}) do seed_pane(pane_id) end
  for _, act in ipairs(step.acts or {}) do
    write_activity(act[1], act[2], act[3], act[4], act[5])
  end
  for _, sub in ipairs(step.subs or {}) do write_subagents(sub[1], sub[2], sub[3]) end
  for _, pane_id in ipairs(step.mutes or {}) do write_mute(pane_id) end
  if step.ack_pane then
    with_plugin_command(acknowledging_answer, function()
      poll(step.panes, { focused = true, active_pane_id = step.ack_pane })
    end)
    assert(acknowledgement_exists(step.ack_pane))
  end
  local panes = step.panes or (default_pane and { default_pane })
  local target = step.target or default_pane
  local view
  if panes then
    poll_win(tab_window(panes), nil, instance)
    view = target and assert(pane_view(target, instance)) or nil
  end
  if step.attn_type then
    local atype, frame = instance.get_attention(target)
    assert(atype == step.attn_type)
    if step.attn_frame ~= nil then assert(frame == unwrap(step.attn_frame)) end
  end
  if step.view then assert_fields(view, step.view, "view") end
  if step.cached then assert_fields(cached_view(target, instance), step.cached, "cached") end
  if step.visible or step.indicator_prefix then
    local visible = visible_for(step.visible_panes or panes, instance)
    if step.visible then assert_fields(visible, step.visible, "visible") end
    if step.indicator_prefix then
      assert(visible.indicator:find(step.indicator_prefix, 1, true) == 1)
    end
  end
  if step.formatter then
    local pair = step.formatter_pair or { panes[1], panes[2] or panes[1] }
    if step.formatter_pair then poll({ pair[2], pair[1] }) end
    assert_fields(formatter_attention(pair[1], pair[2]), step.formatter, "formatter")
  end
  if step.default_title_mark then
    local first = panes[1]
    local rendered = format_tab_title(tab(first, first, false), {}, {}, {}, false, 200)
    assert(type(rendered) == "string"
      and rendered_text(rendered):find(step.default_title_mark, 1, true))
  end
  return view
end

local function run_projection_case(case)
  for key, value in pairs(case.raw_cache or {}) do internal.attention_cache[key] = value end
  local instance = case.plugin_opts and load_test_plugin(case.plugin_opts) or attention
  local last_view
  for _, step in ipairs(case.steps or { case }) do
    last_view = run_projection_step(step, case.pane, instance)
  end
  if case.after then case.after(instance, last_view) end
  for key in pairs(case.raw_cache or {}) do internal.attention_cache[key] = nil end
end

test_cases({
  { name = "a muted tab that shows the user's flag names no label of the agent's",
    seed_panes = { 8611 }, panes = { 8611 }, mutes = { 8611 },
    acts = { { 8611, "stop", nil, "built" }, { 8611, "review" } },
    visible = { type = "review", label = ABSENT } },
  { name = "a pane that is not muted lights a tab beside a muted one",
    seed_panes = { 8621, 8622 }, panes = { 8621, 8622 }, mutes = { 8621 },
    acts = { { 8621, "stop" }, { 8622, "thinking", 2 } },
    visible = {
      indicator = MUTE_MARK .. MARK.frames[2 % #MARK.frames + 1] .. " ",
      type = "thinking", color = "#1c1730", muted = true,
    } },
  { name = "the mute reaches a title formatter and the default tab title",
    seed_panes = { 8631 }, panes = { 8631 }, mutes = { 8631 }, acts = { { 8631, "stop" } },
    formatter = { muted = true, type = ABSENT, indicator = MUTE_MARK },
    default_title_mark = MUTE_MARK },
}, run_projection_case)

test("Alt+M mutes every claimed pane of the tab, and a second press unmutes them", function()
  local first, second = 8641, 8642
  seed_pane(first)
  seed_pane(second)
  write_activity(first, "stop")
  local instance, config = load_key_plugin()
  local key = assert(key_entry(config, "m"), "Alt+M was not registered")
  assert(key.mods == "ALT", "the mute key is Alt+M")
  local window = tab_window({ first, second }, { focused = true, active_pane_id = first })

  local spawned = press_flag_key(config, "m", window, first)
  assert(#spawned == 2, "one set-mute for each pane, got " .. #spawned)
  for _, argv in ipairs(spawned) do
    assert(plugin_arguments(argv):find("^plugin set%-mute "), "got " .. plugin_arguments(argv))
  end
  assert(path_exists(mute_path(first)) and path_exists(mute_path(second)), "both panes are muted")
  local visible = visible_for({ first, second }, instance)
  assert(visible.indicator == MUTE_MARK and visible.type == nil,
    "the press shows at once, got " .. tostring(visible.indicator))

  os.remove(mute_path(second))
  poll_win(tab_window({ first, second }), nil, instance)
  spawned = press_flag_key(config, "m", window, second)
  assert(#spawned == 1 and plugin_arguments(spawned[1]):find("^plugin clear%-mute "),
    "one clear-mute, for the muted pane")
  assert(not path_exists(mute_path(first)), "the tab is unmuted")
  visible = visible_for({ first, second }, instance)
  assert(visible.indicator == MARK.stop .. " " and visible.muted == false,
    "got " .. tostring(visible.indicator))
end)

test("Alt+M on a tab no launch has claimed writes nothing and says why", function()
  local _, config = load_key_plugin()
  local spawned = press_flag_key(config, "m", pane_window(8651, true), 8651)
  assert(#spawned == 0, "no command runs")
  assert_errors_contain("cannot toggle mute", nil, "the log says why")
  local _, off = load_key_plugin({ mute_key = false })
  assert(key_entry(off, "m") == nil, "mute_key = false adds no key")
end)

test_cases({
  { name = "quiet completion has its own color and yields to human attention",
    pane = 7592, steps = {
      { acts = { { 7592, "stop", nil, nil, { source = "claude", hold_notes = QUIET_WEZPUP } } },
        view = { type = "stop", turn_end_quiet = true, turn_end_held = false },
        visible = { indicator = MARK.quiet .. " ", color = "#122033" } },
      { acts = { { 7592, "review" } }, visible = { type = "review", turn_end_quiet = false } },
      { clear_review = true, acts = { { 7593, "stop" } }, panes = { 7592, 7593 },
        visible = { indicator = MARK.stop .. " ", turn_end_quiet = false } },
      { subs = { { 7592, 1, "waiting" } },
        view = { type = "notify", turn_end_quiet = false },
        visible = { color = "#240f16" }, indicator_prefix = MARK.notify },
    } },
  { name = "a turn proved quiet as it started has its own color while it works",
    pane = 7597, steps = {
      { acts = { { 7597, "thinking", nil, nil, { source = "claude", hold_notes = QUIET_WEZPUP } } },
        view = {
          type = "thinking", thinking_quiet = true, turn_end_quiet = false, turn_end_held = false,
        },
        visible = {
          type = "thinking", thinking_quiet = true, color = "#0f2a3f", glyph = MARK.frames[1],
        },
        formatter_pair = { 7597, 7598 }, formatter = { thinking_quiet = true } },
      { acts = { { 7599, "thinking" } }, panes = { 7597, 7599 },
        visible = { type = "thinking", thinking_quiet = false, color = "#1c1730" } },
      { acts = { { 7597, "review" } }, view = { type = "review", thinking_quiet = false } },
      { clear_review = true,
        acts = { { 7597, "stop", nil, nil, { source = "claude", hold_notes = HOLD_JEV } } },
        view = { type = "thinking", turn_end_held = true, thinking_quiet = false } },
      { acts = { { 7597, "thinking", nil, nil, { source = "codex", hold_notes = QUIET_WEZPUP } } },
        view = { thinking_quiet = true } },
    } },
  { name = "the shown activity's label reaches the view and the formatter",
    pane = 7594, steps = {
      { acts = { { 7594, "notify", nil, "server_overloaded", { source = "codex" } } },
        view = { type = "notify", label = "server_overloaded" },
        visible = { label = "server_overloaded" },
        formatter_pair = { 7594, 7596 }, formatter = { label = "server_overloaded" } },
      { acts = { { 7594, "review" } }, view = { type = "notify", label = "server_overloaded" } },
      { clear_review = true, acts = { { 7594, "thinking", nil, "working" }, { 7594, "review" } },
        view = { type = "review", label = ABSENT },
        formatter_pair = { 7594, 7596 }, formatter = { type = "review", label = ABSENT } },
      { clear_review = true, acts = { { 7594, "notify" } },
        view = { type = "notify", label = ABSENT } },
    } },
}, run_projection_case)

test_cases({
  { name = "live subagents keep a pane visible with no activity of its own",
    subs = { { 7511, 2 } }, panes = { 7510, 7511 }, target = 7511,
    view = { type = ABSENT, frame = ABSENT, source = ABSENT, subagents = 2 } },
  { name = "an acknowledged activity leaves its pane's subagent count behind",
    acts = { { 7561, "stop" } }, subs = { { 7561, 2 } }, ack_pane = 7561,
    panes = { 7560, 7561 }, target = 7561, view = { type = ABSENT, subagents = 2 },
    visible_panes = { 7561 }, visible = { indicator = "+2 " } },
  { name = "the tab indicator carries the subagent count",
    acts = { { 7521, "stop" } }, subs = { { 7522, 2 } }, panes = { 7521, 7522 },
    visible = { indicator = MARK.stop .. "+2 ", type = "stop", color = "#12271c" },
    after = function()
      local rendered = format_tab_title(tab(7521, 7522, true))
      assert(type(rendered) == "table" and rendered[2].Text:find(MARK.stop .. "+2 ", 1, true))
      assert_fields(visible_for({ 7522 }), { indicator = "+2 ", type = ABSENT, color = ABSENT })
    end },
  { name = "a tab with an unreadable child count marks its count as uncertain",
    raw_cache = {
      ["7593"] = { type = nil, subagents = 2, subagents_uncertain = false },
      ["7594"] = { type = nil, subagents = 0, subagents_uncertain = true },
      ["7595"] = { type = "stop", subagents = 0, subagents_uncertain = true },
    },
    after = function()
      assert_fields(visible_for({ "7593", "7594" }),
        { indicator = "+2? ", subagents = 2, subagents_uncertain = true })
      assert(visible_for({ "7594" }).indicator == "+? ")
      assert(visible_for({ "7595", "7593" }).indicator:find("+2? ", 1, true))
    end },
  { name = "count-only keeps the default colors",
    raw_cache = { ["7591"] = { type = nil, subagents = 2 } },
    after = function()
      local sentinel = { colors = { stop = "SENTINEL" } }
      assert_fields(visible_for({ "7591" }, nil, sentinel),
        { indicator = "+2 ", type = ABSENT, color = ABSENT })
      materialize_state_case()
      os.remove(fixture_pane_dir() .. "/reviews/" .. SAMPLES.review.owner_key .. ".json")
      local binding_dir = fixture_binding_dir()
      write_sample(binding_dir .. "/activity-clear.json", "activity_clear",
        { observed_mono_ns = "00000000004000000000" })
      -- Ended sessions count zero children; remove end.json so the fixture's two children count.
      os.remove(binding_dir .. "/end.json")
      poll_v2(v2_pane(7592))
      assert_fields(visible_for({ WIRE_SAMPLE }, nil, sentinel),
        { indicator = "+2 ", type = ABSENT, color = ABSENT })
    end },
  { name = "a child that stopped and started again is counted again",
    after = function()
      for _, expected in ipairs({ 1, 0, 1 }) do
        write_subagents(7551, expected)
        assert(poll_view({ 7551 }).subagents == expected)
      end
    end },
}, run_projection_case)

test("built-in and manual formatter contexts expose identical named attention", function()
  local cached = {
    type = "notify", activity_type = "notify", frame = nil, source = "claude",
    label = "server_overloaded", provider = "claude", subagents = 2, review = false,
    binding_health = "valid",
  }
  local built_ctx, manual_ctx
  local built = load_test_plugin({
    show_provider = true,
    title_formatter = function(_, ctx)
      built_ctx = ctx
      return "built"
    end,
  })
  -- Poll first so GUI pane numbers map to cache keys before seeding the cache.
  built.poll(tab_window({ 7601, 7602 }))
  built._internal.attention_cache["7601"] = copy_json(cached)
  local built_rendered = latest_handler("format-tab-title")(
    tab(7601, 7602, false), { "tabs" }, { "panes" }, {}, false, 80)

  local manual = load_test_plugin({ renderer = "manual", show_provider = true })
  manual.poll(tab_window({ 7601, 7602 }))
  manual._internal.attention_cache["7601"] = copy_json(cached)
  local manual_rendered = manual.wrap_title_formatter(function(_, ctx)
    manual_ctx = ctx
    return "manual"
  end)(tab(7601, 7602, false), { "tabs" }, { "panes" }, {}, false, 80)

  for _, field in ipairs({
    "indicator", "attention_type", "attention_color", "subagents", "source",
    "provider", "review", "binding_health",
  }) do
    assert(built_ctx[field] == manual_ctx[field], field .. " differs between formatter contexts")
  end
  assert(built_ctx.attention.label == "server_overloaded"
      and manual_ctx.attention.label == built_ctx.attention.label,
    "both renderers hand a formatter the label, got " .. tostring(built_ctx.attention.label))
  assert(built_ctx.attention[1] == built_ctx.attention.indicator
      and built_ctx.attention[2] == built_ctx.attention.type
      and built_ctx.attention[3] == built_ctx.attention.color,
    "the additive named context must preserve the positional attention tuple")
  assert(type(built_rendered) == "table" and type(manual_rendered) == "table",
    "both renderers must carry the marker tint")
  assert(built_rendered[2].Text:find(MARK.notify .. "+2 built · Claude", 1, true),
    "built-in output must include the marker, count, base, and provider suffix")
  assert(manual_rendered[2].Text:find(MARK.notify .. "+2 manual · Claude", 1, true),
    "manual output must apply the same decoration")
end)

test("all rendered view fields participate in redraw equality", function()
  local baseline = {
    type = "notify", frame = 0, activity_type = "notify", label = "server_overloaded",
    event_id = "a", turn_end_held = false, turn_end_quiet = false, thinking_quiet = false,
    source = "claude", provider = "claude", subagents = 1, subagents_uncertain = false,
    review = false, binding_phase = "active", pane_presence = "present",
    reader_confidence = "confirmed", binding_health = "valid",
    base_title = "base", settled_title = "settled",
  }
  for field in pairs(baseline) do
    local changed = merge({}, baseline)
    changed[field] = type(changed[field]) == "boolean" and not changed[field]
      or type(changed[field]) == "number" and changed[field] + 1
      or tostring(changed[field]) .. "-changed"
    assert(not internal.same_cached_attention(baseline, changed),
      field .. " must participate in visible equality")
  end
end)

test("formatter callback failure keeps the last valid base and logs once", function()
  local calls = 0
  load_test_plugin({
    title_formatter = function()
      calls = calls + 1
      if calls == 1 then return "stable" end
      error("formatter failed")
    end,
  })
  local handler = latest_handler("format-tab-title")
  for _ = 1, 3 do
    assert(handler(tab(7621, 7622, false)):find("stable", 1, true),
      "formatter failures must retain the last valid base title")
  end
  assert_errors_contain("title formatter failed", 1, "the repeated formatter failure must log once")
end)

local function has_control(text)
  return text:find("[%z\1-\31\127]") ~= nil or text:find("\194[\128-\159]") ~= nil
end

test_cases({
  { name = "static pane title settles on the second poll and clears on change",
    pane = 17631, checks = {
      { poll = "stable-title", excludes = { "stable-title" } },
      { poll = "stable-title", contains = { "stable-title" } },
      { poll = "changing-title", excludes = { "stable-title", "changing-title" } },
    } },
  { name = "the tab's own title and directory outrank settled pane title",
    pane = 17641, settle = "settled-pane", checks = {
      { tab_title = "tab-name", contains = { "tab-name" }, excludes = { "settled-pane" } },
      { dir = "/tmp/project-dir", contains = { "project-dir" }, excludes = { "settled-pane" } },
    } },
  -- The minimum release passes the directory as a URL string, "" when unknown.
  { name = "a directory passed as a URL string names the tab",
    pane = 17651, checks = {
      { cwd = "file://host/Users/x/project-dir/", ctx = { directory = "project-dir" },
        contains = { ": project-dir " } },
      { cwd = "", ctx = { directory = ABSENT }, contains = { ": pane-17651 " } },
    } },
  { name = "a title formatter reads the tab's own title as ctx.tab_title",
    pane = 17643, checks = {
      { tab_title = "named-tab", ctx = { tab_title = "named-tab", server_title = ABSENT } },
      { tab_title = "", ctx = { tab_title = ABSENT } },
    } },
  { name = "invalid pane title cannot destroy a higher base source",
    pane = 17661, samples = { "valid", "valid", "bad\nvalue" },
    checks = { { tab_title = "tab-safe", contains = { "tab-safe" } } } },
  -- ESC [ 42 m followed by 8-bit C1 CSI (U+009B, UTF-8 \194\155).
  { name = "a directory name cannot carry escape sequences into the tab bar",
    pane = 17671, checks = {
      { dir = "/tmp/evil\27[42m\194\1550mname", contains = { ": evilname " }, no_control = true },
    } },
  { name = "a tab with no name, directory or settled title shows the pane's current title",
    pane = 17681, checks = {
      { pane_title = "vim\27]0;x", contains = { ": vim " },
        ctx = { default_title = "vim", settled_title = ABSENT } },
    } },
}, function(case)
  if case.settle then
    local window = pane_window({ id = case.pane, title = case.settle })
    attention.poll(window)
    attention.poll(window)
  end
  for _, value in ipairs(case.samples or {}) do
    internal.sample_settled_title(tostring(case.pane), "launch", value, nil)
  end
  for _, check in ipairs(case.checks) do
    if check.poll then attention.poll(pane_window({ id = case.pane, title = check.poll })) end
    local drawn = tab(case.pane, case.pane + 1, false)
    if check.tab_title ~= nil then drawn.tab_title = check.tab_title end
    if check.dir then drawn.active_pane.current_working_dir = { file_path = check.dir } end
    if check.cwd then drawn.active_pane.current_working_dir = check.cwd end
    if check.pane_title then drawn.active_pane.title = check.pane_title end
    if check.contains or check.excludes or check.no_control then
      local rendered = rendered_text(format_tab_title(drawn))
      if check.no_control then assert(not has_control(rendered), rendered) end
      for _, needle in ipairs(check.contains or {}) do
        assert(rendered:find(needle, 1, true), "missing " .. needle .. " in " .. rendered)
      end
      for _, needle in ipairs(check.excludes or {}) do
        assert(not rendered:find(needle, 1, true), "unexpected " .. needle .. " in " .. rendered)
      end
    end
    if check.ctx then
      local seen
      attention.wrap_title_formatter(function(_, ctx)
        seen = ctx
        return ctx.default_title
      end)(drawn)
      assert_fields(seen, check.ctx, "title ctx")
    end
  end
end)

test("title churn logs once per full launch and never writes a title", function()
  local sample = load_test_plugin({ renderer = "manual" })._internal.sample_settled_title
  for _, title in ipairs({ "one", "two", "three", "four" }) do
    sample("v2:realm:incarnation:42", "launch-a", title, "codex")
  end
  assert_errors_contain("Codex pane title", 1)
  for _, title in ipairs({ "one", "two", "three" }) do
    sample("v2:realm:incarnation:42", "launch-b", title, "codex")
  end
  assert_errors_contain(nil, 1)
  local window = window_double({
    tabs = { { { id = 17651, title = "a" } }, { { id = 17652, title = "x" } } },
  })
  attention.poll(window)
  assert(#window.title_writes == 0)
end)

test("a long or control-character tab text is published within the tab reader's bounds", function()
  draw_single(9860, 9861, { 9862 }, { tab_title = string.rep("\195\169", 200) })
  local text = assert(read_tab_order(9860)).tabs[1].text
  assert(#text <= 256 and text:sub(-2) == "\195\169", "bytes=" .. #text)
  load_test_plugin({ title_formatter = function() return "red\27[31m\7bell" end })
  draw_single(9863, 9864, { 9865 }, nil, latest_handler("format-tab-title"))
  local formatted = assert(read_tab_order(9863)).tabs[1].text
  assert(not has_control(formatted) and formatted:find(": redbell ", 1, true), formatted)
end)

-- Mirrors `attention tabs` JSON validation: valid UTF-8 (no overlongs, surrogates,
-- or >U+10FFFF), <= 256 bytes, and no character matching Rust's char::is_control.
local function tab_reader_accepts(text)
  if #text > 256 then return false end
  local index = 1
  local length = #text
  while index <= length do
    local lead = text:byte(index)
    local size, low, high, code
    if lead < 0x80 then size, code = 1, lead
    elseif lead >= 0xC2 and lead <= 0xDF then size, low, high, code = 2, 0x80, 0xBF, lead - 0xC0
    elseif lead == 0xE0 then size, low, high, code = 3, 0xA0, 0xBF, 0
    elseif lead == 0xED then size, low, high, code = 3, 0x80, 0x9F, 0xD
    elseif lead >= 0xE1 and lead <= 0xEF then size, low, high, code = 3, 0x80, 0xBF, lead - 0xE0
    elseif lead == 0xF0 then size, low, high, code = 4, 0x90, 0xBF, 0
    elseif lead == 0xF4 then size, low, high, code = 4, 0x80, 0x8F, 4
    elseif lead >= 0xF1 and lead <= 0xF3 then size, low, high, code = 4, 0x80, 0xBF, lead - 0xF0
    else return false end
    for offset = 1, size - 1 do
      local byte = text:byte(index + offset)
      local first = offset == 1
      if not byte or byte < (first and low or 0x80) or byte > (first and high or 0xBF) then
        return false
      end
      code = code * 0x40 + (byte - 0x80)
    end
    if code < 0x20 or (code >= 0x7F and code <= 0x9F) then return false end
    index = index + size
  end
  return true
end

test("a formatter's broken UTF-8 is published as text the tab reader accepts", function()
  local R = "\239\191\189" -- U+FFFD, one per ill-formed part, as Rust's lossy decoding
  local cases = {
    { "a CJK title cut inside a character", ("中文标题"):sub(1, 4), "中" .. R },
    { "a lone continuation byte", "ab\128cd", "ab" .. R .. "cd" },
    { "an overlong slash", "a\192\175b", "a" .. R .. R .. "b" },
    { "an encoded surrogate", "a\237\160\128b", "a" .. R .. R .. R .. "b" },
    { "a code point past U+10FFFF", "a\244\144\128\128b", "a" .. R .. R .. R .. R .. "b" },
    { "a byte UTF-8 never uses", "a\255b", "a" .. R .. "b" },
    { "a four-byte character cut at the end", "a\240\159\142", "a" .. R },
    { "a C1 control spelled around an ESC", "a\194\27\128b", "a" .. R .. R .. "b" },
    { "well-formed text", "中文 é 🎉 plain", "中文 é 🎉 plain" },
  }
  local current
  load_test_plugin({ title_formatter = function() return current end })
  local formatter = latest_handler("format-tab-title")
  for index, case in ipairs(cases) do
    current = case[2]
    local window_id = 9869 + index * 3
    draw_single(window_id, window_id + 1, { window_id + 2 }, nil, formatter)
    local text = assert(read_tab_order(window_id), case[1] .. ": nothing published").tabs[1].text
    assert(tab_reader_accepts(text), case[1] .. ": the tab reader would refuse the window")
    assert(text:find(case[3], 1, true),
      case[1] .. ": expected the formatter's text as " .. case[3] .. ", got " .. text)
  end
end)

test("what a formatter returns is drawn repaired, in both renderers", function()
  local R = "\239\191\189"
  local cases = {
    { "a raw title with ESC and C1", "x\27[41mRED\194\1550m", ": xRED " },
    { "a CJK title cut by bytes", ("中文标题"):sub(1, 4), "中" .. R },
    { "a styled wezterm.format result", "\27(B\27[0;1m\27[38:2::255:0:0mbuild\27(B\27[0m",
      ": build " },
    { "an OSC ended by BEL and one ended by ST", "\27]0;t\7a\27]2;u\27\\b", ": ab " },
    { "a device control string and a C1 OSC", "\27Pq#0\27\\c\194\157x\7d", ": cd " },
    { "a CSI left open at the end", "build\27[38;2", ": build " },
    { "an OSC left open at the end", "build\27]0;title", ": build " },
  }
  local current
  local instance = load_test_plugin({ title_formatter = function() return current end })
  local renderers = {
    tab = latest_handler("format-tab-title"),
    manual = instance.wrap_title_formatter(function() return current end),
  }
  for index, case in ipairs(cases) do
    current = case[2]
    local window_id = 9990 + index * 3
    for name, render in pairs(renderers) do
      local text = rendered_text(
        draw_single(window_id, window_id + 1, { window_id + 2 }, nil, render))
      assert(tab_reader_accepts(text), case[1] .. ": the " .. name .. " renderer drew "
        .. text:gsub("[^\32-\126]", function(c) return string.format("\\%d", c:byte()) end))
      assert(text:find(case[3], 1, true),
        case[1] .. ": the " .. name .. " renderer must still draw the formatter's text, got "
          .. text)
    end
  end
end)

test("a count that becomes unknown alone repaints the tab and reaches consumers as updated", function()
  write_activity(7541, "stop")
  write_subagents(7541, 0)
  -- Pre-corrupt ack.json so binding_health stays "invalid" before and after children.json breaks.
  write_file(seeded_records_root(7541) .. "/ack.json", "not a record")
  local instance, messages = load_observing_plugin()
  local w = tab_window({ 7540, 7541 }, { focused = true, active_pane_id = 7540 })
  poll_win(w, nil, instance)
  poll_win(w, nil, instance)
  local actions = #w.actions
  assert(#messages == 1 and messages[1].kind == "initial", "precondition: one initial view")
  local before = messages[1].view
  assert(before.binding_health == "invalid" and before.subagents == 0
      and before.subagents_uncertain == false, "precondition: a known count of none")

  local set = seeded_record(7541, "child_presence_set")
  set.live[2] = copy_json(set.live[1])
  write_child_set(seeded_records_root(7541) .. "/children.json", set)
  poll_win(w, nil, instance)
  assert(#w.actions == actions + 1,
    "the tab must repaint to show +?, got " .. (#w.actions - actions))
  assert(#messages == 2 and messages[2].kind == "updated", "consumers must hear of the change")
  local after = messages[2].view
  assert(after.subagents == 0 and after.subagents_uncertain == true, "the count is now unknown")
  for field, value in pairs(before) do
    if field ~= "subagents_uncertain" and type(value) ~= "table" then
      assert(after[field] == value, field .. " changed as well, so the test proves nothing")
    end
  end
  assert(pane_view(7541, instance).subagents == 0,
    "get_attention_view keeps subagents a number beside subagents_uncertain")
  drain_errors()
end)

-- ── The review flag ─────────────────────────────────────────────────────────

test_cases({
  { name = "the review flag outranks a thinking activity without replacing it",
    acts = { { 7601, "thinking" }, { 7601, "review" } }, panes = { 7600, 7601 }, target = 7601,
    attn_type = "review", attn_frame = ABSENT, view = { review = true },
    cached = { activity_type = "thinking" },
    visible_panes = { 7601 }, visible = { indicator = MARK.review .. " " } },
  { name = "a stop outranks the flag until that stop is acknowledged",
    acts = { { 7611, "stop" }, { 7611, "review" } }, panes = { 7610, 7611 }, target = 7611,
    attn_type = "stop", view = { review = true },
    visible_panes = { 7611 }, visible = { indicator = MARK.stop .. " " },
    after = function()
      with_plugin_command(acknowledging_answer, function()
        poll({ 7610, 7611 }, { focused = true, active_pane_id = 7611 })
      end)
      assert(acknowledgement_exists(7611) and get_attention(7611) == "review")
      assert(pane_view(7611).review == true and path_exists(user_review_path(7611)))
    end },
  { name = "a tab carries the review flag when any of its panes does, whichever pane wins",
    acts = { { 7681, "notify" }, { 7682, "review" } }, panes = { 7681, 7682 },
    formatter = { type = "notify", review = true },
    visible_panes = { 7682, 7681 }, visible = { review = true } },
  { name = "a tab the review flag wins names the flagged pane's source and provider",
    acts = { { 7691, "thinking" }, { 7691, "review" } }, panes = { 7690, 7691 }, target = 7691,
    plugin_opts = { renderer = "manual", show_provider = true },
    view = { type = "review", source = "claude", provider = "claude" },
    after = function(instance, view)
      local seen
      local rendered = instance.wrap_title_formatter(function(_, ctx)
        seen = ctx.attention
        return "base"
      end)(tab(7691, 7690, false))
      assert_fields(seen, { type = "review", source = view.source, provider = view.provider })
      assert(rendered_text(rendered):find("base · Claude", 1, true))
    end },
}, run_projection_case)

test("Alt+B flags a pane with an activity, and one press clears the user's flags from the tab", function()
  local review, config = load_key_plugin()
  write_activity(7621, "thinking")
  write_activity(7622, "notify")
  poll_win(tab_window({ 7621, 7622 }), nil, review)
  local w = tab_window({ 7621, 7622 }, { focused = true, active_pane_id = 7621 })
  press_flag_key(config, "b", w, 7621)
  assert(path_exists(user_review_path(7621)), "Alt+B flags a pane an agent is working in")
  assert(review.get_attention(7621) == "review",
    "and the flag must take the pane's indicator without another poll")
  assert(w.action_calls == 1, "a successful flag should redraw once, got " .. w.action_calls)

  write_activity(7622, "review")
  local other_key = internal.sha256("pi-bus")
  local other_path = seeded_pane_root(7622) .. "/reviews/" .. other_key .. ".json"
  write_sample(other_path, "review", {
    address = seeded_wire(7622).address, owner_id = "pi-bus", owner_key = other_key,
    event_id = next_event_id(),
  })
  local spawned = press_flag_key(config, "b", w, 7621)
  assert(#spawned == 2, "one press clears the user's flag from every pane of the tab")
  assert(not path_exists(user_review_path(7621)) and not path_exists(user_review_path(7622)),
    "the user's flags are gone")
  assert(path_exists(other_path), "another owner's review is that owner's to withdraw")
  assert(activity_exists(7621) and activity_exists(7622),
    "clearing the flag must leave both activities on disk")
  assert(review.get_attention(7621) == "thinking",
    "the pressed pane falls back to its own activity, got " .. tostring(review.get_attention(7621)))
end)

test("Alt+B on an unaddressed unclaimed pane clears its tab and logs once why it cannot flag", function()
  local _, config = load_key_plugin()
  write_activity(7640, "review")
  local w = tab_window({ 7640, 7641 }, { focused = true, active_pane_id = 7641 })
  local spawned = press_flag_key(config, "b", w, 7641)
  assert(#spawned == 1 and plugin_arguments(spawned[1]):match("^plugin clear%-review"),
    "the press clears the sibling's flag")
  assert(not path_exists(user_review_path(7640)), "the user's flag is gone from the tab")
  assert(w.action_calls == 1, "a clear redraws once, got " .. w.action_calls)
  spawned = press_flag_key(config, "b", w, 7641)
  assert(#spawned == 0, "an unaddressed pane cannot be flagged")
  assert_errors_contain("mux server identity is unavailable", 1, "the refusal says why once")
end)

test("Alt+B flags and clears an unclaimed unix-domain pane and keeps the flag after claim", function()
  local unix_socket = test_dir .. "/human-main.sock"
  local owner_key = internal.sha256("user")
  local unix_realm = internal.sha256(unix_socket)
  local unix_incarnation = hex64("c")
  local function review_path(pid)
    return fixture_pane_dir({
      realm_id = unix_realm, incarnation_id = unix_incarnation, pane_id = pid,
    })
      .. "/reviews/" .. owner_key .. ".json"
  end
  local review_file = review_path("2373")
  os.remove(review_file)
  local domain_cfg = { unix_domains = { { name = "human-main", socket_path = unix_socket } } }
  local review, config = load_key_plugin(nil, copy_json(domain_cfg))
  local function answer(argv)
    local args = plugin_arguments(argv)
    if args and args:match("^tab%-source %-%-socket ") then
      return true, tab_source_response(unix_socket, "c")
    end
    return flag_answer(argv)
  end
  local function press(win, target)
    return press_flag_key(config, "b", win, target, answer)
  end

  local unclaimed = { id = 71, domain = "human-main", published = "2373" }
  local w = pane_window(unclaimed, true)
  local spawned = press(w, unclaimed)
  assert(#spawned == 2, "expected tab-source + set-review, got " .. #spawned)
  local set_args = plugin_arguments(spawned[2])
  assert(set_args:match("^plugin set%-review") and not set_args:find("--launch-id", 1, true),
    "unclaimed set-review must omit --launch-id: " .. tostring(set_args))
  assert(path_exists(review_file), "review file written for unclaimed pane")
  assert(w.action_calls == 1, "setting review redraws once")
  local view = pane_view(unclaimed, review)
  assert(view and view.type == "review" and view.review == true and view.launch_id == nil
    and view.provider == nil, "cached unclaimed view carries review with no launch or provider")
  assert(review.get_attention("2373") == "review", "scalar lookup sees unclaimed review")

  spawned = with_plugin_command(answer, function() poll_win(w, nil, review) end)
  assert(#spawned == 0, "cached domain source requires no spawn on poll")
  view = pane_view(unclaimed, review)
  assert(view and view.review == true and view.type == "review", "poll preserves unclaimed review")

  local reloaded = load_key_plugin(nil, copy_json(domain_cfg))
  poll_win(w, nil, reloaded)
  assert(pane_view(unclaimed, reloaded) == nil,
    "before settle_domain_sources, poll does not spawn or fabricate an address")
  spawned = with_plugin_command(answer, function()
    reloaded._internal.settle_domain_sources(pane_from_entry(unclaimed))
  end)
  assert(#spawned == 1 and plugin_arguments(spawned[1]):match("^tab%-source"),
    "settle_domain_sources queries tab-source once")
  poll_win(w, nil, reloaded)
  local rview = pane_view(unclaimed, reloaded)
  assert(rview and rview.review == true and rview.type == "review",
    "reloaded plugin displays existing unclaimed review")

  spawned = press(w, unclaimed)
  assert(#spawned == 1, "tab-source stays cached on clear")
  local clear_args = plugin_arguments(spawned[1])
  assert(clear_args:match("^plugin clear%-review") and not clear_args:find("--launch-id", 1, true),
    "unclaimed clear-review must omit --launch-id: " .. tostring(clear_args))
  assert(not path_exists(review_file), "review file removed")
  assert(pane_view(unclaimed, review) == nil, "cleared unclaimed view is nil")

  spawned = press(w, unclaimed)
  assert(#spawned == 1 and plugin_arguments(spawned[1]):match("^plugin set%-review"))
  assert(path_exists(review_file), "review file re-created before claim")
  local wire = wire_for("2373", unix_realm)
  wire.address.incarnation_id = unix_incarnation
  local realm_dir = test_dir .. "/v2/realms/" .. unix_realm
  write_json_path(realm_dir .. "/realm.json", record_at(wire.address, "realm"))
  write_json_path(realm_dir .. "/incarnations/" .. unix_incarnation .. "/incarnation.json",
    record_at(wire.address, "incarnation"))
  write_sample(fixture_pane_dir(wire.address) .. "/claim.json", "claim",
    { address = wire.address, launch_id = wire.launch_id })
  local claimed = { id = 71, domain = "human-main", attention = wire }
  poll_v2(claimed, nil, review)
  local cview = pane_view(claimed, review)
  assert(cview and cview.type == "review" and cview.review == true
      and cview.launch_id == wire.launch_id,
    "claimed pane keeps the user review set while unclaimed")
  assert(pane_view(unclaimed, review) == nil,
    "unclaimed pane must not read a stale claimed view before the next poll")

  os.remove(review_file)
  local sibling_unclaimed = { id = 72, domain = "human-main", published = "2374" }
  local sibling_review = review_path("2374")
  os.remove(sibling_review)
  spawned = press(tab_window({ claimed, sibling_unclaimed },
    { focused = true, active_pane_id = sibling_unclaimed }), sibling_unclaimed)
  assert(#spawned == 1 and path_exists(sibling_review), "flagged unclaimed sibling")
  spawned = press(tab_window({ claimed, sibling_unclaimed },
    { focused = true, active_pane_id = claimed }), claimed)
  assert(#spawned == 1 and plugin_arguments(spawned[1]):match("^plugin clear%-review")
    and not plugin_arguments(spawned[1]):find("--launch-id", 1, true),
    "pressing Alt+B on claimed sibling clears unclaimed sibling without --launch-id")
  assert(not path_exists(sibling_review), "unclaimed sibling review file removed")
end)

test("Alt+B refuses an unclaimed pane on a configured remote domain", function()
  local _, config = load_key_plugin({
    remote_domains = { ["pc-box"] = {
      command = { "/bin/sh", "-c" }, socket = test_dir .. "/remote.sock",
      dir = test_dir .. "/remote-state", attention = test_dir .. "/bin/attention",
    } },
  })
  assert(#drain_errors() == 0, "valid remote_domains option logs no error")
  local remote_unclaimed = { id = 81, domain = "pc-box", published = "9" }
  local spawned = press_flag_key(config, "b", pane_window(remote_unclaimed, true), remote_unclaimed)
  assert(#spawned == 0, "remote unclaimed pane spawns nothing")
  assert_errors_contain("runs on the machine behind domain pc-box", 1, "expected remote refusal")
end)

-- ── Attention v2: protocol, identity, and wall-age reader ───────────────────

test("Lua accepts and rejects every shared protocol fixture row", function()
  assert(internal.sha256("") ==
      "e3b0c44298fc1c149afbf4c8996fb92427ae41e4649b934ca495991b7852b855",
    "SHA-256 empty-string vector must match")
  assert(internal.sha256("abc") ==
      "ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad",
    "SHA-256 abc vector must match")
  local results = fixtures.parse_fixture_cases(protocol_fixture)
  assert(#results == #protocol_fixture.parse_cases, "every parse row must run")
  for _, result in ipairs(results) do
    assert(result.actual == result.expected,
      result.id .. " expected " .. tostring(result.expected) .. ", got " .. tostring(result.actual))
  end
end)

test("text checks refuse C1 controls the way Rust's char::is_control does", function()
  local api = load_protocol()
  -- C1 boundaries: U+0080, U+0085 (NEL), U+009F.
  for _, text in ipairs({ "a\194\128b", "tty\194\133", "\194\159" }) do
    assert(not api.is_safe_text(text, 256), "C1 text passed: " .. text:gsub("[\128-\255]", "?"))
  end
  -- Non-control neighbours: U+00A0, U+00E9, U+2028.
  for _, text in ipairs({ "a\194\160b", "caf\195\169", "a\226\128\168b" }) do
    assert(api.is_safe_text(text, 256), "non-control text refused")
  end
  local claim = internal.deep_copy(SAMPLES.claim)
  claim.tty_path = "/dev/tty\194\133"
  local parsed, problem = api.parse_v2_record(claim, "claim")
  assert(not parsed and problem.code == "record_invalid", "a C1 path must make the record invalid")
  claim.tty_path = "/dev/ttyNEL"
  parsed, problem = api.parse_v2_record_json(encode_json(claim):gsub("NEL", "\\u0085"), "claim")
  assert(not parsed and problem.code == "record_invalid",
    "an escaped C1 must make the record invalid")
end)

test("Lua decides every shared binding end row as Rust does", function()
  local results = fixtures.fixture_ends_binding_cases(protocol_fixture)
  assert(#results == #protocol_fixture.ends_binding_cases and #results > 0,
    "every binding end row must run")
  for _, result in ipairs(results) do
    assert(result.actual == result.expected,
      result.id .. " expected " .. tostring(result.expected) .. ", got " .. tostring(result.actual))
  end
end)

test("Lua counts and renders children for every shared coverage row", function()
  local results = fixtures.fixture_children_coverage_cases(protocol_fixture)
  assert(#results == #protocol_fixture.children_coverage_cases and #results > 0,
    "every coverage row must run")
  for _, result in ipairs(results) do
    for _, field in ipairs({ "count", "waiting", "coverage", "renders" }) do
      assert(result.actual[field] == result.expected[field],
        result.id .. " " .. field .. " expected " .. tostring(result.expected[field])
          .. ", got " .. tostring(result.actual[field]))
    end
  end
end)

test("20-digit clocks preserve adjacent nanoseconds without whole-value conversion", function()
  local before = "09999999999999999998"
  local after = "09999999999999999999"
  assert(internal.compare_ns20(before, after) == -1, "adjacent observations must remain ordered")
  local seconds, nanos = internal.unix_ns_parts(after)
  assert(seconds == 9999999999 and nanos == 999999999,
    "the safe seconds and nanos parts must be parsed separately")
  local exact, exact_error = internal.age_exceeds_ms("00000000610000000000", "00000000010000000000",
    600000)
  local late, late_error = internal.age_exceeds_ms("00000000610000000001", "00000000010000000000",
    600000)
  assert(exact == false and exact_error == nil, "exact TTL equality remains eligible")
  assert(late == true and late_error == nil, "one nanosecond later is ineligible")
end)

test("full addresses isolate same-basename mux realms", function()
  local first = WIRE_SAMPLE.address
  local second = { realm_id = hex64("9"), incarnation_id = first.incarnation_id,
    pane_id = first.pane_id }
  assert(internal.address_cache_key(first) ~= internal.address_cache_key(second),
    "realm digest must participate in the cache key even when display basenames match")
end)

test("a complete v2 state tree reaches both pure renderers", function()
  materialize_state_case()
  local scheduled = {}
  poll_v2(v2_pane(4242, nil, { published = 42 }), fixture_poll_options({
    call_after = function(delay, cb)
      scheduled[#scheduled + 1] = { delay = delay, callback = cb }
    end,
  }))
  local view = assert(cached_view(WIRE_SAMPLE), "full-address view must be cached")
  local expected = protocol_fixture.state_case.expected_view
  assert(view.activity_type == expected.activity_type, "activity type must reach AttentionView")
  assert(view.binding_phase == expected.binding_phase, "matching end must set ended phase")
  assert(view.pane_presence == expected.pane_presence, "the observed pane is present")
  assert(view.reader_confidence == expected.reader_confidence, "matching live claim confirms view")
  assert(view.binding_health == expected.binding_health, "fixture should remain valid")
  assert(view.provider == expected.provider, "provider belongs to the binding-backed view")
  assert(view.subagents == expected.subagents
      and view.subagents_uncertain == expected.subagents_uncertain,
    "an ended session's children are not running, and that is known")
  assert(view.review == expected.review, "review overlay composes with activity and end")

  local default_rendered = format_tab_title(tab(4242, 4243, false))
  local manual_attention
  local manual_rendered = attention.wrap_title_formatter(function(_, ctx)
    manual_attention = ctx.attention
    return "manual"
  end)(tab(4242, 4243, false))
  local expected_render = protocol_fixture.state_case.expected_render
  assert(type(default_rendered) == "table" and type(manual_rendered) == "table",
    "both renderers should return a tinted tab")
  assert(default_rendered[1].Background.Color == expected_render.color,
    "built-in renderer must use the winning marker tint")
  assert(default_rendered[2].Text:find(expected_render.indicator, 1, true),
    "built-in renderer must append the exact child count")
  assert(manual_attention[1] == expected_render.indicator
      and manual_attention[2] == expected_render.type
      and manual_attention[3] == expected_render.color,
    "manual renderer context must match the built-in projection")
  assert(#scheduled == 0, "nothing in the tree expires, so no reread is scheduled")
end)

test("activity TTL uses written Unix time while event order stays monotonic", function()
  local activity_path = fixture_binding_dir() .. "/activity.json"
  write_sample(activity_path, "activity", { ttl_ms = 600000 })
  local exact = read_v2_view(4251, nil, "00000000610000000000")
  local late = read_v2_view(4251, nil, "00000000610000000001")
  assert(exact.activity_type == "notify", "activity remains eligible at exact TTL equality")
  assert(late.activity_type == nil, "activity expires one nanosecond after its wall boundary")
  assert(internal.compare_ns20("00000000000000000001", "00000000000000000002") == -1,
    "newer observed_mono_ns wins even if its written_at_unix_ns is earlier")
  write_sample(activity_path, "activity")
end)

test("a renewed thinking activity stays shown past its first write and sends no new view", function()
  materialize_state_case()
  local activity_path = fixture_binding_dir() .. "/activity.json"
  local activity = write_sample(activity_path, "activity", {
    type = "thinking", ttl_ms = 30000, written_at_unix_ns = "00000000010000000000",
  })
  local instance, messages = load_observing_plugin()
  local pane = v2_pane(4281)
  local window = poll_win(pane_window(pane), { now_unix_ns = "00000000020000000000" }, instance)
  assert(#messages == 1 and messages[1].kind == "initial", "precondition: one initial view")
  assert(messages[1].view.activity_type == "thinking", "the mark is shown inside its first limit")

  activity.written_at_unix_ns = "00000000030000000000"
  write_json_path(activity_path, activity)
  poll_win(window, { now_unix_ns = "00000000050000000000" }, instance)
  assert(pane_view(pane, instance).activity_type == "thinking",
    "the same event is still shown after the first write time plus ttl_ms")
  assert(#messages == 1,
    "rewriting the write time of the same event is not a new view, got " .. #messages)
  write_sample(activity_path, "activity")
end)

test("a record written after the poll's clock sample is fresh, not clock skew", function()
  materialize_state_case()
  local activity_path = fixture_binding_dir() .. "/activity.json"
  write_sample(activity_path, "activity",
    { ttl_ms = 600000, written_at_unix_ns = "00000000610000000005" })
  local clock = { "00000000610000000000", "00000000610000000009" }
  local sampled = 0
  poll_v2(v2_pane(4271), {
    call_after = function() end,
    utc_now = function()
      sampled = sampled + 1
      return clock[math.min(sampled, #clock)]
    end,
  })
  local view = cached_view(WIRE_SAMPLE)
  write_sample(activity_path, "activity")
  assert(view.activity_type == "notify",
    "an activity written a moment after the sample was dropped")
  assert(not has_diagnostic(view.diagnostics, "clock_skew"),
    "a later write is not a clock that is ahead")
end)

test_cases({
  { name = "an activity clear watermark hides older activity and permits newer activity",
    steps = {
      { file = "activity-clear.json", sample = "activity_clear",
        patch = { observed_mono_ns = "00000000004000000000" },
        pane = 4280, view = { activity_type = ABSENT } },
      { file = "activity.json", sample = "activity",
        patch = { event_id = "00000000-0000-4000-8000-000000000013",
          observed_mono_ns = "00000000005000000000" },
        pane = 4280, view = { activity_type = "notify" } },
    } },
  { name = "an unreadable activity clear watermark fails closed",
    steps = { { deny = "activity-clear.json", pane = 4281,
      view = { activity_type = ABSENT, reader_confidence = "unconfirmed" } } } },
  { name = "a newer same-binding confirmation reopens an older end snapshot",
    steps = { { file = "binding.json", sample = "binding",
      patch = { observed_mono_ns = "00000000005000000000",
        event_id = "00000000-0000-4000-8000-000000000014" },
      pane = 4282, view = { binding_phase = "active" } } } },
  -- Monotonic clocks reset on reboot, so end.json can carry a smaller stamp than binding.json.
  { name = "an end naming its binding event ends it though its stamp is older, as after a reboot",
    steps = {
      { file = "binding.json", sample = "binding",
        patch = { observed_mono_ns = "00000000005000000000" },
        end_for_binding = true, pane = 4283, view = { binding_phase = "ended" } },
      { file = "binding.json", sample = "binding",
        patch = { observed_mono_ns = "00000000005000000000",
          event_id = "00000000-0000-4000-8000-000000000015" },
        pane = 4284, view = { binding_phase = "active" } },
    } },
}, function(case)
  materialize_state_case()
  local binding_dir = fixture_binding_dir()
  for index, step in ipairs(case.steps) do
    local view
    if step.deny then
      local ok, result = call_with_denied_open(binding_dir .. "/" .. step.deny,
        "permission denied", read_v2_view, step.pane)
      assert(ok, "read failure escaped: " .. tostring(result))
      view = result
    else
      local written = write_sample(binding_dir .. "/" .. step.file, step.sample, step.patch)
      if step.end_for_binding then
        write_sample(binding_dir .. "/end.json", "binding_end",
          { binding_event_id = written.event_id })
      end
      view = read_v2_view(step.pane)
    end
    assert_fields(view, step.view, "step " .. index)
  end
end)

test("raw subagent and review ids never become fixture paths", function()
  for _, entry in ipairs(protocol_fixture.state_case.files) do
    assert(not entry.path:find(SAMPLES.child_presence_set.live[1].agent_id, 1, true),
      "raw agent_id leaked into a state path")
    assert(not entry.path:find(SAMPLES.review.owner_id, 1, true),
      "raw review owner leaked into a state path")
  end
end)

test("one v2 poll samples UTC once and formatting samples no clock", function()
  local samples, scheduled = 0, 0
  poll_v2(v2_pane(4244, nil, { published = 42 }), {
    utc_now = function()
      samples = samples + 1
      return fixture_now
    end,
    call_after = function() scheduled = scheduled + 1 end,
  })
  assert(samples == 1, "one poll must use one UTC sample for every record")
  format_tab_title(tab(4244, 4245, false))
  attention.wrap_title_formatter(function() return "manual" end)(tab(4244, 4245, false))
  assert(samples == 1, "formatters must remain clock-free")
  assert(scheduled <= 1, "one poll must not stack TTL timers")
end)

test("call_after only wakes a fresh TTL read", function()
  materialize_state_case()
  local activity_path = fixture_binding_dir() .. "/activity.json"
  write_sample(activity_path, "activity", { ttl_ms = 600000 })
  local callback = nil
  local clock_value = "00000000610000000000"
  poll_v2(v2_pane(4250, nil, { published = 42 }), fixture_poll_options({
    now_unix_ns = clock_value,
    call_after = function(_, scheduled_callback) callback = scheduled_callback end,
  }))
  assert(type(callback) == "function",
    "an activity at its exact TTL boundary must schedule a reread")
  assert(cached_view(WIRE_SAMPLE).activity_type == "notify",
    "scheduling alone must not expire the activity")

  clock_value = "00000000610000000001"
  with_override(wezterm, "time", {
    now = function()
      local seconds = clock_value:sub(1, 11):gsub("^0+", "")
      if seconds == "" then seconds = "0" end
      return {
        format_utc = function(_, format)
          assert(format == "%s%9f", "the plugin requested an unexpected UTC format")
          return seconds .. clock_value:sub(12, 20)
        end,
      }
    end,
    call_after = function() error("expired state must not schedule another TTL wakeup") end,
  }, callback)
  write_sample(activity_path, "activity")
  assert(cached_view(WIRE_SAMPLE).activity_type == nil,
    "the fresh read one nanosecond later must derive expiry")
end)

test("a child's count does not depend on the clock, and a quiet child keeps counting", function()
  write_activity(4247, "notify")
  write_subagents(4247, 2)
  for _, options in ipairs({
    { now_unix_ns = "99999999999999999999" },
    { utc_now = function() return nil, "probe_unavailable" end },
  }) do
    options.call_after = function() end
    attention.poll(tab_window({ 4246, 4247 }), options)
    local view = assert(pane_view(4247), "the pane has a view")
    assert(view.type == "notify", "non-TTL activity must survive any clock")
    assert(view.subagents == 2,
      "both running children are counted, got " .. tostring(view.subagents))
  end
  assert_errors_contain("probe_unavailable", nil, "the unavailable clock must be diagnosed")
end)

test("an invalid or future identity is diagnosed and shows nothing", function()
  local future = copy_json(WIRE_SAMPLE)
  future.wire = 3
  for _, probe in ipairs({
    { 7780, "not-json", "record_invalid", true }, { 7783, future, "future_schema", false },
  }) do
    attention.poll(pane_window(v2_pane(probe[1], probe[2], { published = 7781 })))
    assert(get_attention(7781) == nil)
    if probe[4] then
      local rendered = format_tab_title(tab(probe[1], 7782, false))
      assert(type(rendered) == "string" and not rendered:find(MARK.notify .. " ", 1, true))
    end
    assert_errors_contain(probe[3], 1)
  end
end)

test_cases({
  { name = "a core interior-address mismatch makes the v2 view invalid",
    mode = "claim", wire = 43, pane = 4247, pub = 43,
    view = { binding_health = "invalid", activity_type = ABSENT }, err = "record_invalid" },
  { name = "a future core record stays visible as future schema",
    mode = "claim", wire = 44, pane = 4253, pub = 7791, patch = { schema = 4 },
    view = { binding_health = "future_schema", activity_type = ABSENT }, err = "future_schema" },
  { name = "an unreadable core v2 record is unavailable rather than absent",
    mode = "deny_read", pane = 4248, diag = "probe_unavailable",
    view = {
      binding_health = "invalid", reader_confidence = "unconfirmed", pane_presence = "unavailable",
    } },
  { name = "a poll read failure preserves the last v2 view as unavailable",
    mode = "deny_poll", pane = 4252, err = "probe_unavailable",
    view = {
      activity_type = "notify", pane_presence = "unavailable", reader_confidence = "unconfirmed",
    } },
}, function(case)
  local view
  if case.mode == "deny_read" then
    local ok, result = call_with_denied_open(fixture_pane_dir() .. "/claim.json",
      "permission denied", read_v2_view, case.pane)
    assert(ok, "read failure escaped")
    view = result
  elseif case.mode == "deny_poll" then
    local window = poll_v2(v2_pane(case.pane, nil, { published = 42 }))
    assert(cached_view(WIRE_SAMPLE).activity_type == "notify")
    assert_poll_denied(fixture_pane_dir() .. "/claim.json", window)
    view = cached_view(WIRE_SAMPLE)
  else
    local wire = wire_for(case.wire)
    local patch = case.patch and merge({ address = wire.address }, case.patch) or nil
    write_sample(fixture_pane_dir(wire.address) .. "/claim.json", "claim", patch)
    poll_v2(v2_pane(case.pane, wire, { published = case.pub }))
    view = cached_view(wire)
  end
  assert_fields(view, case.view, "core fault view")
  if case.diag then assert(has_diagnostic(view.diagnostics, case.diag)) end
  if case.err then assert_errors_contain(case.err, nil) end
end)

test_cases({
  { name = "a child set that cannot be counted shows +? until a readable one replaces it",
    pane = 4249, subs = 1, stages = {
      { nil, { subagents = 1, subagents_uncertain = false }, "+1 " },
      { "duplicate", { subagents = 0, subagents_uncertain = true, binding_health = "invalid" },
        "+? ", 0 },
      { "future", { subagents_uncertain = true, binding_health = "future_schema" }, "+? " },
      { "one", { subagents = 1, subagents_uncertain = false }, "+1 " },
    } },
  { name = "an unreadable child set keeps the count read before, and is unknown with no earlier read",
    pane = 4253, subs = 2, stages = {
      { nil, { subagents = 2 } },
      { "deny:children.json",
        { subagents = 2, subagents_uncertain = false, pane_presence = "unavailable" } },
      { "fresh_deny:children.json", { subagents = 0, subagents_uncertain = true }, "+? " },
    } },
  { name = "an end record that cannot be read leaves the child count unknown",
    pane = 4257, subs = 2, stages = {
      { "fresh_deny:end.json", { subagents = 0, subagents_uncertain = true }, "+? " },
    } },
  { name = "an ended session counts no children, and a resumed one none until its set applies the end",
    pane = 4254, act = "stop", stages = {
      { "end_with_children",
        { binding_phase = "ended", subagents = 0, subagents_uncertain = false } },
      { "resume_binding",
        { binding_phase = "active", subagents = 0, subagents_uncertain = false } },
    } },
}, function(case)
  local pane_id = case.pane
  if case.act then write_activity(pane_id, case.act) end
  if case.subs then write_subagents(pane_id, case.subs) end
  local root = seeded_records_root(pane_id)
  for _, stage in ipairs(case.stages) do
    local op = stage[1]
    local fresh = false
    local deny_file
    if op == "duplicate" or op == "future" then
      local set = seeded_record(pane_id, "child_presence_set")
      if op == "duplicate" then set.live[2] = copy_json(set.live[1]) else set.schema = 4 end
      write_child_set(root .. "/children.json", set)
    elseif op == "one" then
      write_subagents(pane_id, 1)
    elseif op == "end_with_children" then
      local set = seeded_record(pane_id, "child_presence_set")
      set.live = {
        { agent_id = "before-end", last_event = "tool", status = "running",
          last_mono_ns = "00000000003000000000" },
        { agent_id = "after-end", last_event = "permission", status = "waiting",
          last_mono_ns = "00000000006000000000" },
      }
      write_child_set(root .. "/children.json", set)
      write_sample(root .. "/end.json", "binding_end", {
        address = seeded_wire(pane_id).address, binding_event_id = SAMPLES.binding.event_id,
      })
    elseif op == "resume_binding" then
      write_sample(root .. "/binding.json", "binding", {
        address = seeded_wire(pane_id).address,
        event_id = "00000000-0000-4000-8000-000000000031",
        observed_mono_ns = "00000000005000000000",
      })
    elseif op then
      fresh = op:sub(1, 6) == "fresh_"
      deny_file = op:match(":(.+)$")
    end
    local instance = fresh and load_test_plugin() or nil
    if deny_file then
      assert_poll_denied(root .. "/" .. deny_file, pane_window(pane_id), nil, instance)
    else
      poll({ pane_id })
    end
    assert_fields(cached_view(pane_id, instance), stage[2], "child view")
    if stage[3] then assert(visible_for({ pane_id }, instance).indicator == stage[3]) end
    if stage[4] ~= nil then assert(pane_view(pane_id, instance).subagents == stage[4]) end
  end
  drain_errors()
end)

test("files a former writer kept per child are not read for children", function()
  write_subagents(4255, 1)
  local root = seeded_records_root(4255)
  mkdir_p(root .. "/agents")
  write_file(root .. "/agents/child.json", "not a record")
  write_file(root .. "/agents-clear.json", "not a record")
  write_file(root .. "/agents-floor.json", "not a record")
  poll({ 4255 })
  local view = cached_view(4255)
  assert(view.subagents == 1, "only the set's child is counted, got " .. tostring(view.subagents))
  assert(view.binding_health == "valid", "an unreadable file of the former layout is not diagnosed")
end)

-- ── Attention v2: reader, review, lifecycle and cleanup regressions ─────────

test_cases({
  { name = "cache recovery never crosses a launch identity boundary",
    pane = 4260, next_launch = "00000000-0000-4000-8000-000000000020",
    view = {
      launch_id = "00000000-0000-4000-8000-000000000020", activity_type = ABSENT, subagents = 0,
    } },
  { name = "cache recovery recalculates TTL and never rearms an expired deadline",
    pane = 4261, ttl_ms = 600000,
    initial_now = "00000000610000000000", denied_now = "00000000610000000001" },
}, function(case)
  materialize_state_case()
  local activity_path = fixture_binding_dir() .. "/activity.json"
  if case.ttl_ms then write_sample(activity_path, "activity", { ttl_ms = case.ttl_ms }) end
  local window = poll_v2(v2_pane(case.pane),
    case.initial_now and fixture_poll_options({ now_unix_ns = case.initial_now }) or nil)
  if case.next_launch then
    local next_wire = wire_for(nil, nil, case.next_launch)
    assert_poll_denied(fixture_pane_dir(next_wire.address) .. "/claim.json",
      pane_window(v2_pane(case.pane, next_wire)), nil, nil, "launch-change read failure escaped")
    assert_fields(cached_view(next_wire), case.view, "launch boundary recovery")
  else
    assert(get_attention(42) == "notify", "precondition: the exact-boundary activity shows")
    local scheduled = {}
    assert_poll_denied(fixture_pane_dir() .. "/claim.json", window, fixture_poll_options({
      now_unix_ns = case.denied_now,
      call_after = function(delay, callback)
        scheduled[#scheduled + 1] = { delay = delay, callback = callback }
      end,
    }), nil, "expired-boundary read failure escaped")
    write_sample(activity_path, "activity")
    assert(get_attention(42) ~= "notify" and #scheduled == 0)
  end
  drain_errors()
end)

test("an unbound launch reads and applies its exact acknowledgement", function()
  local wire = wire_for(45, nil, "00000000-0000-4000-8000-000000000021")
  local pane_root = fixture_pane_dir(wire.address)
  local launch_root = pane_root .. "/launches/" .. wire.launch_id
  local event_id = "00000000-0000-4000-8000-000000000022"
  write_sample(pane_root .. "/claim.json", "claim",
    { address = wire.address, launch_id = wire.launch_id })
  write_sample(launch_root .. "/activity.json", "activity", {
    address = wire.address, launch_id = wire.launch_id, target = { kind = "launch" },
    event_id = event_id,
  })
  write_sample(launch_root .. "/ack.json", "acknowledgement", {
    address = wire.address, launch_id = wire.launch_id, target = { kind = "launch" },
    activity_event_id = event_id,
  })
  assert(read_v2_view(4263, wire).activity_type == nil,
    "matching launch acknowledgement must suppress activity")
end)

local function canonical_fixture_glob(pattern)
  local selected = {}
  for _, path in ipairs(wezterm.glob(pattern)) do
    if path:find(SAMPLES.review.owner_key, 1, true) then selected[#selected + 1] = path end
  end
  return selected
end

local function seed_record_recovery(window_id)
  materialize_state_case()
  local pane_root = fixture_pane_dir()
  local launch_root = pane_root .. "/launches/" .. SAMPLES.claim.launch_id
  local records_root = launch_root .. "/bindings/" .. SAMPLES.binding.binding_id
  -- Remove end.json so the fixture's session and its two children are active.
  os.remove(records_root .. "/end.json")
  local window = poll_win(pane_window(v2_pane(window_id), { window_id = window_id }),
    { glob = canonical_fixture_glob })
  local view = cached_view(SAMPLES.claim.address)
  assert(view.subagents == 2, "seed children must be running")
  assert(view.activity_type == "notify", "seed activity must be visible")
  return window, SAMPLES.claim.address, pane_root, launch_root, records_root
end

test_cases({
  { name = "a fresh binding pointer prevents recovery of an older binding",
    window_id = 9011, mode = "new_binding",
    view = { activity_type = ABSENT, subagents = 0 }, binding_changed = true },
  { name = "fresh acknowledgement and stopped child survive an unrelated review read failure",
    window_id = 9012, mode = "stop_and_ack",
    view = { activity_type = ABSENT, subagents = 0, subagents_uncertain = false } },
  { name = "record recovery rejects cached TTL state when UTC precedes its write",
    window_id = 9013, mode = "ttl_skew", now_unix_ns = "00000000009000000000",
    view = { activity_type = ABSENT, subagents = 2 }, diag = "clock_skew" },
  { name = "a review gone between the glob and its read is a failed read",
    window_id = 9014, mode = "missing_glob", invalid_health = true },
}, function(case)
  local window, address, pane_root, launch_root, records_root = seed_record_recovery(case.window_id)
  local review_path = pane_root .. "/reviews/" .. SAMPLES.review.owner_key .. ".json"
  if case.mode == "missing_glob" then
    local reviews = pane_root .. "/reviews"
    poll_win(window, {
      glob = function(pattern)
        local paths = canonical_fixture_glob(pattern)
        if pattern == reviews .. "/*.json" then
          paths[#paths + 1] = reviews .. "/" .. hex64("e") .. ".json"
        end
        return paths
      end,
    })
  else
    local deny_path = review_path
    if case.mode == "new_binding" then
      local new_id = hex64("a")
      write_sample(launch_root .. "/current-binding.json", "current_binding",
        { binding_id = new_id })
      deny_path = launch_root .. "/bindings/" .. new_id .. "/binding.json"
    elseif case.mode == "stop_and_ack" then
      local stopped = copy_json(SAMPLES.child_presence_set)
      stopped.revision = "00000000-0000-4000-8000-000000000030"
      stopped.live = {}
      write_child_set(records_root .. "/children.json", stopped)
      write_sample(records_root .. "/ack.json", "acknowledgement",
        { activity_event_id = SAMPLES.activity.event_id })
    elseif case.mode == "ttl_skew" then
      write_sample(records_root .. "/activity.json", "activity", { ttl_ms = 600000 })
    end
    assert_poll_denied(deny_path, window,
      fixture_poll_options({ glob = canonical_fixture_glob, now_unix_ns = case.now_unix_ns }))
    if case.mode == "ttl_skew" then write_sample(records_root .. "/activity.json", "activity") end
  end
  local view = cached_view(address)
  if case.view then assert_fields(view, case.view, "recovery view") end
  if case.binding_changed then assert(view.binding_id ~= SAMPLES.current_binding.binding_id) end
  if case.invalid_health then assert(view.binding_health ~= "valid") end
  if case.diag then assert(has_diagnostic(view.diagnostics, case.diag)) end
  drain_errors()
end)

test("focused v2 acknowledgement targets only the active pane's exact event", function()
  local wire = materialize_v2_fixture(51)
  local sibling_wire = materialize_v2_fixture(52)
  local binding_root_path = fixture_binding_dir(wire)
  local sibling_root = fixture_binding_dir(sibling_wire)
  os.remove(binding_root_path .. "/ack.json")
  os.remove(sibling_root .. "/ack.json")
  local active = v2_pane(9051, wire)
  local sibling = v2_pane(9052, sibling_wire)
  with_plugin_command(acknowledging_answer, function()
    poll_win(tab_window({ active, sibling }, { focused = true, active_pane_id = active }))
  end)
  local ack = assert(internal.parse_v2_record_json(
    assert(read_path(binding_root_path .. "/ack.json")),
    "acknowledgement"))
  assert(ack.activity_event_id == SAMPLES.activity.event_id,
    "the acknowledgement must name the event the active pane displayed")
  assert(ack.target.kind == "binding" and ack.target.binding_id == SAMPLES.binding.binding_id,
    "the acknowledgement must name the selected binding")
  assert(not path_exists(sibling_root .. "/ack.json"),
    "focusing one claimed pane must not acknowledge its sibling")
  assert(cached_view(wire).activity_type == nil,
    "the exact acknowledged activity must be suppressed on the same poll")
end)

local function instance_knowing_its_mux(socket, incarnation_id)
  local instance = load_test_plugin()
  with_override(wezterm, "run_child_process",
    function() return true, tab_source_response(socket, incarnation_id), "" end,
    function() instance._internal.acquire_tab_source(socket) end)
  assert(instance._internal.tab_source(), "precondition: the source was answered")
  return instance
end

local function v2_ack_path(wire)
  return fixture_binding_dir(wire) .. "/ack.json"
end

local function focus_v2_pane(instance, spec)
  with_plugin_command(acknowledging_answer, function()
    poll_win(pane_window(spec, true), nil, instance)
  end)
end

test_cases({
  { name = "a local pane naming another mux's pane of the same number is refused, not acknowledged",
    probes = {
      { socket = "/test/own-gui.sock", inc = WIRE_SAMPLE.address.incarnation_id, pane = 53,
        local_acked = false, check_nil_view = true, err = "another mux",
        -- On a mux-client pane the published address belongs to the server, not this GUI.
        client_pane = 9053, restore = true },
    } },
  { name = "a local pane naming this GUI's own mux is read, and another incarnation of it is not",
    probes = {
      { socket = "/test/own-gui-2.sock", inc = WIRE_SAMPLE.address.incarnation_id, pane = 54,
        use_socket_realm = true, local_acked = true },
      { socket = "/test/own-gui-2.sock", inc = "c", pane = 55,
        use_socket_realm = true, local_acked = false, err = "another mux" },
    } },
}, function(case)
  for _, probe in ipairs(case.probes) do
    local instance = instance_knowing_its_mux(probe.socket, probe.inc)
    local realm = probe.use_socket_realm and internal.sha256(probe.socket) or nil
    local wire = materialize_v2_fixture(probe.pane, realm)
    os.remove(v2_ack_path(wire))
    focus_v2_pane(instance, { id = probe.pane, domain = "local", attention = wire })
    assert(path_exists(v2_ack_path(wire)) == probe.local_acked)
    if probe.check_nil_view then assert(cached_view(wire, instance) == nil) end
    if probe.err then assert_errors_contain(probe.err, 1) end
    if probe.client_pane then
      focus_v2_pane(instance, v2_pane(probe.client_pane, wire))
      assert(path_exists(v2_ack_path(wire)))
    end
    if probe.restore then materialize_v2_fixture(probe.pane) end
  end
end)

test("a GUI with the manual renderer still asks who its mux is", function()
  local socket = "/test/own-gui-manual.sock"
  local first = #(handlers["update-status"] or {}) + 1
  local instance = load_test_plugin({ renderer = "manual" })
  local window = window_double({ tabs = {} })
  with_tab_source(function() return true, tab_source_response(socket, "d"), "" end, function()
    for index = first, #(handlers["update-status"] or {}) do
      handlers["update-status"][index](window)
    end
  end, socket)
  assert(instance._internal.tab_source(),
    "local panes are checked against the answer, so it is asked for")
end)

test("before a GUI knows its own mux, a local pane is checked against its socket's realm", function()
  local socket = "/test/own-gui-3.sock"
  local instance = load_test_plugin()
  local calls = 0
  local foreign = materialize_v2_fixture(56)
  local own = materialize_v2_fixture(57, internal.sha256(socket))
  local window = tab_window({
    { id = 56, domain = "local", attention = foreign },
    { id = 57, domain = "local", attention = own },
  })
  local function refusals()
    local count = 0
    for _, message in ipairs(drain_errors()) do
      if message:find("another mux", 1, true) then count = count + 1 end
    end
    return count
  end
  with_clock(function(advance)
    with_tab_source(function()
      calls = calls + 1
      if calls == 1 then return false, "", "unused failure text" end
      return true, tab_source_response(socket, WIRE_SAMPLE.address.incarnation_id), ""
    end, function()
      poll_win(window, nil, instance)
      assert(cached_view(own, instance) ~= nil, "a pane of the socket's realm is read at once")
      assert(cached_view(foreign, instance) == nil, "another realm's is not read yet")
      assert(#drain_errors() == 0, "nothing is wrong yet: the answer is still to come")
      instance._internal.acquire_tab_source(socket)
      poll_win(window, nil, instance)
      assert(cached_view(own, instance) ~= nil, "still read while the retry waits")
      assert(cached_view(foreign, instance) == nil, "another realm's is still not read")
      assert(refusals() == 0, "a failed run with a retry to come refuses nothing")
      advance(60)
      instance._internal.acquire_tab_source(socket)
      poll_win(window, nil, instance)
    end, socket)
  end)
  assert(calls == 2, "the retry ran, got " .. calls)
  assert(cached_view(own, instance) ~= nil, "this GUI's own pane is read once answered")
  assert(cached_view(foreign, instance) == nil, "and another realm's is refused")
  assert(refusals() == 1, "the refusal is logged once the answer names this GUI's mux")
end)

test("Alt+B uses full addresses and clearing leaves other owners and activity", function()
  local wire_a = materialize_v2_fixture(61)
  local wire_b = materialize_v2_fixture(61, hex64("9"))
  local pane_a_root = fixture_pane_dir(wire_a.address)
  local pane_b_root = fixture_pane_dir(wire_b.address)
  os.remove(pane_a_root .. "/reviews/" .. SAMPLES.review.owner_key .. ".json")
  os.remove(pane_b_root .. "/reviews/" .. SAMPLES.review.owner_key .. ".json")

  local _, config = load_key_plugin()
  local entry_a = { id = 9061, domain = "unix-a", attention = wire_a }
  local entry_b = { id = 9062, domain = "unix-b", attention = wire_b }
  local window = tab_window({ entry_a, entry_b }, { focused = true, active_pane_id = entry_a })
  local user_key = internal.sha256("user")
  local user_path = pane_a_root .. "/reviews/" .. user_key .. ".json"

  press_flag_key(config, "b", window, entry_a)
  local user_record = assert(internal.parse_v2_record_json(assert(read_path(user_path)), "review"))
  assert(user_record.owner_id == "user" and user_record.address.realm_id == wire_a.address.realm_id,
    "Alt+B must write the exact user owner record under the active full address")
  assert(not path_exists(pane_b_root .. "/reviews/" .. user_key .. ".json"),
    "a same-number pane in another realm must not be flagged")

  local other_key = internal.sha256("pi-bus")
  write_sample(pane_b_root .. "/reviews/" .. other_key .. ".json", "review", {
    address = wire_b.address, owner_id = "pi-bus", owner_key = other_key,
    event_id = "00000000-0000-4000-8000-000000000041",
  })
  local activity_path = fixture_binding_dir(wire_b) .. "/activity.json"
  local activity_before = assert(read_path(activity_path))

  press_flag_key(config, "b", window, entry_a)
  assert(not path_exists(user_path), "a press must remove the active pane's user review")
  assert(path_exists(pane_b_root .. "/reviews/" .. other_key .. ".json"),
    "another owner's review is that owner's to withdraw")
  assert(read_path(activity_path) == activity_before,
    "clearing a review must preserve unrelated activity bytes")
end)

test("Alt+B names the launch the pane published, and says once why the command refused", function()
  local wire = materialize_v2_fixture(81)
  run_shell("rm -f " .. shell_quote(fixture_pane_dir(wire.address)) .. "/reviews/*.json")
  wire.launch_id = "00000000-0000-4000-8000-000000000999"
  local _, config = load_key_plugin()
  local spec = v2_pane(9081, wire)
  local window = pane_window(spec, true)
  local spawned = press_flag_key(config, "b", window, spec, function()
    return plugin_err("plugin set-review", "claim_stale",
      "the pane's claim does not name the launch the pane published")
  end)
  assert(#spawned == 1
      and plugin_arguments(spawned[1]):find("--launch-id " .. wire.launch_id, 1, true),
    "the command is asked about the launch the pane published")
  assert(window.action_calls == 0, "a refused flag claims no redraw")
  assert_errors_contain("claim_stale", 1, "the refusal must say why")
end)

local function with_publication_capture(callback)
  local socket = "/tmp/attention-selective-publication.sock"
  local capture = { spawned = {}, queries = 0, scheduled = {}, socket = socket,
    source = {
      socket_path = socket, realm_id = internal.sha256(socket), incarnation_id = hex64("a"),
    },
  }
  capture.options = { call_after = function(delay, fn)
    capture.scheduled[#capture.scheduled + 1] = { delay = delay, callback = fn }
  end }
  function capture.pane(id, extra)
    return merge({ id = id, domain = "selective" }, extra)
  end
  local orig_run = wezterm.run_child_process
  with_overrides({
    { wezterm, "run_child_process", function(argv)
      for _, argument in ipairs(argv) do
        if argument == "tab-source" then
          capture.queries = capture.queries + 1
          if capture.on_query then capture.on_query() end
          if capture.unavailable then return false, "" end
          return true, encode_json({ schema = 1, command = "tab-source", status = "ok",
            complete = true, result = capture.source })
        end
      end
      return orig_run and orig_run(argv) or false, ""
    end },
    { wezterm, "background_child_process", function(argv)
      capture.spawned[#capture.spawned + 1] = argv
      return true
    end },
    { wezterm.mux, "all_windows", wezterm.mux.all_windows },
  }, function()
    local domain_cfg = { unix_domains = { { name = "selective", socket_path = socket } } }
    local instance = load_test_plugin(nil, domain_cfg)
    function capture.poll(w, times)
      for _ = 1, (times or 1) do instance.poll(w, capture.options) end
    end
    callback(instance, capture)
  end)
end

local function publication_exclusions(argv)
  local ids, incarnation = {}, nil
  for index, value in ipairs(argv) do
    if value == "--except-pane" then ids[argv[index + 1]] = true end
    if value == "--incarnation-id" then incarnation = argv[index + 1] end
  end
  return ids, incarnation
end

test("initial publication excludes live server ids across windows, not GUI-local ids", function()
  with_publication_capture(function(_, capture)
    local first, second = {}, {}
    for id = 1, 66 do
      local into = id <= 33 and first or second
      into[#into + 1] = capture.pane(18000 + id, { published = id })
    end
    first[#first + 1] = capture.pane(18067)
    local window = tab_window(first, { window_id = 18000 })
    tab_window(second, { window_id = 18001 })
    capture.on_query = function()
      first[1].published = 101
    end
    capture.poll(window, 2)
    assert(#capture.spawned == 1 and capture.queries == 1)
    local excluded, incarnation = publication_exclusions(capture.spawned[1])
    assert(incarnation == capture.source.incarnation_id)
    assert(excluded["101"] and not excluded["1"], "read live identity after the socket query")
    for id = 2, 66 do assert(excluded[tostring(id)], "missing server id " .. id) end
    assert(not excluded["18067"] and not excluded["18001"], "never use GUI-local ids")
  end)
end)

test("publication exclusions omit duplicate, unreadable and foreign-scope identities", function()
  with_publication_capture(function(_, capture)
    local wire = copy_json(seeded_wire(83) or materialize_v2_fixture(83))
    wire.address = { pane_id = "7", realm_id = capture.source.realm_id,
      incarnation_id = capture.source.incarnation_id }
    local wrong_realm = copy_json(wire)
    local wrong_incarnation = copy_json(wire)
    wrong_realm.address.realm_id = hex64("b")
    wrong_realm.address.pane_id = "8"
    wrong_incarnation.address.incarnation_id = hex64("b")
    wrong_incarnation.address.pane_id = "9"
    local window = tab_window({ capture.pane(18101, { published = 1 }), capture.pane(18102) },
      { window_id = 18010 })
    window_double({ window_id = 18011, tabs = { {
      capture.pane(18103, { published = 1 }), capture.pane(18104, { attention = wire }),
      capture.pane(18105, { attention = wrong_realm }),
      capture.pane(18106, { attention = wrong_incarnation }),
      { id = 18107, published = 10, domain = "other" }, { id = 18108, unresolvable = true },
    }, gone_tab(181) } })
    capture.poll(window, 2)
    local excluded = publication_exclusions(capture.spawned[1])
    assert(excluded["7"])
    for _, id in ipairs({ "1", "8", "9", "10" }) do
      assert(not excluded[id], id .. " is not excludable")
    end
  end)
end)

test("full retries survive pane-count changes and selection resets only after resolution", function()
  with_publication_capture(function(_, capture)
    local entries = { capture.pane(18201, { published = 1 }), capture.pane(18202) }
    local function window()
      return tab_window(entries, { window_id = 18020 })
    end
    local w = window()
    capture.poll(w, 2)
    assert(publication_exclusions(capture.spawned[1])["1"])
    capture.poll(w)
    capture.scheduled[1].callback()
    assert(next(publication_exclusions(capture.spawned[2])) == nil, "retry must publish fully")
    entries[3] = capture.pane(18203)
    capture.poll(window(), 2)
    assert(#capture.spawned == 3 and next(publication_exclusions(capture.spawned[3])) == nil)
    assert(capture.queries == 1, "restabilization must not grant another selective attempt")
    entries[2].published = 2
    entries[3].published = 3
    capture.poll(window())
    for _, timer in ipairs(capture.scheduled) do timer.callback() end
    assert(#capture.spawned == 3, "resolution cancels retries")
    entries[4] = capture.pane(18204)
    capture.poll(window(), 2)
    assert(capture.queries == 2 and publication_exclusions(capture.spawned[4])["3"])
  end)
end)

test("publication remains full when socket identity or the pane inventory is unavailable", function()
  for _, failed in ipairs({ "source", "inventory", "empty" }) do
    with_publication_capture(function(_, capture)
      capture.unavailable = failed == "source"
      local w = tab_window({
        capture.pane(18301, { published = failed ~= "empty" and 1 or nil }), capture.pane(18302),
      }, { window_id = 18030 })
      if failed == "inventory" then
        wezterm.mux.all_windows = function() error("unavailable") end
      end
      capture.poll(w, 2)
      local excluded, incarnation = publication_exclusions(capture.spawned[1])
      assert(next(excluded) == nil and incarnation == nil, failed)
    end)
  end
end)

test("a pane-count change during the socket query cannot start another selective attempt", function()
  with_publication_capture(function(_, capture)
    local entries = { capture.pane(18401, { published = 1 }), capture.pane(18402) }
    local function window()
      return tab_window(entries, { window_id = 18040 })
    end
    capture.on_query = function()
      capture.on_query = nil
      entries[3] = capture.pane(18403)
      capture.poll(window(), 2)
    end
    capture.poll(window(), 2)
    assert(capture.queries == 1, "mark the attempt before the socket query can yield")
    assert(#capture.spawned == 2 and next(publication_exclusions(capture.spawned[1])) == nil)
  end)
end)

local function with_republication(domain, socket, callback, answer)
  local config = { unix_domains = { { name = domain, socket_path = socket } } }
  local capture = { config = config, spawned = {}, scheduled = {} }
  capture.call_after = function(delay, retry)
    capture.scheduled[#capture.scheduled + 1] = { delay = delay, callback = retry }
  end
  function capture.pane(id, extra)
    return merge({ id = id, domain = domain }, extra)
  end
  with_override(wezterm, "background_child_process", function(argv)
    capture.spawned[#capture.spawned + 1] = argv
    return answer == nil or answer(argv)
  end, function()
    local instance = load_test_plugin(nil, config)
    function capture.poll(window, times_or_extra, extra)
      local times = type(times_or_extra) == "number" and times_or_extra or 1
      local opts = merge({ call_after = capture.call_after },
        type(times_or_extra) == "table" and times_or_extra or extra)
      for _ = 1, times do instance.poll(window, opts) end
    end
    callback(instance, capture)
  end)
end

test("unpublished mux pane schedules one realm publish from the integration root", function()
  with_republication("u2-test", "/tmp/attention-u2-test.sock", function(_, capture)
    capture.poll(pane_window(capture.pane(9901)), 2)
    assert(#capture.spawned == 1, "one realm should schedule one background publication")
    assert(capture.spawned[1][1] == "env"
        and capture.spawned[1][2] == "WEZTERM_ATTENTION_DIR=" .. test_dir
        and capture.spawned[1][3] == writer_root .. "/bin/attention",
      "publication must use the integration root's command")
    assert(table.concat(capture.spawned[1], " "):find(
      "hooks publish --socket /tmp/attention-u2-test.sock --quiet", 1, true),
      "publication must use the nested quiet realm command")
    assert(capture.config.set_environment_variables.WEZTERM_ATTENTION_DIR == test_dir,
      "apply_to_config must expose the configured state root")
  end)
end)

test("unpublished mux panes retry on the bounded schedule and stop when resolved", function()
  with_republication("retry-test", "/tmp/attention-retry.sock", function(_, capture)
    local unpublished = pane_window(capture.pane(9911), { window_id = 815 })
    capture.poll(unpublished)
    assert(#capture.spawned == 0, "the first pane count observation must not publish")
    capture.poll(unpublished)
    assert(#capture.spawned == 1 and capture.scheduled[1].delay == 2,
      "the second stable poll must publish and arm the 2-second retry")
    for index, next_delay in ipairs({ 5, 10, 30 }) do
      capture.poll(unpublished)
      capture.scheduled[index].callback()
      assert(#capture.spawned == index + 1 and capture.scheduled[index + 1].delay == next_delay,
        "retry " .. index .. " must schedule " .. next_delay .. " seconds")
    end
    capture.poll(pane_window(capture.pane(9911, { published = 42 }), { window_id = 815 }),
      { now_unix_ns = fixture_now })
    capture.scheduled[4].callback()
    assert(#capture.spawned == 4, "a resolved domain must cancel its stale retry callback")
  end)
end)

test_cases({
  { name = "a pane-count change restarts stabilization without doubling the schedule",
    domain = "stable-test", socket = "/tmp/attention-stable.sock",
    windows = { { { 9921 } }, { { 9921 }, { 9922 } } },
    ops = { { "poll", 1 }, { "poll", 2 }, { "spawned", 0 }, { "poll", 2, 2 }, { "spawned", 1 } } },
  { name = "unequal pane counts in alternating windows start one realm publication",
    domain = "window-stable", socket = "/tmp/attention-window-stable.sock",
    windows = { { { 9923 }, 811 }, { { 9924, 9925 }, 812 } },
    ops = {
      { "poll", 1 }, { "poll", 2 }, { "spawned", 0 },
      { "poll", 1 }, { "poll", 2 }, { "spawned", 1 },
    } },
  { name = "a resolved window cannot cancel another window's unpublished realm",
    domain = "mixed-window", socket = "/tmp/attention-mixed-window.sock",
    windows = { { { 9926 }, 813 }, { { { 9927, 42 } }, 814 } }, poll_now = true,
    ops = { { "poll", 1 }, { "poll", 2 }, { "poll", 1 }, { "spawned", 1 } } },
  { name = "closing an unpublished window cancels its stale publication retry",
    domain = "closed-realm", socket = "/tmp/attention-closed.sock",
    windows = { { { 9930 }, 817 }, { { { 9931, 42 } }, 818 } }, track_live = true,
    ops = {
      { "poll", 1 }, { "poll", 2 }, { "poll", 1 }, { "counts", 1, 1 },
      { "close", 1 }, { "poll", 2 }, { "fire", 1 }, { "counts", 1, 1 },
    } },
  { name = "a failed publish logs once and keeps its retry schedule",
    domain = "failure-test", socket = "/tmp/attention-failure.sock", fail_spawn = true,
    windows = { { { 9931 } } },
    ops = {
      { "poll", 1, 2 }, { "attempt_delay", 1, 1, 2 },
      { "poll", 1 }, { "fire", 1 }, { "attempt_delay", 2, 2, 5 },
    },
    err = { "failed to start mux identity publication", 1 } },
  { name = "a retry needs a new live observation when inventory fails",
    domain = "lost-window", socket = "/tmp/attention-lost-window.sock", inv_err = true,
    windows = { { { 12004 }, 9002 } },
    ops = {
      { "poll", 1, 2 }, { "spawned", 1 }, { "fire_all", 5 }, { "spawned", 1 },
      { "poll", 1, 2 }, { "spawned", 2 }, { "poll", 1 }, { "fire_last" }, { "spawned", 3 },
    } },
}, function(case)
  local attempted = 0
  local answer = case.fail_spawn and function()
    attempted = attempted + 1
    return false
  end or nil
  with_republication(case.domain, case.socket, function(_, capture)
    local built = {}
    for index, spec in ipairs(case.windows) do
      local panes = {}
      for _, item in ipairs(spec[1]) do
        panes[#panes + 1] = type(item) == "table"
          and capture.pane(item[1], { published = item[2] }) or capture.pane(item)
      end
      built[index] = tab_window(panes, spec[2] and { window_id = spec[2] } or nil)
    end
    local live = {}
    for index, win in ipairs(built) do live[index] = win end
    local opts
    if case.poll_now then opts = { now_unix_ns = fixture_now }
    elseif case.track_live then opts = { gui_windows = function() return live end }
    elseif case.inv_err then opts = { gui_windows = function() error("inventory unavailable") end }
    end
    for _, op in ipairs(case.ops) do
      if op[1] == "poll" then capture.poll(built[op[2]], op[3] or 1, opts)
      elseif op[1] == "close" then live = { built[2] }
      elseif op[1] == "fire" then capture.scheduled[op[2]].callback()
      elseif op[1] == "fire_last" then capture.scheduled[#capture.scheduled].callback()
      elseif op[1] == "fire_all" then
        for i = 1, op[2] do if capture.scheduled[i] then capture.scheduled[i].callback() end end
      elseif op[1] == "spawned" then assert(#capture.spawned == op[2])
      elseif op[1] == "counts" then
        assert(#capture.spawned == op[2] and #capture.scheduled == op[3])
      elseif op[1] == "attempt_delay" then
        assert(attempted == op[2] and capture.scheduled[op[3]].delay == op[4])
      end
    end
    if case.err then assert_errors_contain(case.err[1], case.err[2]) end
  end, answer)
end)

test_cases({
  { name = "a window leaving a realm cancels its stale publication retry",
    domain = "departed-realm", socket = "/tmp/attention-departed.sock", window_id = 816,
    waiting = 9928, followup = { id = 9929, domain = "local" }, spawned = 1, scheduled = 1 },
  { name = "a domain seen through one readable tab is not a domain reported as published",
    domain = "partial-realm", socket = "/tmp/attention-partial.sock", window_id = 8160,
    waiting = 9940, resolved = 9941, followup = "gone", spawned = 2 },
  { name = "an unreadable identity leaves a domain's publication unconcluded",
    domain = "invalid-realm", socket = "/tmp/attention-invalid.sock", window_id = 8170,
    waiting = 9950, resolved = 9951, followup = { id = 9952, attention = "{ not json" },
    spawned = 2, drain = true },
  { name = "a domain nobody could see this tick keeps its retry",
    domain = "quiet-realm", socket = "/tmp/attention-quiet.sock", window_id = 8180,
    waiting = 9960, followup = "gone", spawned = 2 },
}, function(case)
  with_republication(case.domain, case.socket, function(_, capture)
    local resolved = case.resolved
      and mux_tab(2, { capture.pane(case.resolved, { published = case.resolved }) }) or nil
    local function tabs_for(first_tab)
      return resolved and { first_tab, resolved } or { first_tab }
    end
    local initial_tabs = tabs_for(mux_tab(1, { capture.pane(case.waiting) }))
    capture.poll(window_double({ window_id = case.window_id, tabs = initial_tabs }), 2)
    assert(#capture.spawned == 1 and #capture.scheduled == 1)
    local next_tab = case.followup == "gone" and gone_tab(1)
      or mux_tab(1, {
        case.followup.domain and case.followup or capture.pane(case.followup.id, case.followup),
      })
    capture.poll(window_double({ window_id = case.window_id, tabs = tabs_for(next_tab) }))
    capture.scheduled[1].callback()
    assert(#capture.spawned == case.spawned)
    if case.scheduled then assert(#capture.scheduled == case.scheduled) end
    if case.drain then drain_errors() end
  end)
end)

test("get_attention_view returns cached provider facts without exposing the cache table", function()
  run_shell("rm -rf " .. shell_quote(test_dir .. "/v2"))
  materialize_state_case()
  local reloaded = load_test_plugin()
  local entry = v2_pane(9941)
  poll_v2(entry, nil, reloaded)
  local view = assert(pane_view(entry, reloaded), "cached view must be available")
  local binding = SAMPLES.binding
  assert(view.provider == "claude" and view.binding_id == binding.binding_id,
    "the full view must retain provider and binding identity")
  assert(view.provider_session_id == binding.provider_session_id
      and view.transcript_path == binding.transcript_path,
    "the view must name the binding's provider session and its session file")
  assert(binding.config_dir and view.config_dir == binding.config_dir,
    "the view must name the profile folder the binding's agent ran under")
  assert(view.binding_phase == "ended" and view.type == "notify"
      and view.subagents == 0 and view.subagents_uncertain == false and view.review == true
      and view.reader_confidence == "confirmed",
    "the accessor must return the cached full-pane facts")
  view.provider = "mutated"
  assert(pane_view(entry, reloaded).provider == "claude",
    "the accessor must return a copy, not the cache table")
end)

local function bind_lifecycle_snapshot(snapshot, wire, provider)
  snapshot.address = wire.address
  snapshot.launch_id = wire.launch_id
  snapshot.binding_id = SAMPLES.binding.binding_id
  if provider ~= nil then snapshot.provider = provider end
  return snapshot
end

local function make_lifecycle_snapshot(fixture, wire, count, opts)
  opts = opts or {}
  local snapshot = bind_lifecycle_snapshot(copy_json(fixture.by_id.tool_preflight), wire,
    opts.provider or "claude")
  snapshot.kind = opts.kind or snapshot.kind
  -- Populate both pools: harness encode_json turns empty Lua tables into {},
  -- which is invalid for an observation array.
  snapshot.pools.requests.observations = {}
  snapshot.pools.general.observations = {}
  local base = opts.first_id or 0
  for member = 1, count do
    for p_idx, pool in ipairs({ "requests", "general" }) do
      local item = copy_json(fixture.by_id.tool_preflight.pools.general.observations[1])
      local num = base > 0 and (base + p_idx) or (member + (pool == "requests" and 1000 or 2000))
      item.observation_id = string.format("00000000-0000-4000-8000-%012d", num)
      item.observed_mono_ns = string.format("%020d", base > 0 and num or member)
      item.correlation = { tool_call_id = (opts.prefix or "") .. pool .. member }
      if opts.actor then item.actor = opts.actor end
      if pool == "requests" then
        item.tool_name = "AskUserQuestion"
        item.tool_class = "question"
        item.question_mode = "blocking"
      end
      snapshot.pools[pool].observations[member] = item
    end
  end
  return snapshot
end

local function with_parse_count(callback)
  local parses = 0
  with_override(wezterm, "json_parse", function(content)
    parses = parses + 1
    return decode_json(content)
  end, function()
    callback(function() return parses end, function() parses = 0 end)
  end)
end

test("lifecycle facts reach the cached reader without changing the badge", function()
  materialize_state_case()
  local fixture = read_lifecycle_fixture()
  local snapshot = bind_lifecycle_snapshot(fixture.by_id.tool_preflight, SAMPLES.claim,
    SAMPLES.binding.provider)
  snapshot.pools.requests.observations = fixture.by_id.approval_requested.pools.requests.observations
  local binding_dir = fixture_binding_dir(snapshot, snapshot.binding_id)
  write_json_path(binding_dir .. "/lifecycle.json", snapshot)
  local reloaded = load_test_plugin()
  local entry = v2_pane(9961)
  local window = poll_v2(entry, nil, reloaded)
  local view = assert(pane_view(entry, reloaded))
  assert(view.type == "notify" and view.lifecycle.availability == "available"
    and #view.lifecycle.observations == 2)
  local fields = {}
  for field in pairs(view.lifecycle) do fields[#fields + 1] = field end
  table.sort(fields)
  local expected_fields = "availability,diagnostics,observations,requests,retention_floors,snapshot_id"
  assert(table.concat(fields, ",") == expected_fields,
    "the lifecycle facet holds these fields and no others, got " .. table.concat(fields, ","))
  -- Downstream configs (e.g. prompt-cache countdown) read these fields assuming
  -- absence means idle, so pin them here to catch silent renames.
  assert(view.provider == SAMPLES.binding.provider and view.binding_id == snapshot.binding_id
    and view.activity_type == "notify")
  for _, item in ipairs(view.lifecycle.observations) do
    assert(type(item.kind) == "string" and item.kind ~= "",
      "observation kind must stay a string (prompt-cache countdown and idle compactor branch on it)")
    assert(item.actor.kind == "lead" or item.actor.kind == "child")
    assert(type(item.written_at_unix_ns) == "string" and item.written_at_unix_ns:match("^%d+$"),
      "written_at_unix_ns must stay a decimal string: nanoseconds do not fit a Lua number")
  end
  view.lifecycle.observations[1].actor.kind = "mutated"
  assert(pane_view(entry, reloaded).lifecycle.observations[1].actor.kind == "lead")
  write_sample(binding_dir .. "/ack.json", "acknowledgement",
    { activity_event_id = SAMPLES.activity.event_id })
  -- Reopen the ended fixture session so its children count before stopping them.
  os.remove(binding_dir .. "/end.json")
  poll_win(window, nil, reloaded)
  assert(pane_view(entry, reloaded).subagents == 2, "precondition: the set's children count")
  local stopped = copy_json(SAMPLES.child_presence_set)
  stopped.live = {}
  write_child_set(binding_dir .. "/children.json", stopped)
  assert_poll_denied(binding_dir .. "/lifecycle.json", window,
    fixture_poll_options({ now_unix_ns = "00000000000000000000" }), reloaded)
  local cached = assert(pane_view(entry, reloaded))
  assert(cached.lifecycle.availability == "cached" and #cached.lifecycle.observations == 2)
  assert(cached.activity_type == nil and cached.subagents == 0,
    "cached facts cannot undo fresh ack or child stop")
  assert(has_diagnostic(cached.lifecycle.diagnostics, "clock_skew"),
    "cached facts retain written UTC and report negative age")
  write_sample(binding_dir .. "/ack.json", "acknowledgement")
  write_file(binding_dir .. "/lifecycle.json", '{"schema":4}')
  poll_win(window, nil, reloaded)
  local future = assert(pane_view(entry, reloaded))
  assert(future.type == "notify" and future.lifecycle.availability == "unsupported")
  assert(#future.lifecycle.observations == 0,
    "successful future read must not recover cached facts")
  write_json_path(binding_dir .. "/lifecycle.json", snapshot)
  poll_win(window, nil, reloaded)
  assert(#pane_view(entry, reloaded).lifecycle.observations == 2)
  local next_id = hex64("e")
  local launch_dir = assert(binding_dir:match("^(.*)/bindings/[^/]+$"))
  write_sample(launch_dir .. "/bindings/" .. next_id .. "/binding.json", "binding",
    { binding_id = next_id })
  write_sample(launch_dir .. "/current-binding.json", "current_binding", { binding_id = next_id })
  assert_poll_denied(launch_dir .. "/bindings/" .. next_id .. "/lifecycle.json", window, nil,
    reloaded)
  local replaced = assert(pane_view(entry, reloaded))
  assert(replaced.binding_id == next_id and replaced.lifecycle.availability == "unavailable")
  assert(#replaced.lifecycle.observations == 0, "new binding cannot recover old binding facts")
  os.remove(binding_dir .. "/lifecycle.json")
end)

local follow_up_module = dofile(repo_root .. "/examples/follow-up.lua")

local function follow_up_view(extra)
  return merge({
    address = { realm_id = hex64("a"), incarnation_id = hex64("b"), pane_id = "42" },
    launch_id = "00000000-0000-4000-8000-000000000001", binding_id = hex64("c"),
    binding_phase = "active", binding_health = "valid", reader_confidence = "confirmed",
    pane_presence = "present",
    lifecycle = {
      availability = "available", retention_floors = {},
      observations = {
        { observation_id = "publication-1", observed_mono_ns = "00000000000000000300" },
      },
      requests = { {
        kind = "question", question_mode = "nonblocking",
        publication_observation_ids = { "publication-1" }, answer_observation_ids = {},
      } },
    },
  }, extra)
end

test("question publication, tool return, and badge dismissal stay independent", function()
  local wire = materialize_v2_fixture(9971)
  local directory = fixture_binding_dir(wire)
  write_sample(directory .. "/binding.json", "binding",
    { address = wire.address, provider = "codex" })
  os.remove(directory .. "/end.json")
  local children = copy_json(SAMPLES.child_presence_set)
  children.address = wire.address
  children.provider = "codex"
  write_child_set(directory .. "/children.json", children)
  local fixture = read_lifecycle_fixture()
  local snapshot = bind_lifecycle_snapshot(fixture.by_id["nonblocking-tool_result"], wire)
  snapshot.pools.general = fixture.by_id.prompt_submitted.pools.general
  local post = snapshot.pools.requests.observations[1]
  post.correlation = { tool_call_id = "question-q1", turn_id = "turn-1" }
  local reloaded = load_test_plugin()
  local entry = v2_pane(9971, wire)
  local window = pane_window(entry)
  local function read(focused)
    write_json_path(directory .. "/lifecycle.json", snapshot)
    local target = focused and pane_window(entry, true) or window
    with_plugin_command(acknowledging_answer, function() poll_win(target, nil, reloaded) end)
    return assert(pane_view(entry, reloaded))
  end
  local view = read(false)
  local cb = follow_up_module.for_windows()
  local scope = { address = view.address, launch_id = view.launch_id,
    target = { kind = "binding", binding_id = view.binding_id } }
  cb.on_view_change({ kind = "initial", window_id = 90001, scope = scope, view = view })
  assert(cb.appearance(90001, scope) == "follow_up")
  cb.dismiss(90001, scope)
  assert(cb.appearance(90001, scope) == "base", "local dismissal needs no provider callback")
  cb.on_view_change({ kind = "scope_lost", window_id = 90001, previous_scope = scope })
  assert(cb.appearance(90001, scope) == "unknown")
  local consumer = follow_up_module.new()
  local other_consumer = follow_up_module.new()
  assert(consumer.appearance(view) == "follow_up"
    and other_consumer.appearance(view) == "follow_up")
  consumer.dismiss()
  assert(consumer.appearance(pane_view(entry, reloaded)) == "base")
  assert(other_consumer.appearance(pane_view(entry, reloaded)) == "follow_up")
  local req = view.lifecycle.requests[1]
  assert(req.question_mode == "nonblocking" and #req.request_observation_ids == 0
    and req.publication_observation_ids[1] == post.observation_id
    and #req.relations == 0 and #req.result_observation_ids == 0)
  local pre = fixture.by_id["nonblocking-tool_preflight"].pools.requests.observations[1]
  pre.correlation = post.correlation
  pre.observed_mono_ns = "00000000000000000600"
  snapshot.pools.requests.observations[2] = pre
  view = read(false)
  assert(#view.lifecycle.requests == 1 and #view.lifecycle.requests[1].request_observation_ids == 1)
  assert(view.lifecycle.requests[1].publication_observation_ids[1] == post.observation_id,
    "late Pre cannot mint a publication")
  local dismissed = read(true)
  assert(consumer.appearance(dismissed) == "base",
    "badge focus and a late Pre cannot undo consumer dismissal")
  assert(dismissed.lifecycle.badge_acknowledgement.activity_event_id == SAMPLES.activity.event_id)
  assert(dismissed.lifecycle.badge_acknowledgement.written_at_unix_ns == "00000000020000000000",
    "the view gives the acknowledgement's write time")
  assert(#dismissed.lifecycle.requests[1].publication_observation_ids == 1,
    "focus is not an answer")
  assert(dismissed.address.pane_id == "9971" and dismissed.launch_id == wire.launch_id
    and dismissed.binding_health == "valid")
  dismissed.lifecycle.requests[1].publication_observation_ids[1] = "mutated"
  dismissed.address.pane_id = "changed"
  local again = pane_view(entry, reloaded)
  assert(again.address.pane_id == "9971"
    and again.lifecycle.requests[1].publication_observation_ids[1] == post.observation_id)
  post.tool_name = "request_user_input"
  post.question_mode = "blocking"
  pre.tool_name = "request_user_input"
  pre.question_mode = "blocking"
  view = read(false)
  assert(#view.lifecycle.requests[1].publication_observation_ids == 0)
  assert(view.lifecycle.requests[1].relations[1].kind == "tool_result_observed",
    "blocking return is separate from async publication")
  post.correlation = nil
  assert(#read(false).lifecycle.requests == 2, "ID-less return cannot join by name")
  pre.correlation = { tool_call_id = post.observation_id }
  assert(#read(false).lifecycle.requests == 2, "local observation UUID is not a native tool ID")
  post.correlation = pre.correlation
  post.actor = { kind = "child", agent_id = "child-a", agent_key = internal.sha256("child-a") }
  pre.actor = { kind = "child", agent_id = "child-b", agent_key = internal.sha256("child-b") }
  view = read(false)
  assert(view.lifecycle.availability == "available" and #view.lifecycle.observations == 1
    and #view.lifecycle.requests == 0 and #view.lifecycle.diagnostics == 0,
    "children's observations in lifecycle.json are left out, and the file still reads")
  local siblings = copy_json(snapshot)
  siblings.kind = "child_lifecycle_snapshot"
  siblings.pools.general.observations[1].actor = pre.actor
  write_json_path(directory .. "/children-lifecycle.json", siblings)
  view = read(false)
  assert(#view.lifecycle.requests == 2 and #view.lifecycle.requests[1].relations == 0
    and #view.lifecycle.requests[2].relations == 0,
    "sibling children cannot correlate equal native tool IDs")
  assert(view._records == nil and view.cache_key == nil and view.next_wakeup_unix_ns == nil)
end)

test("an answered question, or one a later prompt followed, needs no follow-up", function()
  local waiting = follow_up_view()
  assert(follow_up_module.new().appearance(waiting) == "follow_up")
  local answered = follow_up_view()
  answered.lifecycle.requests[1].answer_observation_ids = { "answer-1" }
  assert(follow_up_module.new().appearance(answered) == "base", "an answer settles the question")
  local followed = follow_up_view()
  followed.lifecycle.latest_prompt = {
    observation_id = "prompt-1", observed_mono_ns = "00000000000000000400",
  }
  assert(follow_up_module.new().appearance(followed) == "base",
    "a later prompt moved on from the question")
  local earlier = follow_up_view()
  earlier.lifecycle.latest_prompt = {
    observation_id = "prompt-1", observed_mono_ns = "00000000000000000200",
  }
  assert(follow_up_module.new().appearance(earlier) == "follow_up",
    "a prompt before the question does not answer it")
  local consumer = follow_up_module.new()
  assert(consumer.appearance(waiting) == "follow_up")
  assert(consumer.appearance(answered) == "base", "an answered question is still present, not lost")
  waiting.lifecycle.requests[1].publication_observation_ids = {}
  assert(consumer.appearance(waiting) == "unknown",
    "a question that vanished is still evidence lost")
end)

test("consumer dismissal is scoped to displayed publications and never implies an answer", function()
  local view = follow_up_view({ activity_type = "thinking" })
  view.lifecycle.observations = {}
  local first = follow_up_module.new()
  local second = follow_up_module.new()
  assert(first.appearance(view) == "follow_up" and second.appearance(view) == "follow_up")
  view.lifecycle.requests[1].publication_observation_ids[2] = "publication-2"
  first.dismiss() -- rendered before publication-2 arrived
  assert(first.appearance(view) == "follow_up", "unseen Q2 must not be dismissed with Q1")
  first.dismiss()
  view.activity_type = "stop"
  view.lifecycle.badge_acknowledgement = { activity_event_id = "badge-1" }
  view.lifecycle.snapshot_id = "unrelated-snapshot-rewrite"
  assert(first.appearance(view) == "base" and second.appearance(view) == "follow_up")
  assert(view.lifecycle.requests[1].publication_observation_ids[1] == "publication-1")
  view.lifecycle.requests[1].publication_observation_ids = { "publication-2" }
  view.lifecycle.retention_floors.lead_requests = "00000000000000000100"
  assert(first.appearance(view) == "unknown", "eviction is not resolution")
  view.lifecycle.availability = "cached"
  assert(first.appearance(view) == "unknown")
  view.binding_phase = "ended"
  assert(first.appearance(view) == "unknown", "ended binding loses its tint")
  view.binding_phase = "active"
  view.binding_id = hex64("d")
  view.lifecycle.availability = "available"
  view.lifecycle.retention_floors = {}
  assert(first.appearance(view) == "follow_up", "new binding does not inherit dismissal")
  local fresh = follow_up_module.new()
  view.lifecycle.requests = {}
  view.lifecycle.retention_floors = { child_requests = "00000000000000000100" }
  assert(fresh.appearance(view) == "base", "a floor in the children's file hides no publication")
  view.lifecycle.retention_floors.lead_requests = "00000000000000000100"
  assert(fresh.appearance(view) == "unknown", "a floor in the lead's file may hide one")
end)

test("twenty full lifecycle panes keep polling and getter work bounded", function()
  local fixture = read_lifecycle_fixture()
  local entries = {}
  local paths = {}
  for index = 1, 20 do
    local id = 11000 + index
    local wire = materialize_v2_fixture(id)
    entries[#entries + 1] = v2_pane(id, wire)
    for _, entry in ipairs(protocol_fixture.state_case.files) do
      paths[#paths + 1] = test_dir .. "/"
        .. entry.path:gsub("/panes/42/", "/panes/" .. id .. "/", 1)
    end
    write_json_path(fixture_binding_dir(wire) .. "/lifecycle.json",
      make_lifecycle_snapshot(fixture, wire, 64))
  end
  local instance = load_test_plugin()
  local window = tab_window(entries)
  local old_open = io.open
  local reads = 0
  local child_reads = 0
  local writes = 0
  local globs = 0
  local child_lc_reads = 0
  local started = os.clock()
  with_overrides({
    { io, "open", function(path, mode)
      if mode and mode:find("w", 1, true) then writes = writes + 1 end
      if path:match("/lifecycle%.json$") then reads = reads + 1 end
      if path:match("/children%-lifecycle%.json$") then child_lc_reads = child_lc_reads + 1 end
      if path:match("/children%.json$") then child_reads = child_reads + 1 end
      return old_open(path, mode)
    end },
    { io, "popen", function() error("lifecycle polling/getter cannot launch a subprocess") end },
  }, function()
    for _ = 1, 2 do
      poll_win(window, {
        glob = function(pattern)
          globs = globs + 1
          local directory = assert(pattern:match("^(.*)/%*%.json$"))
          assert(directory:match("/reviews$"),
            "children come from one file, never a directory walk")
          local matches = {}
          for _, path in ipairs(paths) do
            if dirname(path) == directory then matches[#matches + 1] = path end
          end
          return matches
        end,
      }, instance)
    end
    local before_getters = reads
    for _, entry in ipairs(entries) do
      local view = assert(pane_view(entry, instance))
      assert(view.lifecycle.availability == "available" and #view.lifecycle.observations == 128)
    end
    assert(reads == before_getters, "getters cannot read files")
  end)
  local cpu_ms = (os.clock() - started) * 1000
  assert(reads == 40 and globs == 40 and writes == 0,
    "exactly one sidecar read per pane/poll and no writes")
  assert(child_reads == 40, "exactly one child set read per pane and poll, got " .. child_reads)
  assert(child_lc_reads == 40,
    "exactly one children's lifecycle read per pane and poll, got " .. child_lc_reads)
  io.write(string.format(
    "lifecycle workload: 20 panes, 2 polls, 128 observations each; CPU %.2f ms; 40 snapshot reads; 0 writes\n",
    cpu_ms))
end)

test("an unchanged record is not parsed again, and a changed one is", function()
  local wire = materialize_v2_fixture(11101)
  local snapshot = make_lifecycle_snapshot(read_lifecycle_fixture(), wire, 2)
  local binding_dir = fixture_binding_dir(wire)
  write_json_path(binding_dir .. "/lifecycle.json", snapshot)
  local instance = load_test_plugin({ renderer = "manual" })
  local pane = v2_pane(11101, wire)
  local window = pane_window(pane)
  with_parse_count(function(parses, reset)
    poll_win(window, nil, instance)
    local first = assert(pane_view(pane, instance))
    assert(first.lifecycle.availability == "available" and #first.lifecycle.observations == 4,
      "precondition: the snapshot is valid")
    reset()
    poll_win(window, nil, instance)
    assert(parses() == 0, "an unchanged tree was parsed again: " .. parses() .. " parses")
    local second = assert(pane_view(pane, instance))
    assert(#second.lifecycle.observations == #first.lifecycle.observations
      and second.lifecycle.availability == "available",
      "the reused lifecycle must be the same facts")

    snapshot.pools.general.observations[2] = nil
    write_json_path(binding_dir .. "/lifecycle.json", snapshot)
    poll_win(window, nil, instance)
    assert(parses() > 0, "a changed lifecycle.json must be parsed")
    assert(#assert(pane_view(pane, instance)).lifecycle.observations
        < #first.lifecycle.observations,
      "the changed snapshot's facts must replace the old ones")
  end)
end)

test("the children's lifecycle evidence reaches the view unless lifecycle.json cannot be used", function()
  local fixture = read_lifecycle_fixture()
  local wire = materialize_v2_fixture(11102)
  local lead = make_lifecycle_snapshot(fixture, wire, 1,
    { kind = "lifecycle_snapshot", actor = { kind = "lead" }, first_id = 100, prefix = "lead" })
  local child = { kind = "child", agent_id = "child-a", agent_key = internal.sha256("child-a") }
  local children = make_lifecycle_snapshot(fixture, wire, 1,
    { kind = "child_lifecycle_snapshot", actor = child, first_id = 200, prefix = "child" })
  local binding_dir = fixture_binding_dir(wire)
  write_json_path(binding_dir .. "/lifecycle.json", lead)
  write_json_path(binding_dir .. "/children-lifecycle.json", children)
  local instance = load_test_plugin({ renderer = "manual" })
  local pane = v2_pane(11102, wire)
  local window = pane_window(pane)
  with_parse_count(function(parses, reset)
    poll_win(window, nil, instance)
    local first = assert(pane_view(pane, instance))
    assert(first.lifecycle.availability == "available" and #first.lifecycle.observations == 4,
      "precondition: both snapshots are valid")
    reset()
    poll_win(window, nil, instance)
    assert(parses() == 0, "two unchanged snapshots were parsed again: " .. parses() .. " parses")
    local item = copy_json(children.pools.general.observations[1])
    item.observation_id = "00000000-0000-4000-8000-000000000299"
    item.observed_mono_ns = string.format("%020d", 299)
    item.correlation = { tool_call_id = "later" }
    children.pools.general.observations[2] = item
    write_json_path(binding_dir .. "/children-lifecycle.json", children)
    poll_win(window, nil, instance)
    local second = assert(pane_view(pane, instance))
    assert(#second.lifecycle.observations == 5, "the children's new observation is missing")
    assert(second.lifecycle.observations[5].observation_id == item.observation_id
      and second.lifecycle.observations[5].pool == "child_general")
    -- Unreadable files reuse their last cached copy without hiding the sibling file.
    local function unreadable_poll(path)
      os.execute("chmod 000 " .. shell_quote(path))
      local ok_poll, poll_failure = pcall(poll_win, window, nil, instance)
      os.execute("chmod 644 " .. shell_quote(path))
      assert(ok_poll, poll_failure)
      return assert(pane_view(pane, instance)).lifecycle
    end
    local lead_cached = unreadable_poll(binding_dir .. "/lifecycle.json")
    assert(lead_cached.availability == "cached" and #lead_cached.observations == 5,
      "an unreadable lead's file hid the children's evidence")
    local children_cached = unreadable_poll(binding_dir .. "/children-lifecycle.json")
    assert(children_cached.availability == "available" and #children_cached.observations == 5
      and #children_cached.diagnostics == 1, "an unreadable children's file lost its last copy")
    -- lifecycle.json gates the facet: corrupt or future schema hides children's evidence too.
    local function lead_poll(write)
      write(binding_dir .. "/lifecycle.json")
      poll_win(window, nil, instance)
      return assert(pane_view(pane, instance)).lifecycle
    end
    local corrupt = lead_poll(function(path) write_file(path, "{not json") end)
    assert(corrupt.availability == "invalid" and #corrupt.observations == 0
      and #corrupt.diagnostics == 1,
      "children's evidence was shown beside a corrupt lifecycle.json")
    local newer = copy_json(lead)
    newer.schema = newer.schema + 1
    local future = lead_poll(function(path) write_json_path(path, newer) end)
    assert(future.availability == "unsupported" and #future.observations == 0
      and #future.diagnostics == 1, "children's evidence was shown beside a newer lifecycle.json")
  end)
end)

test("a stray children's lifecycle file beside a provider without sub-agents is not read", function()
  local wire = materialize_v2_fixture(11177)
  local binding_dir = fixture_binding_dir(wire)
  write_sample(binding_dir .. "/binding.json", "binding",
    { address = wire.address, provider = "pi" })
  write_file(binding_dir .. "/children-lifecycle.json", "{not json")
  local instance = load_test_plugin({ renderer = "manual" })
  local pane = v2_pane(11177, wire)
  poll_v2(pane, nil, instance)
  local lifecycle = assert(pane_view(pane, instance)).lifecycle
  assert(lifecycle.availability == "absent" and #lifecycle.diagnostics == 0,
    "a stray children's lifecycle file was read for a provider without sub-agents")
end)

test("consumer manifest classification agrees with Rust and rejects incompatible metadata", function()
  local api = load_protocol()
  for _, row in ipairs({
    { "claude", "AskUserQuestion", "question", "blocking" },
    { "codex", "request_user_input", "question", "blocking" },
    { "codex", "request_user_input_async", "question", "nonblocking" },
    { "codex", "request_permissions", "permission" },
    { "agy", "ask_question", "question", "blocking" },
    { "pi", "AskUserQuestion", "generic" },
    { "unknown", "request_permissions", "generic" },
    { "codex", "request_user_input_async_extra", "generic" },
  }) do
    local class, mode = api.classify_lifecycle_tool(row[1], row[2])
    assert(class == row[3] and mode == row[4])
  end
  local raw = assert(read_path(repo_root .. "/protocol/v2.json"))
  local incompatible = test_dir .. "/consumer-manifest.json"
  local function assert_rejected(value)
    write_json_path(incompatible, value)
    local bad = load_protocol(incompatible)
    assert(bad.protocol == nil and bad.protocol_load_error)
  end
  assert_rejected(decode_json(raw:gsub('"manifest_schema": 2', '"manifest_schema": 1', 1)))
  local invalid = decode_json(raw)
  invalid.tool_classification.codex.request_permissions.question_mode = "blocking"
  assert_rejected(invalid)
  invalid = decode_json(raw)
  invalid.limits.safe_label_max_bytes = nil
  assert_rejected(invalid)
end)

test("lifecycle snapshot grammar agrees with the shared fixture", function()
  local api = load_protocol()
  local fixture = fixtures.lifecycle_cases(
    assert(api.decode_json(assert(read_path(
      repo_root .. "/tests/fixtures/lifecycle/observations.json")))))
  for _, case in ipairs(fixture.cases) do
    local parsed, problem = api.parse_v2_record(case.value, case.value.kind)
    assert((parsed and "valid" or problem.code) == case.expected, case.id)
  end
  for _, case in ipairs(fixture.raw_cases) do
    local parsed, problem = api.parse_v2_record_json(case.raw, "lifecycle_snapshot")
    assert((parsed and "valid" or problem.code) == case.expected, case.id)
  end
  local original_open = io.open
  with_override(io, "open", function(path, mode)
    if path ~= "/synthetic/lifecycle.json" then return original_open(path, mode) end
    return {
      read = function(_, count)
        assert(count == 262145, "lifecycle read must stop at bound plus one byte")
        return string.rep(" ", count)
      end,
      close = function() return true end,
    }
  end, function()
    for _, kind in ipairs({ "lifecycle_snapshot", "child_lifecycle_snapshot" }) do
      local ok, result, problem, status = pcall(api.read_record_file, "/synthetic/lifecycle.json",
        kind)
      assert(ok and not result and problem.code == "record_invalid" and status == "invalid", kind)
    end
  end)
  assert(not api.parse_v2_record_json(
    string.rep("[", 9) .. string.rep("]", 9), "lifecycle_snapshot"),
    "deep lifecycle containers must reject")
end)

test("GUI callback has per-window baselines and detached lifecycle updates", function()
  local wire = materialize_v2_fixture(13001, hex64("c"))
  local dir = fixture_binding_dir(wire)
  local snapshot = bind_lifecycle_snapshot(read_lifecycle_fixture().by_id.tool_preflight, wire,
    SAMPLES.binding.provider)
  local function write_snapshot()
    local json = encode_json(snapshot):gsub('"observations":{}', '"observations":[]')
    write_file(dir .. "/lifecycle.json", json)
  end
  write_snapshot()
  local messages = {}
  local options = fixture_poll_options()
  local instance = nil
  local w1 = pane_window({ id = 13011, domain = "mux", attention = wire }, { window_id = 13011 })
  local w2 = pane_window({ id = 13012, domain = "mux", attention = wire }, { window_id = 13012 })
  instance = load_test_plugin({
    settled_title_fallback = false,
    on_view_change = function(message)
      messages[#messages + 1] = copy_json(message)
      if message.view then
        message.view.provider = "mutated"
        message.scope.address.pane_id = "mutated"
      end
      instance.poll(w1, options)
    end,
  })
  instance.apply_to_config({},
    { on_view_change = function() error("replacement must be ignored") end })
  instance.poll(w1, options)
  instance.poll(w2, options)
  assert(#messages == 2 and messages[1].kind == "initial" and messages[2].kind == "initial")
  assert(messages[1].window_id == 13011 and messages[2].window_id == 13012)
  instance.poll(w1, options)
  assert(#messages == 2, "unchanged views do not replay")
  snapshot.snapshot_id = "00000000-0000-4000-8000-000000000909"
  snapshot.pools.general.retention_floor_mono_ns = "00000000000000000001"
  write_snapshot()
  instance.poll(w1, options)
  instance.poll(w2, options)
  assert(#messages == 4 and messages[3].kind == "updated" and messages[4].kind == "updated",
    "messages=" .. #messages .. " last=" .. messages[#messages].kind)
  assert(messages[3].view.provider ~= "mutated" and messages[4].scope.address.pane_id == "13001")
  assert_poll_denied(dir .. "/lifecycle.json", w1, options, instance)
  assert(messages[#messages].kind == "updated"
    and messages[#messages].view.lifecycle.availability == "cached")
  assert(messages[#messages].view.lifecycle.diagnostics[1].code == "probe_unavailable")
  instance.poll(w1, options)
  assert(messages[#messages].view.lifecycle.availability == "available")
  local count = #messages
  options.gui_windows = { w2 }
  mux_windows_by_id[13011] = nil
  instance.poll(w2, options)
  assert(#messages == count + 1 and messages[#messages].kind == "scope_lost"
    and messages[#messages].window_id == 13011)
  instance.poll(w2, options)
  assert(#messages == count + 1, "closing one window cannot reset another")
  load_test_plugin({
    on_view_change = function(message) assert(message.kind == "initial") end,
  }).poll(w2, options)
  assert(#drain_errors() == 0, "lifecycle read diagnostics belong to the lifecycle facet")
end)

test("a workspace switch hides a window without losing its views or its tab order", function()
  local wire = materialize_v2_fixture(13041, hex64("f"))
  local instance, messages = load_observing_plugin({ renderer = "manual" })
  local shown = pane_window({ id = 13041, domain = "mux", attention = wire }, { window_id = 13041 })
  local other = pane_window(13043, { window_id = 13042 })
  local options = fixture_poll_options({ gui_windows = { shown } })
  instance.poll(shown, options)
  assert(#messages == 1 and messages[1].kind == "initial")

  -- On workspace switch WezTerm reuses the GUI window for the new workspace's mux window:
  -- the hidden window leaves gui_windows() while remaining in mux.all_windows().
  options.gui_windows = { other }
  instance.poll(other, options)
  for _, message in ipairs(messages) do
    assert(message.kind ~= "scope_lost", "a hidden window's views were reported lost")
  end
  options.gui_windows = { shown }
  instance.poll(shown, options)
  assert(#messages == 1, "switching back must not replay the unchanged view as initial")

  mux_windows_by_id[13041] = nil
  options.gui_windows = { other }
  instance.poll(other, options)
  assert(messages[#messages].kind == "scope_lost" and messages[#messages].window_id == 13041,
    "a window gone from the mux is a scope that was lost")

  publish_window(13044, 13045, 13046)
  window_double({ window_id = 13044, tabs = {} })
  attention.poll(other, { gui_windows = { other } })
  assert(path_exists(tab_order_path(13044)), "a hidden window keeps its tab order")
  mux_windows_by_id[13044] = nil
  attention.poll(other, { gui_windows = { other } })
  assert(not path_exists(tab_order_path(13044)), "a closed window's tab order is withdrawn")
end)

test("GUI callback preserves binding targets through unavailable reads and replacements", function()
  local wire = materialize_v2_fixture(13002, hex64("d"))
  local launch = fixture_pane_dir(wire.address) .. "/launches/" .. wire.launch_id
  local binding_dir = launch .. "/bindings/" .. SAMPLES.binding.binding_id
  os.remove(binding_dir .. "/end.json")
  local instance, messages = load_observing_plugin()
  local window = pane_window({ id = 13020, domain = "mux", attention = wire },
    { window_id = 13020 })
  poll_win(window, nil, instance)
  assert_poll_denied(launch .. "/current-binding.json", window, nil, instance)
  assert(messages[#messages].kind == "updated"
    and messages[#messages].scope.target.binding_id == SAMPLES.binding.binding_id)
  poll_win(window, nil, instance)
  assert(messages[#messages].kind == "updated")

  local next_id = hex64("b")
  local count = #messages
  write_sample(launch .. "/current-binding.json", "current_binding",
    { address = wire.address, binding_id = next_id })
  poll_win(window, nil, instance)
  assert(#messages == count + 2 and messages[count + 1].kind == "scope_lost"
    and messages[count + 2].kind == "initial")
  local missing = messages[count + 2]
  assert(missing.scope.target.binding_id == next_id and missing.view.provider == nil
    and missing.view.provider_session_id == nil and missing.view.transcript_path == nil
    and missing.view.config_dir == nil, "new unreadable binding cannot inherit old facts")

  os.remove(launch .. "/current-binding.json")
  poll_win(window, nil, instance)
  assert(messages[#messages].kind == "initial"
    and messages[#messages].scope.target.kind == "launch")
  write_sample(launch .. "/current-binding.json", "current_binding",
    { address = wire.address, binding_id = SAMPLES.binding.binding_id })
  poll_win(window, nil, instance)
  assert(messages[#messages].kind == "initial"
    and messages[#messages].scope.target.kind == "binding")

  write_sample(binding_dir .. "/end.json", "binding_end",
    { address = wire.address, observed_mono_ns = "00000000009000000000" })
  poll_win(window, nil, instance)
  assert(messages[#messages].kind == "updated"
    and messages[#messages].view.binding_phase == "ended")
  assert(messages[#messages].view.provider_session_id == SAMPLES.binding.provider_session_id
    and messages[#messages].view.transcript_path == SAMPLES.binding.transcript_path,
    "an ended binding's delivered view still names its session file")
  assert(messages[#messages].view.config_dir == SAMPLES.binding.config_dir,
    "an ended binding's delivered view still names its profile folder")
  update_json(binding_dir .. "/binding.json", function(record) record.config_dir = nil end)
  poll_win(window, nil, instance)
  assert(messages[#messages].view.config_dir == "",
    "a binding whose agent ran under no profile folder names an empty one")

  local unclaimed = pane_window(13020, { window_id = 13020 })
  poll_win(unclaimed, nil, instance)
  assert(messages[#messages].kind == "scope_lost")
  count = #messages
  poll_win(unclaimed, nil, instance)
  assert(#messages == count, "an unclaimed pane cannot fabricate a scope")
  assert_errors_contain(nil, 2,
    "only the injected pointer failure and missing new binding are expected")
end)

test("GUI callback exceptions do not corrupt future polls and title opt-out does no work", function()
  local instance = dofile(repo_root .. "/plugin/init.lua")
  instance._internal.sample_settled_title("prior", "launch", "old", nil)
  local calls = 0
  instance.apply_to_config({ status_update_interval = 0 }, {
    auto_poll = false, dir = test_dir, review_key = false, auto_clear = {},
    settled_title_fallback = false,
    on_view_change = function()
      calls = calls + 1
      error("synthetic callback error")
    end,
  })
  assert(next(instance._internal.settled_title_state) == nil)
  local wire = materialize_v2_fixture(13003, hex64("e"))
  local pane = mux_pane(13030, { domain = "mux", attention = wire })
  local titles = 0
  pane.get_title = function()
    titles = titles + 1
    return tostring(titles)
  end
  local window = window_double({ window_id = 13030, focused = true })
  window.mux_window = function()
    return { tabs = function() return { { panes = function() return { pane } end } } end }
  end
  drain_errors()
  poll_win(window, nil, instance)
  local redraws = window.action_calls
  poll_win(window, nil, instance)
  poll_win(window, nil, instance)
  assert(titles == 0 and next(instance._internal.settled_title_state) == nil)
  assert(window.action_calls == redraws, "title churn cannot redraw when disabled")
  assert(calls == 1, "exception does not replay unchanged facts")
  local errors = drain_errors()
  assert(#errors >= 1)
  for _, message in ipairs(errors) do assert(not message:find("title is changing", 1, true)) end
  local other = materialize_v2_fixture(13004, hex64("e"))
  pane.get_user_vars = function() return { WEZTERM_ATTENTION = encode_json(other) } end
  poll_win(window, nil, instance)
  assert(calls == 3, "scope loss and new initial still deliver after exceptions")
end)

test("an on_view_change error is logged with its text, once per distinct error", function()
  local failures = { "first failure", "first failure", "second failure" }
  local calls = 0
  local instance = load_test_plugin({
    renderer = "manual",
    on_view_change = function()
      calls = calls + 1
      error(failures[calls] or "later failure", 0)
    end,
  })
  for index = 1, 3 do
    local wire = materialize_v2_fixture(13070 + index, hex64("9"))
    poll_win(pane_window({ id = 13070 + index, domain = "mux", attention = wire },
      { window_id = 13080 + index }), nil, instance)
  end
  local logged = {}
  for _, message in ipairs(drain_errors()) do
    if message:find("on_view_change", 1, true) then logged[#logged + 1] = message end
  end
  assert(calls == 3, "every delivery must run, got " .. calls)
  assert(#logged == 2 and logged[1]:find("first failure", 1, true)
      and logged[2]:find("second failure", 1, true),
    "expected one line per distinct error with its text, got " .. #logged)
end)

local function claimed_entry(id, domain, fixture_pane, realm_char)
  return {
    id = id, domain = domain,
    attention = materialize_v2_fixture(fixture_pane, hex64(realm_char)),
  }
end

test("scalar lookup refuses two full pane addresses", function()
  local instance = load_test_plugin()
  local pane_a = claimed_entry(12001, "a", 42, "a")
  local pane_b = claimed_entry(12002, "b", 42, "b")
  poll_win(tab_window({ pane_a, pane_b }), nil, instance)
  assert(pane_view(pane_a, instance) and pane_view(pane_b, instance))
  assert(instance.get_attention(42) == nil, "scalar lookup selected a realm")
end)

test("a shared full address survives one window dropping it", function()
  local wire_a = materialize_v2_fixture(42, hex64("e"))
  local wire_b = materialize_v2_fixture(43, hex64("e"))
  local instance = load_test_plugin()
  local function poll_shared(id, wire)
    poll_win(pane_window({ id = id, domain = "shared", attention = wire },
      { window_id = id }), nil, instance)
  end
  poll_shared(9020, wire_a)
  poll_shared(9021, wire_a)
  assert(instance.get_attention(42) == "notify")
  poll_shared(9020, wire_b)
  assert(instance.get_attention(42) == "notify")
  poll_shared(9021, wire_b)
  assert(instance.get_attention(42) == nil and instance.get_attention(43) == "notify")
end)

test("a first observation through Alt+B participates in scalar ambiguity", function()
  local instance, config = load_key_plugin()
  local pane_a = claimed_entry(12011, "a", 42, "a")
  local pane_b = claimed_entry(12012, "b", 42, "b")
  local win_a = pane_window(pane_a, { window_id = 9022 })
  local win_b = pane_window(pane_b, { window_id = 9023 })
  poll_win(win_a, nil, instance)
  assert(instance.get_attention(42) == "notify")
  press_flag_key(config, "b", win_b, pane_b)
  assert(pane_view(pane_b, instance) and instance.get_attention(42) == nil)
  poll_win(win_a, nil, instance)
  assert(instance.get_attention(42) == nil)
end)

test("Alt+B replaces the same pane's earlier identity", function()
  local id = 12013
  local instance, config = load_key_plugin()
  instance.poll(pane_window({ id = id, domain = "local" }, { window_id = 9024 }),
    { now_ms = 1000, call_after = function() end })
  local entry = claimed_entry(id, "local", id, "f")
  press_flag_key(config, "b", pane_window(entry, { window_id = 9024 }), entry)
  local view = assert(pane_view(entry, instance))
  assert(view.type and instance.get_attention(id) == view.type)
end)

test("every v2 record has a bounded file read", function()
  local api = load_protocol()
  local original = io.open
  local requested = nil
  with_override(io, "open", function(path, mode)
    if path ~= "/synthetic/claim.json" then return original(path, mode) end
    return {
      read = function(_, count)
        requested = count
        return "{}"
      end,
      close = function() return true end,
    }
  end, function() assert(pcall(api.read_record_file, "/synthetic/claim.json", "claim")) end)
  assert(requested == api.protocol.limits.max_json_bytes + 1,
    "unbounded read: " .. tostring(requested))
end)

local function load_with_environment(environment)
  local real_getenv = os.getenv
  return with_override(os, "getenv", function(name)
    if environment[name] ~= nil then return environment[name] or nil end
    if name == "WEZTERM_ATTENTION_DIR" or name == "XDG_STATE_HOME" then return nil end
    return real_getenv(name)
  end, function() return dofile(repo_root .. "/plugin/init.lua") end)
end

local function assert_default_thinking_render(instance, pane_id, label)
  poll_win(pane_window(pane_id), { now_ms = 0 }, instance)
  local drawn, rendered = pcall(latest_handler("format-tab-title"),
    tab(pane_id, pane_id + 1, false))
  assert(drawn, label .. ": the tab must still draw: " .. tostring(rendered))
  local text = rendered_text(rendered)
  assert(text:find(MARK.frames[1], 1, true) and rendered[1].Background.Color == "#1c1730",
    label .. ": expected default spinner and tint, got " .. tostring(text))
end

test_cases({
  { name = "an unknown option or a value of the wrong kind is named, and the default used",
    rows = { {
      opts = {
        acknowledge_types = { "stop" }, renderer = "tabs", colors = "red", show_provider = "yes",
      },
      warnings = {
        "acknowledge_types", "auto_clear", "renderer", "tabs", "colors", "show_provider",
      },
      handler_delta = 1,
      check = function(instance)
        assert(instance._active_colors.stop == "#12271c")
        assert(instance._active_show_provider == false)
      end,
    } } },
  { name = "options that went with flat markers are named as ignored, and change nothing",
    flat_values = { false, true },
    warnings = {
      "unknown option stale_after_ms is ignored; it applied only to flat marker files",
      'unknown option format_tab_title is ignored; format_tab_title = false is now '
        .. 'renderer = "manual", and true was the default',
    } },
  { name = "a dir option the writer would refuse is named, and the default used",
    refused_dirs = {
      { "~/.local/state/wezterm-attention", "not an absolute path" },
      { "relative/state", "not an absolute path" },
      { test_dir .. "/bad\27name", "control character" },
      { test_dir .. "/bad\233name", "UTF-8" },
      { "/" .. string.rep("d", 4096), "4096 bytes" },
    } },
  { name = "a wrong value inside an option table is named, and its default used",
    thinking_pane = 9760, key_plugin = true, rows = {
      { { indicators = { thinking_frames = "* " } }, "indicators.thinking_frames" },
      { { indicators = { thinking_frames = {} } }, "indicators.thinking_frames" },
      { { indicators = { thinking_frames = { "a ", 2 } } }, "indicators.thinking_frames" },
      { { indicators = { stop = 1 } }, "indicators.stop" },
      { { colors = { thinking = { "#000000" } } }, "colors.thinking" },
      { { review_key = { "b", "ALT" } }, "review_key" },
      { { review_key = { key = "b", mods = 3 } }, "review_key" },
      { { mute_key = { "m", "ALT" } }, "mute_key" },
    } },
  { name = "an unknown name inside colors or indicators is named, and left out",
    thinking_pane = 9770, rows = {
      { { indicators = { thinking = "x " } }, "indicators.thinking", "thinking_frames" },
      { { colors = { notfy = "#000000" } }, "colors.notfy", "notify" },
    } },
  { name = "a priority or auto_clear that is not a list of attention types is named, and its default used",
    priority_rows = {
      { { renderer = "manual", priority = { notify = 4 } }, "priority", "list" },
      { { renderer = "manual", priority = { "thinking", "reveiw", "stop", "notify" } },
        "priority", '"reveiw"' },
      { { renderer = "manual", auto_clear = { stop = true } }, "auto_clear", "list" },
      { { renderer = "manual", auto_clear = { "stop", "notfy" } }, "auto_clear", '"notfy"' },
    } },
  { name = "a title_formatter given with the manual renderer is named as unused",
    rows = { {
      opts = { renderer = "manual", title_formatter = function() return "unused" end },
      warnings = { "option title_formatter", "wrap_title_formatter" }, handler_delta = 0,
    } } },
  { name = "a second apply_to_config is named, and changes nothing",
    second_apply = true },
}, function(case)
  if case.flat_values then
    for _, value in ipairs(case.flat_values) do
      local before = #(handlers["format-tab-title"] or {})
      local instance = load_test_plugin({
        stale_after_ms = { thinking = 1 }, format_tab_title = value,
      })
      assert_warnings_all(case.warnings)
      assert(#handlers["format-tab-title"] == before + 1 and instance.remove_marker == nil)
    end
  elseif case.refused_dirs then
    for _, entry in ipairs(case.refused_dirs) do
      local commands = {}
      local config = {}
      with_override(os, "execute", function(command)
        commands[#commands + 1] = command
        return 0
      end, function() load_test_plugin({ renderer = "manual", dir = entry[1] }, config) end)
      local warnings = drain_warnings()
      local named = false
      for _, message in ipairs(warnings) do
        if message:find("option dir", 1, true) and message:find(entry[2], 1, true)
            and not message:find("\27", 1, true) then named = true end
      end
      assert(named, entry[2] .. ": " .. table.concat(warnings, "\n"))
      local exported = config.set_environment_variables.WEZTERM_ATTENTION_DIR
      assert(exported ~= entry[1] and exported:sub(1, 1) == "/")
      assert(#commands == 1 and not commands[1]:find(entry[1], 1, true))
    end
  elseif case.thinking_pane then
    write_activity(case.thinking_pane, "thinking")
    for _, row in ipairs(case.rows) do
      local config = {}
      local ok, instance = pcall(case.key_plugin and load_key_plugin or load_test_plugin,
        row[1], config)
      assert(ok, tostring(instance))
      assert_warnings_all(row[3]
        and { "unknown option " .. row[2] .. " is ignored", row[3] }
        or { "option " .. row[2], "default" }, row[2])
      if row[3] then
        assert(instance._active_indicators.thinking == nil and instance._active_colors.notfy == nil)
      end
      assert_default_thinking_render(instance, case.thinking_pane, row[2])
      if case.key_plugin then
        local b = key_entry(config, "b")
        local m = key_entry(config, "m")
        assert(b and b.mods == "ALT" and m and m.mods == "ALT")
      end
    end
  elseif case.priority_rows then
    for _, row in ipairs(case.priority_rows) do
      local instance = load_test_plugin(row[1])
      assert_warnings_all({ "option " .. row[2], row[3], "the default is used" }, row[2])
      assert_fields(instance._active_priority_map,
        { thinking = 1, review = 2, stop = 3, notify = 4 }, row[2])
      local ack = instance._active_acknowledge_set
      assert(ack.stop and ack.notify and not ack.thinking)
    end
  elseif case.second_apply then
    local instance = load_test_plugin({ renderer = "manual" })
    assert(#drain_warnings() == 0)
    local config = {}
    instance.apply_to_config(config, {
      auto_poll = false, dir = test_dir, renderer = "manual",
      integration_root = writer_root, show_provider = true,
    })
    assert_warnings_contain("apply_to_config", nil)
    assert(instance._active_show_provider == false and config.keys == nil)
  else
    for _, row in ipairs(case.rows) do
      local before = #(handlers["format-tab-title"] or {})
      local ok, instance = pcall(load_test_plugin, row.opts)
      assert(ok, tostring(instance))
      assert_warnings_all(row.warnings)
      assert(#(handlers["format-tab-title"] or {}) == before + row.handler_delta)
      if row.check then row.check(instance) end
    end
  end
end)

test("a valid value for every option logs no warning, and is used as given", function()
  local instance, config = load_test_plugin({
    renderer = "tab", review_key = { key = "r", mods = "CTRL" },
    title_formatter = function() return "base" end, on_view_change = function() end,
    request_redraw = false, show_provider = true, show_directory = false,
    settled_title_fallback = false,
    colors = { thinking = "#000001", stop = "#000002", notify = "#000003", review = "#000004" },
    indicators = { thinking_frames = { "a ", "b " }, stop = "s ", notify = "n ", review = "r " },
    priority = { "notify", "stop", "review", "thinking" }, auto_clear = {},
  })
  local warnings = drain_warnings()
  assert(#warnings == 0, "a valid configuration is quiet, got " .. table.concat(warnings, "\n"))
  assert(instance._active_priority_map.notify == 1 and instance._active_priority_map.thinking == 4,
    "the ranking is the one given")
  assert(next(instance._active_acknowledge_set) == nil, "an empty auto_clear acknowledges nothing")
  assert(instance._active_colors.review == "#000004"
      and instance._active_indicators.thinking_frames[2] == "b ",
      "colors and indicators are as given")
  assert(config.keys[1].key == "r", "the review key is the one given")
end)

test("the state root and tabs directory are created private to the user", function()
  local root = test_dir .. "/private-root"
  load_test_plugin({ renderer = "manual", dir = root })
  for _, path in ipairs({ root, root .. "/tabs" }) do
    local pipe = assert(io.popen("ls -ld " .. shell_quote(path)))
    local mode = (pipe:read("*l") or ""):sub(1, 10)
    pipe:close()
    assert(mode == "drwx------", path .. " was created " .. mode)
  end
end)

test("on Windows the directories are made with cmd.exe's mkdir", function()
  local commands = {}
  with_overrides({
    { package, "config", "\\\n;\n?\n!\n-\n" },
    { os, "execute", function(command)
      commands[#commands + 1] = command
      return 0
    end },
  }, function() load_test_plugin({ renderer = "manual", dir = "C:/Users/someone/state" }) end)
  assert(#commands == 1, "one directory command, got " .. #commands)
  assert(not commands[1]:find("-p", 1, true) and not commands[1]:find("umask", 1, true),
    "a POSIX command reached cmd.exe: " .. commands[1])
  assert(commands[1]:find('mkdir "C:\\Users\\someone\\state\\tabs"', 1, true),
    "the tabs directory must be named in Windows form: " .. commands[1])
end)

test("the default state root follows the same order as the writer", function()
  local home_default = test_dir .. "/.local/state/wezterm-attention"
  local cases = {
    { env = {
        WEZTERM_ATTENTION_DIR = test_dir .. "/explicit",
        XDG_STATE_HOME = test_dir .. "/xdg",
      },
      root = test_dir .. "/explicit" },
    { env = { WEZTERM_ATTENTION_DIR = "", XDG_STATE_HOME = test_dir .. "/xdg" },
      root = test_dir .. "/xdg/wezterm-attention" },
    { env = { XDG_STATE_HOME = test_dir .. "/xdg/" }, root = test_dir .. "/xdg/wezterm-attention" },
    { env = { XDG_STATE_HOME = "relative/state" }, root = home_default },
    { env = { XDG_STATE_HOME = "" }, root = home_default },
    { env = {}, root = home_default },
    { env = { WEZTERM_ATTENTION_DIR = "relative/dir" }, root = home_default, warned = true },
  }
  local limit = read_json_fixture(repo_root .. "/protocol/v2.json").limits.path_max_bytes
  local function path_of(bytes)
    return ("/" .. string.rep("a", 7)):rep(bytes / 8)
  end
  assert(#path_of(limit) == limit, "precondition: the bound is a multiple of 8")
  for _,
  unsafe in ipairs({ test_dir .. "/x\1y", test_dir .. "/x\27[31my", test_dir .. "/x\194\133y",
      test_dir .. "/x\127y", path_of(limit) .. "b" }) do
    cases[#cases + 1] = { env = { XDG_STATE_HOME = unsafe }, root = home_default }
    cases[#cases + 1] = {
      env = { WEZTERM_ATTENTION_DIR = unsafe }, root = home_default, warned = true,
    }
  end
  -- Invalid UTF-8 (lone byte, truncated sequence, overlong) fails the writer's text check.
  for _, broken in ipairs({
    test_dir .. "/x\233y", test_dir .. "/x\226\130", test_dir .. "/x\192\175y",
  }) do
    cases[#cases + 1] = {
      env = { XDG_STATE_HOME = broken }, root = home_default, warned = "XDG_STATE_HOME",
    }
    cases[#cases + 1] = {
      env = { WEZTERM_ATTENTION_DIR = broken }, root = home_default, warned = true,
    }
  end
  cases[#cases + 1] = { env = { XDG_STATE_HOME = test_dir .. "/état" },
    root = test_dir .. "/état/wezterm-attention" }
  cases[#cases + 1] = { env = { XDG_STATE_HOME = path_of(limit) },
    root = path_of(limit) .. "/wezterm-attention" }
  cases[#cases + 1] = { env = { WEZTERM_ATTENTION_DIR = path_of(limit) }, root = path_of(limit) }
  local real_execute = os.execute
  for index, case in ipairs(cases) do
    local instance = load_with_environment(case.env)
    with_override(os, "execute", function(command)
      -- A path at path_max_bytes exceeds OS mkdir limits, so stub only the shell mkdir.
      if #command > 1000 then return 0 end
      return real_execute(command)
    end, function()
      instance.apply_to_config({}, { auto_poll = false, review_key = false,
        renderer = "manual", integration_root = writer_root })
    end)
    assert(instance._active_dir == case.root,
      "case " .. index .. ": expected " .. case.root .. ", got " .. tostring(instance._active_dir))
    local warnings = drain_warnings()
    if case.warned then
      local name = case.warned == true and "WEZTERM_ATTENTION_DIR" or case.warned
      assert(#warnings == 1 and warnings[1]:find(name, 1, true)
          and not warnings[1]:find("[\128-\255]"),
        "case " .. index .. ": " .. name .. " must be named once in the log, without its bytes")
    else
      assert(#warnings == 0, "case " .. index .. " warned: " .. tostring(warnings[1]))
    end
  end
end)

test("loading without a module path fails with directions, and an explicit path loads", function()
  local chunk = assert(loadfile(repo_root .. "/plugin/init.lua"))
  local ok, failure, explicit_ok, explicit
  -- WezTerm's Lua omits the debug library; hide LuaJIT's so dofile cannot read its own path.
  with_override(_G, "debug", nil, function()
    ok, failure = pcall(chunk)
    explicit_ok, explicit = pcall(chunk, "wezterm-attention", repo_root .. "/plugin/init.lua")
  end)
  assert(not ok and tostring(failure):find("wezterm.plugin.require", 1, true)
      and tostring(failure):find("loadfile", 1, true),
    "the failure must say how to load the plugin, got: " .. tostring(failure))
  assert(explicit_ok and type(explicit.apply_to_config) == "function",
    "a module path passed by the caller must be enough: " .. tostring(explicit))
end)

-- Mirrors a wezterm.plugin.require checkout before install-cli.sh builds the writer.
local function unbuilt_plugin_copy()
  local root = test_dir .. "/unbuilt-copy"
  run_shell("rm -rf " .. shell_quote(root) .. " && mkdir -p " .. shell_quote(root)
    .. " && cp -R " .. shell_quote(repo_root .. "/plugin") .. " "
      .. shell_quote(repo_root .. "/protocol")
    .. " " .. shell_quote(repo_root .. "/bin") .. " " .. shell_quote(root))
  return root
end

test("a discovered root without the writer is named once and starts no process", function()
  local root = unbuilt_plugin_copy()
  local started = 0
  with_overrides({
    { wezterm, "run_child_process", function()
      started = started + 1
      return false, "", ""
    end },
    { wezterm, "background_child_process", function()
      started = started + 1
      return true
    end },
  }, function()
    local instance = dofile(root .. "/plugin/init.lua")
    local config = {
      unix_domains = { { name = "unbuilt", socket_path = "/tmp/attention-unbuilt.sock" } },
    }
    instance.apply_to_config(config, { auto_poll = false, dir = test_dir, review_key = false })
    local warnings = assert_warnings_contain(root .. "/libexec/attention-rs", 1,
      "the missing writer must be named once with the way out")
    assert(warnings[1]:find("integration_root", 1, true), tostring(warnings[1]))
    assert(config.set_environment_variables.WEZTERM_ATTENTION_ROOT == nil,
      "a root without its writer is not exported")
    instance._internal.acquire_tab_source("/test/unbuilt.sock")
    local window = pane_window({ id = 9971, domain = "unbuilt" })
    instance.poll(window, { call_after = function() end })
    instance.poll(window, { call_after = function() end })
  end)
  assert(started == 0, "a root with no writer must start no process, started " .. started)
end)

test("an explicit integration root is the one whose command runs", function()
  local argv
  with_override(wezterm, "run_child_process", function(args)
    argv = args
    return true, tab_source_response(args[4]), ""
  end, function()
    local instance = load_test_plugin({ renderer = "manual" })
    instance._internal.acquire_tab_source("/test/explicit.sock")
    assert(argv and argv[1] == writer_root .. "/bin/attention",
      "tab source must run the integration root's command, ran " .. tostring(argv and argv[1]))
    assert(#drain_warnings() == 0, "a root with its writer is not worth a warning")
    local missing = test_dir .. "/explicit-without-writer"
    load_test_plugin({ renderer = "manual", integration_root = missing })
    assert_warnings_contain(missing .. "/libexec/attention-rs", 1,
      "an explicit root without its writer must be named")
  end)
end)

-- ── When a window's panes are read ──────────────────────────────────────────

do
  local later_ms = 1700000000000

  --- A GUI with a clock the test moves. `gui.event` is what an update-status
  --- handler does, `gui.advance` runs what the plugin left with call_after and
  --- sleep_ms on the way, and `gui.reads` counts, by pane id, how often a
  --- pane's records were read.
  local function with_gui(options, callback)
    later_ms = later_ms + 100000000
    local gui = { ms = later_ms, tasks = {}, windows = {}, reads = {}, config = {}, started = 0 }
    local function run(task)
      local ok, sleep = coroutine.resume(task.thread)
      assert(ok, "a plugin timer raised: " .. tostring(sleep))
      if coroutine.status(task.thread) == "dead" then return end
      task.at = gui.ms + sleep
      gui.tasks[#gui.tasks + 1] = task
    end
    --- Run what is due now, then move the clock on, stopping at each timer.
    function gui.advance(ms)
      local target = gui.ms + ms
      while true do
        local next_index
        for index, task in ipairs(gui.tasks) do
          if task.at <= target and (not next_index or task.at < gui.tasks[next_index].at) then
            next_index = index
          end
        end
        if not next_index then break end
        local task = table.remove(gui.tasks, next_index)
        gui.ms = math.max(gui.ms, task.at)
        -- A callback whose time comes after a reload is dropped; one that has
        -- begun goes on.
        if not task.generation or task.generation == gui.generation then
          task.generation = nil
          run(task)
        end
      end
      gui.ms = target
    end
    --- Move the clock without the plugin's timers, as events alone would.
    function gui.pass(ms) gui.ms = gui.ms + ms end
    function gui.show(spec)
      local window = window_double(spec)
      gui.windows[#gui.windows + 1] = window
      return window
    end
    function gui.load(extra)
      gui.generation = (gui.generation or 0) + 1
      local interval = gui.config.status_update_interval
      gui.instance, gui.config = load_test_plugin(merge(merge({}, options), extra), gui.config)
      gui.config.status_update_interval = interval
      return gui.instance
    end
    function gui.event(window, extra) gui.instance.poll(window, extra) end
    function gui.type(pane_id)
      local view = cached_view(pane_id, gui.instance)
      return view and view.type
    end
    local open = io.open
    with_overrides({
      { wezterm, "GLOBAL", {} },
      { wezterm, "sleep_ms", function(ms)
        assert(ms >= 0, "error converting Lua integer to u64 (out of range)")
        coroutine.yield(ms)
      end },
      { wezterm, "gui", { gui_windows = function() return gui.windows end } },
      { os, "time", function() return math.floor(gui.ms / 1000) end },
      { wezterm, "time", {
        now = function()
          return { format_utc = function()
            return string.format("%d%09d", math.floor(gui.ms / 1000), gui.ms % 1000 * 1000000)
          end }
        end,
        call_after = function(delay, fn)
          -- From a config WezTerm has replaced it runs a callback of the new one.
          assert(not gui.replaced, "asked for from a config that was replaced")
          gui.started = gui.started + 1
          -- A timer never fires early, and this clock counts whole milliseconds.
          gui.tasks[#gui.tasks + 1] = { at = gui.ms + math.ceil(delay * 1000), thread = coroutine.create(fn),
            generation = gui.generation }
        end,
      } },
      { io, "open", function(path, mode)
        local pane_id = path:match("/panes/(%d+)/launches/[^/]+/current%-binding%.json$")
        if pane_id and mode == "r" then
          gui.reads[tonumber(pane_id)] = (gui.reads[tonumber(pane_id)] or 0) + 1
        end
        return open(path, mode)
      end },
    }, function()
      gui.load()
      callback(gui)
    end)
  end

  local by_events = { auto_poll = false }
  local by_plugin = { auto_poll = true }

  test("a burst of events reads a window's panes once, and the pane in focus each time", function()
    with_gui(by_events, function(gui)
      write_activity(20001, "thinking")
      write_activity(20002, "thinking")
      local window = gui.show({ tabs = { { 20001 }, { 20002 } }, focused = true, active_pane_id = 20001 })
      for _ = 1, 44 do gui.event(window) end
      assert(gui.reads[20002] == 1, "the pane in the background is read once, got " .. gui.reads[20002])
      assert(gui.reads[20001] == 44, "the pane in focus stays fresh, got " .. gui.reads[20001])
      assert(window.active_pane_calls == 44, "and the window is asked for it once, got " .. window.active_pane_calls)
      gui.pass(999)
      gui.event(window)
      assert(gui.reads[20002] == 1, "the interval is not up")
      gui.pass(1)
      gui.event(window)
      assert(gui.reads[20002] == 2, "WezTerm's default interval is 1000 ms")
    end)
  end)

  test("the interval is the config's status_update_interval, set before or after apply_to_config", function()
    with_gui(by_events, function(gui)
      write_activity(20011, "thinking")
      local window = gui.show({ tabs = { { 20011 } } })
      gui.config.status_update_interval = 1500
      gui.event(window)
      gui.pass(1499)
      gui.event(window)
      assert(gui.reads[20011] == 1, "read again before the interval was up")
      gui.pass(1)
      gui.event(window)
      assert(gui.reads[20011] == 2)
      gui.config.status_update_interval = 0
      gui.event(window)
      gui.event(window)
      assert(gui.reads[20011] == 4, "an interval of 0 reads at every event")
    end)
  end)

  test("a clock set back does not stop the reads", function()
    with_gui(by_events, function(gui)
      write_activity(20016, "thinking")
      local window = gui.show({ tabs = { { 20016 } } })
      gui.event(window)
      gui.pass(-3600000)
      gui.event(window)
      assert(gui.reads[20016] == 2)
    end)
  end)

  test("a pane that takes focus inside the interval is acknowledged at once", function()
    with_gui(by_events, function(gui)
      write_activity(20021, "thinking")
      write_activity(20022, "notify")
      local spec = { tabs = { { 20021 }, { 20022 } }, focused = true, active_pane_id = 20021 }
      local window = gui.show(spec)
      gui.event(window)
      assert(gui.type(20022) == "notify", "precondition: shown, not acknowledged")
      spec.active_pane_id = 20022
      local spawned = with_plugin_command(acknowledging_answer, function() gui.event(window) end)
      assert(#spawned == 1 and gui.type(20022) == nil, "the tab the user came to is acknowledged")
      assert(#window.actions == 2, "and the bar is asked to draw it, got " .. #window.actions)
      assert(gui.reads[20021] == 1, "without reading the pane left behind")
    end)
  end)

  test("a window that takes focus inside the interval acknowledges its pane at once", function()
    with_gui(by_events, function(gui)
      local spec = { tabs = { { 20026 } }, focused = false, active_pane_id = 20026 }
      write_activity(20026, "stop")
      local window = gui.show(spec)
      gui.event(window)
      gui.event(window)
      assert(gui.reads[20026] == 1 and window.active_pane_calls == 0,
        "an unfocused window between reads reads nothing")
      spec.focused = true
      local spawned = with_plugin_command(acknowledging_answer, function() gui.event(window) end)
      assert(#spawned == 1 and gui.type(20026) == nil)
    end)
  end)

  test("between reads the pane in focus shows and delivers a change at once, and no other pane is lost", function()
    local messages = {}
    with_gui({ auto_poll = false, on_view_change = function(m) messages[#messages + 1] = m end }, function(gui)
      write_activity(20031, "thinking")
      write_activity(20032, "thinking")
      local window = gui.show({ tabs = { { 20031 }, { 20032 } }, focused = true, active_pane_id = 20031 })
      gui.event(window)
      assert(#messages == 2, "precondition: both initial views")
      write_activity(20031, "review")
      write_activity(20032, "review")
      gui.event(window)
      assert(gui.type(20031) == "review" and gui.type(20032) == "thinking")
      assert(#messages == 3 and messages[3].kind == "updated"
          and messages[3].scope.address.pane_id == "20031", "got " .. #messages)
      gui.pass(1000)
      gui.event(window)
      assert(gui.type(20032) == "review", "a background change shows once the interval is up")
      assert(#messages == 4 and messages[4].kind == "updated"
        and messages[4].scope.address.pane_id == "20032")
    end)
  end)

  test("a pane in focus that gives itself another identity is followed between reads", function()
    local messages = {}
    with_gui({ auto_poll = false, on_view_change = function(m) messages[#messages + 1] = m end }, function(gui)
      write_activity(20041, "thinking")
      write_activity(20042, "review")
      local pane = v2_pane(20040, seeded_wire(20041))
      local window = gui.show({ tabs = { { pane } }, focused = true, active_pane_id = pane })
      gui.event(window)
      assert(gui.type(20041) == "thinking" and gui.instance.get_attention(20041) == "thinking")
      pane.attention = seeded_wire(20042)
      gui.event(window)
      assert(gui.instance.get_attention(20042) == "review", "its new identity is read at once")
      assert(cached_view(20041, gui.instance) == nil, "and the one it gave up is dropped")
      assert(#messages == 3 and messages[2].kind == "scope_lost" and messages[3].kind == "initial")
    end)
  end)

  test("a pane that opens in focus inside the interval shows its agent at once", function()
    with_gui(by_events, function(gui)
      write_activity(20046, "thinking")
      write_activity(20047, "review")
      local spec = { tabs = { { 20046 } }, focused = true, active_pane_id = 20046 }
      local window = gui.show(spec)
      gui.event(window)
      spec.active_pane_id = 20047
      gui.event(window)
      assert(gui.type(20047) == "review" and gui.instance.get_attention(20047) == "review")
    end)
  end)

  test("an overlay in focus is not looked at", function()
    with_gui(by_events, function(gui)
      write_activity(20051, "notify")
      local window = gui.show({ tabs = { { 20051 } }, focused = true,
        active_pane_id = { id = 20059, unresolvable = true } })
      gui.event(window)
      gui.event(window)
      assert(gui.type(20051) == "notify" and gui.reads[20051] == 1)
    end)
  end)

  test("fresh, and a window with no GUI window, read every pane at once", function()
    with_gui(by_events, function(gui)
      write_activity(20061, "thinking")
      local window = gui.show({ tabs = { { 20061 } } })
      gui.event(window)
      gui.event(window, { fresh = true })
      assert(gui.reads[20061] == 2, "fresh = true reads now")
      gui.pass(999)
      gui.event(window)
      assert(gui.reads[20061] == 2, "and starts the interval again")

      write_activity(20062, "thinking")
      local stand_in = window_double({ tabs = { { 20062 } } })
      gui.event(stand_in)
      gui.event(stand_in)
      assert(gui.reads[20062] == 2, "WezTerm sends no events for a window it does not show")
      gui.event(window, { gui_windows = function() error("unavailable") end })
      assert(gui.reads[20061] == 2, "a listing that fails does not make every event read")
    end)
  end)

  test("windows keep separate intervals, and a reload starts them afresh", function()
    with_gui(by_events, function(gui)
      write_activity(20071, "thinking")
      write_activity(20072, "thinking")
      local first = gui.show({ tabs = { { 20071 } } })
      local second = gui.show({ tabs = { { 20072 } } })
      gui.event(first)
      gui.pass(600)
      gui.event(second)
      gui.event(first)
      gui.pass(400)
      gui.event(first)
      gui.event(second)
      assert(gui.reads[20071] == 2 and gui.reads[20072] == 1, "one window's read is not the other's")
      gui.load()
      gui.event(first)
      gui.event(second)
      assert(gui.reads[20071] == 3 and gui.reads[20072] == 2, "the first poll of a config reads everything")
    end)
  end)

  test("a hidden window's panes are read at once when it is shown again", function()
    with_gui(by_events, function(gui)
      write_activity(20076, "thinking")
      local window = gui.show({ tabs = { { 20076 } } })
      gui.event(window)
      gui.windows = {}
      local other = gui.show({ tabs = {} })
      gui.event(other)
      gui.windows = { window }
      gui.event(window)
      assert(gui.reads[20076] == 2)
    end)
  end)

  test("an expired activity goes at its time, and only its pane is read for it", function()
    with_gui(by_events, function(gui)
      gui.config.status_update_interval = 60000
      local written = string.format("%011d%09d", math.floor(gui.ms / 1000), 0)
      local function expiring(ttl_ms) return { ttl_ms = ttl_ms, written_at_unix_ns = written } end
      write_activity(20081, "stop", nil, nil, expiring(400))
      write_activity(20082, "thinking")
      write_activity(20083, "thinking")
      local spec = { tabs = { { 20081 }, { 20082 }, { 20083 } }, focused = false, active_pane_id = 20083 }
      local window = gui.show(spec)
      gui.event(window)
      gui.advance(399)
      assert(gui.type(20081) == "stop", "precondition: shown until it expires")
      gui.advance(5)
      assert(gui.type(20081) == nil, "its wakeup ends it inside the interval")
      assert(gui.reads[20081] == 2 and gui.reads[20082] == 1)

      write_activity(20083, "thinking", nil, nil, expiring(900))
      spec.focused = true
      gui.event(window)
      spec.focused = false
      gui.advance(1000)
      assert(gui.type(20083) == nil, "an activity read between reads gets its wakeup too")
      assert(gui.reads[20082] == 1)
    end)
  end)

  test("a wakeup left from an earlier mark does not cancel the one a later mark waits for", function()
    with_gui({ auto_poll = false, auto_clear = {} }, function(gui)
      gui.config.status_update_interval = 60000
      local function mark()
        write_activity(20086, "stop", nil, nil, { ttl_ms = 10000,
          written_at_unix_ns = string.format("%011d%09d", math.floor(gui.ms / 1000), 0) })
      end
      mark()
      local spec = { tabs = { { 20086 } }, focused = true, active_pane_id = 20086 }
      local window = gui.show(spec)
      gui.event(window)
      gui.advance(5000)
      write_activity(20086, "thinking")
      gui.event(window)
      gui.advance(1000)
      mark()
      gui.event(window)
      spec.focused = false
      gui.advance(9990)
      assert(gui.type(20086) == "stop", "precondition: the first mark's time has passed, not the last one's")
      gui.advance(20)
      assert(gui.type(20086) == nil, "10 s after it was written, got " .. tostring(gui.type(20086)))
    end)
  end)

  test("a spinner turns between reads, from the clock alone", function()
    with_gui(by_events, function(gui)
      write_activity(20091, "thinking")
      write_activity(20092, "thinking", 5)
      gui.config.status_update_interval = 5000
      local window = gui.show({ tabs = { { 20091 }, { 20092 }, { 20093 } }, focused = true, active_pane_id = 20093 })
      gui.event(window)
      local frame, asked = cached_view(20091, gui.instance).frame, #window.actions
      gui.pass(1000)
      gui.event(window)
      assert(cached_view(20091, gui.instance).frame ~= frame, "the frame follows the clock")
      assert(cached_view(20092, gui.instance).frame == 5, "a frame the record gives is its own")
      assert(#window.actions == asked + 1, "and the bar is asked to draw it")
      gui.event(window)
      assert(#window.actions == asked + 1, "once for each frame")
      assert(gui.reads[20091] == 1, "no record is read for it")
    end)
  end)

  test("a pane title settles over two reads, not two events", function()
    with_gui(by_events, function(gui)
      local window = gui.show({ tabs = { { { id = 20096, title = "job" } } } })
      for _ = 1, 3 do gui.event(window) end
      local drawn = gui_tab(20097, 20098, { 20096 })
      local function shown() return rendered_text(latest_handler("format-tab-title")(drawn, { drawn })) end
      assert(shown() == " 1: pane-20096 ", "got " .. shown())
      gui.pass(1000)
      gui.event(window)
      assert(shown() == " 1: job ", "got " .. shown())
    end)
  end)

  test("a burst does not hurry the publication of a mux pane's identity", function()
    with_gui(by_events, function(gui)
      gui.config.unix_domains = { { name = "burst", socket_path = "/tmp/attention-burst.sock" } }
      gui.load()
      local published = 0
      with_override(wezterm, "background_child_process", function()
        published = published + 1
        return true
      end, function()
        local window = gui.show({ tabs = { { { id = 20101, domain = "burst" } } } })
        for _ = 1, 5 do gui.event(window) end
        assert(published == 0, "a pane count is stable when two reads agree on it")
        gui.pass(1000)
        gui.event(window)
        assert(published == 1)
      end)
    end)
  end)

  test("the plugin's timer reads each window on time when WezTerm sends no more events", function()
    with_gui(by_plugin, function(gui)
      write_activity(20111, "thinking")
      write_activity(20112, "thinking")
      local front = gui.show({ tabs = { { 20110 }, { 20111 } }, focused = true, active_pane_id = 20110 })
      gui.show({ tabs = { { 20112 } }, focused = false })
      gui.advance(0)
      assert(gui.reads[20111] == 1 and gui.reads[20112] == 1, "a new config reads without waiting for an event")
      gui.advance(500)
      write_activity(20111, "notify")
      write_activity(20112, "notify")
      for _ = 1, 10 do gui.event(front) end
      gui.advance(499)
      assert(gui.type(20111) == "thinking" and gui.type(20112) == "thinking")
      gui.advance(1)
      assert(gui.type(20111) == "notify" and gui.type(20112) == "notify",
        "one interval after the last read, with no event to ask for it")
      gui.advance(10000)
      assert(gui.reads[20111] == 12 and gui.reads[20112] == 12,
        "and once per interval, got " .. gui.reads[20111] .. " and " .. gui.reads[20112])
    end)
  end)

  test("the timer follows a read an event made, and asks for no second callback", function()
    with_gui(by_plugin, function(gui)
      write_activity(20116, "thinking")
      local window = gui.show({ tabs = { { 20116 } } })
      gui.advance(0)
      local started = gui.started
      gui.advance(300)
      gui.event(window, { fresh = true })
      gui.advance(999)
      assert(gui.reads[20116] == 2, "got " .. gui.reads[20116])
      gui.advance(1)
      assert(gui.reads[20116] == 3)
      assert(gui.started == started, "WezTerm keeps every function given to call_after until a reload")
      gui.advance(120000)
      assert(gui.started <= started + 3, "got " .. gui.started - started .. " callbacks for 120 reads")
      assert(gui.reads[20116] == 123, "got " .. gui.reads[20116])
    end)
  end)

  test("a reload ends the earlier config's timer", function()
    with_gui(by_plugin, function(gui)
      write_activity(20121, "thinking")
      gui.show({ tabs = { { 20121 } } })
      gui.advance(300)
      gui.load()
      gui.advance(0)
      assert(gui.reads[20121] == 2)
      gui.advance(10000)
      assert(gui.reads[20121] == 12, "one config reads, got " .. gui.reads[20121])
      local running = 0
      for _, task in ipairs(gui.tasks) do if not task.generation then running = running + 1 end end
      assert(running == 1, "and one timer runs, got " .. running)
      gui.advance(120000)
      assert(gui.reads[20121] == 132, "for as long as the config is in use, got " .. gui.reads[20121])
    end)
  end)

  test("a config that WezTerm replaced with one without the plugin stops reading within a minute", function()
    for interval, most in pairs({ [1000] = 61, [5000] = 13 }) do
      with_gui(by_plugin, function(gui)
        gui.config.status_update_interval = interval
        write_activity(20124, "thinking")
        gui.show({ tabs = { { 20124 } } })
        gui.advance(0)
        gui.replaced, gui.generation = true, gui.generation + 1
        gui.advance(400000)
        assert(#gui.tasks == 0, "its timer ends")
        assert(gui.reads[20124] <= most, "got " .. gui.reads[20124] .. " reads at interval " .. interval)
      end)
    end
  end)

  test("with auto_poll = false the timer makes good a poll that came too early, and nothing more", function()
    with_gui(by_events, function(gui)
      write_activity(20126, "thinking")
      local window = gui.show({ tabs = { { 20126 } } })
      gui.advance(5000)
      assert(gui.reads[20126] == nil, "the config polls when it chooses")
      gui.event(window)
      gui.advance(5000)
      assert(gui.reads[20126] == 1)
      gui.event(window)
      gui.advance(200)
      gui.event(window)
      gui.advance(799)
      assert(gui.reads[20126] == 2)
      gui.advance(1)
      assert(gui.reads[20126] == 3, "the early poll is carried out when the interval is up")
      gui.advance(5000)
      assert(gui.reads[20126] == 3, "once, got " .. gui.reads[20126])
    end)
  end)

  test("an interval of 0 starts no timer that never sleeps", function()
    with_gui(by_plugin, function(gui)
      gui.config.status_update_interval = 0
      write_activity(20131, "thinking")
      local window = gui.show({ tabs = { { 20131 } } })
      gui.advance(1000)
      gui.event(window)
      gui.advance(1000)
      assert(gui.reads[20131] == 2 and #gui.tasks == 0, "got " .. gui.reads[20131])
    end)
  end)

  test("a timed read of an unfocused window redraws it only where that sends no focus event", function()
    with_gui(by_plugin, function(gui)
      write_activity(20136, "thinking")
      write_activity(20137, "thinking")
      local stock = gui.show({ tabs = { { 20136 } }, focused = false })
      local able = gui.show({ tabs = { { 20137 } }, focused = false })
      local redraws = 0
      able.redraw_tab_bar = function() redraws = redraws + 1 end
      gui.advance(0)
      redraws = 0
      gui.advance(3000)
      assert(redraws == 0, "a spinner alone does not redraw a window in the background")
      write_activity(20136, "stop")
      write_activity(20137, "stop")
      gui.advance(1000)
      assert(redraws == 1, "a new state does, got " .. redraws)
      write_activity(20136, "notify")
      gui.event(stock, { fresh = true, active_pane = mux_pane(20136) })
      assert(gui.type(20136) == "notify")
      assert(#stock.actions == 0 and #able.actions == 0, "no key action reaches an unfocused window")
    end)
  end)

  test("a callback that polls reads no pane again", function()
    local gui_window, instance
    local told = 0
    with_gui({ auto_poll = false, on_view_change = function()
      told = told + 1
      instance.poll(gui_window, { fresh = true })
    end }, function(gui)
      for id = 20561, 20563 do write_activity(id, "thinking") end
      gui_window, instance = gui.show({ tabs = { { 20561 }, { 20562 }, { 20563 } } }), gui.instance
      gui.event(gui_window)
      assert(told == 3, "precondition: told of each pane, got " .. told)
      assert(gui.reads[20561] == 1, "got " .. gui.reads[20561])
    end)
  end)

  test("a title that settles redraws the tab bar", function()
    with_gui(by_events, function(gui)
      write_activity(20564, "stop")
      local window = gui.show({ tabs = { { v2_pane(20564, seeded_wire(20564), { title = "building" }) } } })
      local redraws = 0
      window.redraw_tab_bar = function() redraws = redraws + 1 end
      gui.event(window)
      for _, expected in ipairs({ 1, 0 }) do
        redraws = 0
        gui.event(window, { fresh = true })
        assert(redraws == expected, "expected " .. expected .. ", got " .. redraws)
      end
    end)
  end)

  test("a spinner does not redraw a window in the background between reads", function()
    with_gui(by_events, function(gui)
      gui.config.status_update_interval = 5000
      write_activity(20138, "thinking")
      local window = gui.show({ tabs = { { 20138 } }, focused = false })
      local redraws = 0
      window.redraw_tab_bar = function() redraws = redraws + 1 end
      gui.event(window)
      redraws = 0
      gui.pass(1000)
      gui.event(window)
      assert(redraws == 0, "got " .. redraws)
    end)
  end)

  test("a window that closes as the timer comes to it does not stop the timer", function()
    with_gui(by_plugin, function(gui)
      write_activity(20139, "thinking")
      local closing = gui.show({ tabs = { { 20138 } } })
      gui.show({ tabs = { { 20139 } } })
      gui.advance(1000)
      local before = gui.reads[20139]
      closing.mux_window = function() error("window id is not valid") end
      gui.advance(5000)
      assert(gui.reads[20139] == before + 5, "the other window is still read, got " .. gui.reads[20139] - before)
      assert_errors_contain("a timed poll failed", 1)
    end)
  end)

  test("events between reads keep the pace of a remote domain's fetches", function()
    local wire = write_remote_pane(20141, "thinking")
    with_remote_plugin(function(instance, harness)
      local window = pane_window(work_pane(20140, wire))
      harness.config.status_update_interval = 60000
      local options = { call_after = harness.call_after }
      with_override(wezterm, "time", nil, function()
        instance.poll(window, options)
        assert(#harness.scheduled == 1, "precondition: the first read starts a fetch")
        harness.fetch()
        harness.advance(2)
        instance.poll(window, options)
        assert(#harness.scheduled == 0)
        harness.advance(1)
        instance.poll(window, options)
        assert(#harness.scheduled == 1, "3 seconds after the last one, whatever the interval")
      end)
    end)
  end)

  -- ── Polls that overlap ─────────────────────────────────────────────────────

  --- with_gui, where the calls that give WezTerm's event loop a turn do:
  --- listing a folder, each question to a window, a key action, and a child
  --- process a test starts through `gui.command`. `costs` names how many
  --- milliseconds "dir", "window" and "command" take; a function is asked with
  --- the call's argument. `gui.send` starts a poll beside those under way.
  local function with_waits(options, costs, callback)
    with_gui(options, function(gui)
      function gui.wait(name, argument)
        local thread, main = coroutine.running()
        if not thread or main then return end
        local cost = costs[name] or 0
        coroutine.yield(type(cost) == "function" and cost(argument) or cost)
      end
      local show = gui.show
      function gui.show(spec)
        local window = show(spec)
        for _, name in ipairs({ "is_focused", "active_pane", "perform_action" }) do
          local answer = window[name]
          window[name] = function(...)
            gui.wait("window", name)
            return answer(...)
          end
        end
        -- WezTerm lists a window's tabs anew each time it is asked.
        local mux_window = window.mux_window()
        local tabs = mux_window.tabs()
        mux_window.tabs = function()
          local listed = {}
          for index, tab in ipairs(tabs) do listed[index] = tab end
          return listed
        end
        function window.open_tab(entry)
          local pane = pane_from_entry(entry)
          tabs[#tabs + 1] = { tab_id = function() return 1000 + pane:pane_id() end,
            panes = function() return { pane } end }
        end
        function window.close_tab(index) table.remove(tabs, index) end
        return window
      end
      function gui.send(window, extra)
        gui.tasks[#gui.tasks + 1] = { at = gui.ms, thread = coroutine.create(function()
          gui.event(window, extra)
        end) }
      end
      function gui.command(argv)
        gui.wait("command", argv)
        return acknowledging_answer(argv)
      end
      with_overrides({
        { wezterm, "read_dir", function(path)
          gui.wait("dir", tonumber(path:match("/panes/(%d+)/")))
          return wezterm.glob(path .. "/*.json")
        end },
      }, function() callback(gui) end)
    end)
  end

  --- Records what on_view_change is told, as "initial 20201" and so on.
  local function recorder(messages)
    return function(m)
      messages[#messages + 1] = m.kind .. " " .. (m.scope or m.previous_scope).address.pane_id
    end
  end

  --- A cost for "dir": what `slow` lists for the pane, in turn, else 1 ms.
  local function dir_cost(slow)
    return function(pane_id) return table.remove(slow[pane_id] or {}, 1) or 1 end
  end

  --- `count` tabs of one thinking pane each, from pane `first` on.
  local function thinking_tabs(first, count)
    local tabs = {}
    for index = 1, count do
      write_activity(first + index - 1, "thinking")
      tabs[index] = { first + index - 1 }
    end
    return tabs
  end

  test("a tab opened while its window is being read is shown at once and stays", function()
    local messages = {}
    with_waits({ auto_poll = true, on_view_change = recorder(messages) }, { dir = 5 }, function(gui)
      local spec = { tabs = thinking_tabs(20201, 10), focused = true, active_pane_id = 20201 }
      local window = gui.show(spec)
      gui.advance(1000)
      assert(#messages == 10, "precondition: every pane was delivered, got " .. #messages)
      gui.advance(20)
      assert(gui.reads[20201] == 2 and gui.reads[20210] == 1, "precondition: the second read is under way")
      write_activity(20220, "review")
      window.open_tab(20220)
      spec.active_pane_id = 20220
      gui.send(window)
      gui.advance(6)
      assert(gui.type(20220) == "review", "shown by its own event")
      gui.advance(100)
      assert(gui.reads[20210] == 2 and gui.type(20220) == "review", "and still, once that read has ended")
      gui.advance(2000)
      assert(table.concat(messages, ", ", 11) == "initial 20220",
        "got " .. table.concat(messages, ", ", 11))
    end)
  end)

  test("a tab whose review key is pressed while its window is being read keeps the flag", function()
    local options = { auto_poll = true, review_key = { key = "b", mods = "ALT" } }
    with_waits(options, { dir = 5 }, function(gui)
      local spec = { tabs = thinking_tabs(20231, 10), focused = true, active_pane_id = 20231 }
      local window = gui.show(spec)
      gui.advance(1020)
      assert(gui.reads[20231] == 2 and gui.reads[20240] == 1, "precondition: the second read is under way")
      write_activity(20250, "stop")
      window.open_tab(20250)
      spec.active_pane_id = 20250
      with_plugin_command(function(argv)
        write_activity(20250, "review")
        return applied_answer(argv)
      end, function()
        gui.config.keys[1].action(window, pane_from_entry(20250))
      end)
      assert(gui.type(20250) == "stop" and cached_view(20250, gui.instance).review,
        "precondition: the key shows what it wrote")
      gui.advance(100)
      assert(cached_view(20250, gui.instance), "the read under way listed the tabs before this one opened")
    end)
  end)

  test("a pane that changes identity while it is being read is shown under the new one alone", function()
    local messages, slow = {}, { [20261] = { 1, 50 } }
    with_waits({ auto_poll = true, on_view_change = recorder(messages) }, { dir = dir_cost(slow) }, function(gui)
      write_activity(20262, "review")
      write_activity(20261, "thinking")
      local pane = v2_pane(20260, seeded_wire(20261))
      local window = gui.show({ tabs = { { pane } }, focused = true, active_pane_id = pane })
      gui.advance(1002)
      assert(gui.reads[20261] == 2, "precondition: its second read is under way")
      pane.attention = seeded_wire(20262)
      gui.send(window)
      gui.advance(100)
      assert(gui.type(20262) == "review" and gui.type(20261) == nil)
      gui.advance(2000)
      assert(cached_view(20261, gui.instance) == nil)
      assert(table.concat(messages, ", ") == "initial 20261, scope_lost 20261, initial 20262",
        "got " .. table.concat(messages, ", "))

      -- And again, twice, the second time while the first is being read.
      write_activity(20263, "thinking")
      write_activity(20264, "review")
      slow[20263] = { 50 }
      pane.attention = seeded_wire(20263)
      gui.send(window)
      gui.advance(5)
      pane.attention = seeded_wire(20264)
      gui.send(window)
      gui.advance(100)
      assert(gui.type(20264) == "review" and gui.type(20263) == nil)
    end)
  end)

  test("of two reads of a pane under way, the one that started later is shown", function()
    local slow = { [20271] = { 1, 50 } }
    with_waits({ auto_poll = true, auto_clear = {} }, { dir = dir_cost(slow) }, function(gui)
      write_activity(20271, "thinking")
      local window = gui.show({ tabs = { { 20271 } }, focused = true, active_pane_id = 20271 })
      gui.advance(1005)
      write_activity(20271, "stop")
      gui.send(window)
      gui.advance(10)
      assert(gui.type(20271) == "stop", "precondition: the later read has ended")
      gui.advance(100)
      assert(gui.type(20271) == "stop", "the read from before the change ends last, and changes nothing")
    end)
  end)

  test("a read that began before an acknowledgement does not take it back", function()
    local slow = { [20275] = { 1, 50 } }
    with_waits({ auto_poll = true, auto_clear = {} }, { dir = dir_cost(slow) }, function(gui)
      local wire = materialize_v2_fixture(20275)
      local records = fixture_binding_dir(wire)
      write_json_path(records .. "/lifecycle.json", make_lifecycle_snapshot(read_lifecycle_fixture(), wire, 2))
      os.remove(records .. "/ack.json")
      local pane = v2_pane(20276, wire)
      local window = gui.show({ tabs = { { pane } }, focused = true, active_pane_id = pane })
      local function acknowledged()
        local view = pane_view(pane, gui.instance)
        return view.lifecycle.badge_acknowledgement ~= nil
      end
      gui.advance(1005)
      assert(not acknowledged(), "precondition: shown, not acknowledged")
      write_sample(records .. "/ack.json", "acknowledgement", { address = wire.address,
        target = SAMPLES.activity.target, activity_event_id = SAMPLES.activity.event_id })
      gui.send(window)
      gui.advance(10)
      assert(acknowledged(), "precondition: the later read has ended")
      gui.advance(100)
      assert(acknowledged())
    end)
  end)

  test("a full read that a later one overtakes reports nothing gone", function()
    local messages, slow = {}, { [20290] = { 200 } }
    with_waits({ auto_poll = false, on_view_change = recorder(messages) }, { dir = dir_cost(slow) }, function(gui)
      local window = gui.show({ tabs = thinking_tabs(20281, 10), focused = false })
      gui.send(window)
      gui.advance(20)
      write_activity(20299, "stop")
      window.open_tab(20299)
      gui.send(window, { fresh = true })
      gui.advance(100)
      assert(gui.type(20299) == "stop" and gui.reads[20290] == 2, "precondition: the later read has ended")
      gui.advance(1000)
      assert(gui.type(20299) == "stop")
      table.sort(messages)
      assert(#messages == 11 and messages[11] == "initial 20299", "got " .. table.concat(messages, ", "))
    end)
  end)

  test("a change that an overtaken read found first is still drawn", function()
    local slow = { [20292] = { 1, 200 } }
    with_waits({ auto_poll = false, auto_clear = {} }, { dir = dir_cost(slow) }, function(gui)
      write_activity(20291, "notify")
      write_activity(20292, "notify")
      local window = gui.show({ tabs = { { 20291 }, { 20292 } }, focused = true, active_pane_id = 20292 })
      gui.send(window)
      gui.advance(1000)
      local drawn = #window.actions
      write_activity(20291, "stop")
      gui.send(window)
      gui.advance(20)
      gui.send(window, { fresh = true })
      gui.advance(100)
      assert(gui.type(20291) == "stop" and #window.actions == drawn, "precondition: the later read has ended")
      gui.advance(1000)
      assert(#window.actions == drawn + 1, "got " .. #window.actions - drawn)
    end)
  end)

  test("an overtaken read does not count a domain's panes again", function()
    with_waits(by_events, { command = 1200 }, function(gui)
      gui.config.unix_domains = { { name = "late", socket_path = "/tmp/attention-late.sock" } }
      gui.load()
      write_activity(20295, "stop")
      local window = gui.show({ tabs = { { 20295 }, { { id = 20296, domain = "late" } } },
        focused = true, active_pane_id = 20295 })
      local published = 0
      with_override(wezterm, "background_child_process", function()
        published = published + 1
        return true
      end, function()
        with_plugin_command(gui.command, function()
          gui.send(window)
          gui.advance(500)
          window.open_tab({ id = 20297, domain = "late" })
          gui.advance(500)
          gui.send(window)
          gui.advance(1000)
          assert(published == 0, "precondition: one read has seen both panes")
          gui.send(window)
          gui.advance(1500)
        end)
      end)
      assert(published == 1, "two reads agree on two panes, whatever one from before says, got " .. published)
    end)
  end)

  test("reads that take longer than the interval still find a closed tab gone", function()
    with_waits(by_events, { dir = 30 }, function(gui)
      gui.config.status_update_interval = 100
      local window = gui.show({ tabs = thinking_tabs(20301, 10), focused = false })
      gui.send(window)
      gui.advance(400)
      assert(gui.type(20310) == "thinking")
      window.close_tab(10)
      for _ = 1, 40 do
        gui.send(window)
        gui.advance(20)
      end
      assert(gui.type(20310) == nil, "no read is overtaken before it can say so")
    end)
  end)

  --- How many full reads the plugin holds on to: the tables with
  --- `fetched_domains` that attention.poll reaches through upvalues and tables.
  local function held_reads(instance)
    local held, reached, queue = 0, { [wezterm] = true }, { instance.poll }
    local function reach(value)
      if (type(value) == "table" or type(value) == "function") and not reached[value] then
        reached[value] = true
        queue[#queue + 1] = value
      end
    end
    while #queue > 0 do
      local value = table.remove(queue)
      if type(value) == "table" then
        if rawget(value, "fetched_domains") then held = held + 1 end
        for key, field in next, value do
          reach(key)
          reach(field)
        end
      else
        for index = 1, debug.getinfo(value, "u").nups do
          local _, upvalue = debug.getupvalue(value, index)
          reach(upvalue)
        end
      end
    end
    return held
  end

  test("a closed pane nobody can yet call gone does not keep a full read in memory", function()
    with_gui(by_events, function(gui)
      -- A pane that never publishes: any closed one of its domain could be it.
      local silent = { id = 20520, domain = "elsewhere" }
      for id = 20521, 20525 do
        write_activity(id, "thinking")
        local pane = v2_pane(id, seeded_wire(id), { domain = "elsewhere" })
        gui.event(gui.show({ window_id = 20520, tabs = { { silent }, { pane } }, focused = false }))
        gui.pass(5000)
      end
      assert(gui.type(20521) == "thinking", "precondition: its absence is undecided")
      assert(held_reads(gui.instance) == 1, "the latest alone, got " .. held_reads(gui.instance))
    end)
  end)

  test("a full read that raises does not stop the ones after it", function()
    with_gui(by_events, function(gui)
      write_activity(20316, "thinking")
      local window = gui.show({ tabs = { { { id = 20315, domain = "unix", attention = "no identity" } }, { 20316 } } })
      with_override(wezterm, "log_error", function() error("the log is full", 0) end, function()
        assert(not pcall(gui.event, window), "precondition: the poll raises")
      end)
      assert(gui.type(20316) == nil)
      gui.pass(1000)
      gui.event(window)
      assert(gui.type(20316) == "thinking")
      drain_errors()
    end)
  end)

  test("events while a window is being read leave no callbacks behind", function()
    with_waits(by_plugin, { dir = 2, window = 1 }, function(gui)
      local tabs = thinking_tabs(20321, 40)
      write_activity(20360, "thinking", nil, nil, { ttl_ms = 1800000,
        written_at_unix_ns = string.format("%011d%09d", math.floor(gui.ms / 1000), 0) })
      local window = gui.show({ tabs = tabs, focused = true, active_pane_id = 20321 })
      gui.advance(1000)
      local started = gui.started
      for _ = 1, 300 do
        gui.send(window)
        gui.advance(100)
      end
      assert(gui.started <= started + 1, "WezTerm keeps every function given to call_after until a reload; got "
        .. gui.started - started .. " in 30 s")
    end)
  end)

  test("an activity is not acknowledged once the user has left its pane", function()
    for _, leave in ipairs({
      function(spec) spec.active_pane_id = 20372 end,
      function(spec) spec.focused = false end,
    }) do
      with_waits(by_events, { dir = 40, window = 1 }, function(gui)
        write_activity(20371, "thinking")
        write_activity(20372, "thinking")
        local spec = { tabs = { { 20371 }, { 20372 } }, focused = true, active_pane_id = 20371 }
        local window = gui.show(spec)
        gui.send(window)
        gui.advance(200)
        write_activity(20371, "stop")
        local spawned = with_plugin_command(gui.command, function()
          gui.send(window)
          gui.advance(20)
          leave(spec)
          gui.advance(100)
          assert(gui.type(20371) == "stop", "what the agent finished is still to be seen")
          gui.advance(1000)
          gui.send(window)
          gui.advance(200)
        end)
        assert(#spawned == 0 and gui.type(20371) == "stop", "got " .. #spawned)
        spec.focused, spec.active_pane_id = true, 20371
        spawned = with_plugin_command(gui.command, function()
          gui.send(window)
          gui.advance(100)
        end)
        assert(#spawned == 1 and gui.type(20371) == nil, "and is acknowledged once it was")
      end)
    end
  end)

  test("a window that loses focus while a command runs gets no key action", function()
    with_waits(by_events, { command = 200 }, function(gui)
      write_activity(20376, "stop")
      local spec = { tabs = { { 20376 } }, focused = true, active_pane_id = 20376 }
      local window = gui.show(spec)
      with_plugin_command(gui.command, function()
        gui.send(window)
        gui.advance(100)
        spec.focused = false
        gui.advance(200)
      end)
      assert(gui.type(20376) == nil and #window.actions == 0, "got " .. #window.actions)
    end)
  end)

  test("a pane that closes while a poll has it in hand is reported lost once, and forgotten", function()
    local messages = {}
    local options = { auto_poll = true, on_view_change = recorder(messages) }
    with_waits(options, { command = 300 }, function(gui)
      write_activity(20360, "thinking")
      write_activity(20361, "thinking")
      local window = gui.show({ tabs = { { 20360 }, { 20361 } }, focused = true, active_pane_id = 20361 })
      gui.advance(900)
      write_activity(20361, "stop")
      with_plugin_command(gui.command, function()
        gui.send(window)
        gui.advance(50)
        window.close_tab(2)
        gui.advance(300)
      end)
      table.sort(messages)
      assert(table.concat(messages, ", ") == "initial 20360, initial 20361, scope_lost 20361",
        "while its command ran, got " .. table.concat(messages, ", "))
      assert(cached_view(20361, gui.instance) == nil)
    end)

    for index = #messages, 1, -1 do messages[index] = nil end
    local slow = { [20362] = { 1, 50 }, [20363] = { 1, 50 } }
    with_waits(options, { dir = dir_cost(slow) }, function(gui)
      local written = string.format("%011d%09d", math.floor(gui.ms / 1000), 0)
      for _, id in ipairs({ 20362, 20363 }) do
        write_activity(id, "stop", nil, nil, { ttl_ms = 980, written_at_unix_ns = written })
      end
      local window = gui.show({ tabs = { { 20360 }, { 20362 }, { 20363 } }, focused = false })
      gui.advance(985)
      window.close_tab(3)
      window.close_tab(2)
      gui.advance(500)
      table.sort(messages)
      assert(table.concat(messages, ", ")
        == "initial 20360, initial 20362, initial 20363, scope_lost 20362, scope_lost 20363",
        "while expired ones were read, got " .. table.concat(messages, ", "))
      assert(cached_view(20362, gui.instance) == nil and cached_view(20363, gui.instance) == nil)
    end)
  end)

  --- Two panes whose marks have just expired, in a window out of focus, at a
  --- moment when the records of one are being read again. `waiting` is the entry
  --- of the other, whose turn comes next.
  local expired_id = 20640
  local function with_expired(options, callback)
    local slow, panes, socket = {}, {}, test_dir .. "/expired.sock"
    options = merge({ auto_poll = false, auto_clear = {} }, options)
    with_waits(options, { dir = dir_cost(slow) }, function(gui)
      gui.config.status_update_interval = 5000
      gui.config.unix_domains = { { name = "expired", socket_path = socket } }
      gui.load()
      with_plugin_command(function() return true, tab_source_response(socket, "c") end, function()
        gui.instance._internal.settle_domain_sources(mux_pane(1, { domain = "expired" }))
      end)
      for index = 1, 2 do
        expired_id = expired_id + 1
        local wire = wire_for(expired_id, internal.sha256(socket))
        wire.address.incarnation_id = hex64("c")
        seeded_wires[tostring(expired_id)] = wire
        write_activity(expired_id, "stop", nil, nil, { ttl_ms = 980,
          written_at_unix_ns = string.format("%011d%09d", math.floor(gui.ms / 1000), 0) })
        write_activity(expired_id, "review")
        panes[index] = { id = expired_id, domain = "expired", attention = wire }
        slow[expired_id] = { 1, 50 }
      end
      local spec = { tabs = { { panes[1] }, { panes[2] } }, focused = false }
      local window = gui.show(spec)
      gui.send(window)
      gui.advance(990)
      assert(gui.reads[panes[1].id] + gui.reads[panes[2].id] == 3, "precondition: one is being read")
      local waiting = gui.reads[panes[1].id] == 1 and panes[1] or panes[2]
      slow[waiting.id] = nil
      callback(gui, window, waiting, spec)
    end)
  end

  test("a pane that changes while another expired one is read is shown as it is now", function()
    local function restart(pane)
      pane.attention = copy_json(pane.attention)
      pane.attention.launch_id = "00000000-0000-4000-8000-000000000997"
      write_sample(fixture_pane_dir(pane.attention.address) .. "/claim.json", "claim",
        { address = pane.attention.address, launch_id = pane.attention.launch_id })
      return pane.attention.launch_id
    end
    local function let_go(pane)
      pane.attention, pane.published = nil, pane.attention.address.pane_id
    end
    -- The change is found by an event in that pane, or by a full read.
    for case, found in ipairs({ { restart }, { let_go }, { restart, { fresh = true } } }) do
      local messages = {}
      with_expired({ on_view_change = recorder(messages) }, function(gui, window, waiting, spec)
        local launch_id = found[1](waiting)
        spec.focused, spec.active_pane_id = true, waiting
        gui.send(window, found[2])
        gui.advance(200)
        local view = cached_view(waiting.id, gui.instance)
        assert(view and view.launch_id == launch_id, "case " .. case .. " shows the launch that ended")
        local lost = 0
        for _, message in ipairs(messages) do
          if message == "scope_lost " .. waiting.id then lost = lost + 1 end
        end
        assert(lost == 1, "case " .. case .. ": only that launch is lost, got " .. lost)
      end)
    end
  end)

  test("a pane a key press finds under another identity is not read for its expired mark", function()
    with_expired({ review_key = { key = "b", mods = "ALT" } }, function(gui, window, waiting)
      write_activity(20653, "thinking")
      waiting.attention = seeded_wire(20653)
      with_plugin_command(nil, function()
        gui.config.keys[#gui.config.keys].action(window, pane_from_entry(waiting))
      end)
      assert(cached_view(waiting.id, gui.instance) == nil, "precondition: the key drops what the pane was")
      gui.advance(200)
      assert(cached_view(waiting.id, gui.instance) == nil, "and it stays dropped")
    end)
  end)

  test("a window that is hidden while an expired pane is read is left alone", function()
    with_expired({}, function(gui, _, waiting)
      gui.windows = {}
      gui.event(gui.show({ tabs = {} }))
      gui.advance(200)
      assert(gui.reads[waiting.id] == 1, "its panes are read when it is shown again")
    end)
  end)

  test("a domain that goes while a poll has its pane in hand is reported lost once", function()
    local messages = {}
    with_waits({ auto_poll = true, on_view_change = recorder(messages) }, { command = 300 }, function(gui)
      write_activity(20365, "thinking")
      local window = gui.show({ tabs = { { 20365 } }, focused = true, active_pane_id = 20365 })
      gui.advance(900)
      write_activity(20365, "stop")
      with_plugin_command(gui.command, function()
        gui.send(window)
        gui.advance(50)
        window.close_tab(1)
        gui.advance(2000)
      end)
      assert(table.concat(messages, ", ") == "initial 20365, scope_lost 20365",
        "got " .. table.concat(messages, ", "))
    end)
  end)

  test("a redraw through a pane that has closed does not switch redraws off", function()
    with_gui(by_events, function(gui)
      write_activity(20378, "thinking")
      local spec = { tabs = { { 20378 } }, focused = true, action_error = "pane id 20379 is not valid" }
      local window = gui.show(spec)
      gui.event(window, { active_pane = mux_pane(20379, { unresolvable = true }) })
      assert(window.action_calls == 1 and #window.actions == 0, "precondition: the action failed")
      spec.action_error = nil
      write_activity(20378, "stop")
      gui.event(window, { fresh = true, active_pane = mux_pane(20378) })
      assert(#window.actions == 1, "got " .. #window.actions)
    end)
  end)

  test("what an agent writes while its activity is acknowledged shows when the command ends", function()
    with_waits(by_events, { command = 2500 }, function(gui)
      write_activity(20381, "stop")
      local window = gui.show({ tabs = { { 20381 } }, focused = true, active_pane_id = 20381 })
      with_plugin_command(gui.command, function()
        gui.send(window)
        gui.advance(2000)
        write_activity(20381, "thinking", nil, nil, { ttl_ms = 60000,
          written_at_unix_ns = string.format("%011d%09d", math.floor(gui.ms / 1000), 0) })
        gui.advance(600)
      end)
      assert(gui.type(20381) == "thinking", "got " .. tostring(gui.type(20381)))
    end)
  end)

  test("a callback that waits is told of changes in their order", function()
    local told, telling, wait = {}, false, nil
    local slow = { [20386] = { 1, 30 }, [20387] = { 10 }, [20388] = { 10 } }
    with_waits({ auto_poll = false, on_view_change = function(m)
      told[#told + 1] = m.scope.address.pane_id .. " " .. m.view.type
      assert(not telling, "one at a time")
      telling = true
      wait("callback")
      telling = false
    end }, { callback = 20, dir = dir_cost(slow) }, function(gui)
      wait = gui.wait
      local window = gui.show({ tabs = thinking_tabs(20386, 3), focused = true, active_pane_id = 20386 })
      gui.send(window)
      gui.advance(5)
      write_activity(20386, "review")
      gui.send(window)
      gui.advance(18)
      assert(#told == 1, "precondition: the first message is being taken in, got " .. #told)
      gui.advance(1500)
      assert(#told == 4 and told[4] == "20386 review", "got " .. table.concat(told, ", "))
    end)
  end)

  test("a poll that comes while a callback waits is not lost", function()
    local wait
    with_waits({ auto_poll = false, on_view_change = function() wait("callback") end },
      { callback = 300 }, function(gui)
        wait = gui.wait
        local spec = { tabs = thinking_tabs(20441, 2), focused = true, active_pane_id = 20441 }
        local window = gui.show(spec)
        gui.send(window)
        gui.advance(50)
        write_activity(20442, "review")
        spec.active_pane_id = 20442
        gui.send(window)
        gui.advance(50)
        assert(gui.type(20442) == "review", "got " .. tostring(gui.type(20442)))
        gui.advance(2000)
      end)
  end)

  test("a poll ends while changes come faster than a callback that waits takes them", function()
    local told, wait = {}, nil
    with_waits({ auto_poll = true, on_view_change = function(m)
      told[m.scope.address.pane_id] = m.view.type
      wait("callback")
    end }, { callback = 500 }, function(gui)
      wait = gui.wait
      local window = gui.show({ tabs = thinking_tabs(20451, 6), focused = false })
      gui.advance(5000)
      for pane_id = 20451, 20456 do write_activity(pane_id, "stop") end
      gui.send(window, { fresh = true })
      local event = gui.tasks[#gui.tasks].thread
      for second = 1, 20 do
        for pane_id = 20451, 20456 do write_activity(pane_id, second % 2 == 0 and "thinking" or "notify") end
        gui.advance(1000)
      end
      assert(coroutine.status(event) == "dead", "WezTerm sends the window no other event until this one ends")
      for pane_id = 20451, 20456 do write_activity(pane_id, "stop") end
      gui.advance(10000)
      for pane_id = 20451, 20456 do
        assert(told[tostring(pane_id)] == "stop", "and the last change is told, got " .. tostring(told[tostring(pane_id)]))
      end
    end)
  end)

  test("a callback that never returns does not stop the reads", function()
    local calls, wait = 0, nil
    with_waits({ auto_poll = true, on_view_change = function() calls = calls + 1; wait("callback") end },
      { callback = 1e9 }, function(gui)
        wait = gui.wait
        gui.show({ tabs = thinking_tabs(20461, 2), focused = false })
        gui.advance(100000)
        write_activity(20462, "review")
        gui.advance(62000)
        assert(calls == 1 and gui.type(20462) == "review", "got " .. calls .. ", " .. tostring(gui.type(20462)))
      end)
  end)

  test("what a poll read while a callback waited is told without another event", function()
    local told, wait = {}, nil
    with_waits({ auto_poll = false, on_view_change = function(m)
      told[m.scope.address.pane_id] = m.view.type
      wait("callback")
    end }, { callback = 400 }, function(gui)
      wait = gui.wait
      local first = gui.show({ tabs = thinking_tabs(20491, 1), focused = false })
      local second = gui.show({ tabs = thinking_tabs(20492, 1), focused = false })
      gui.send(first)
      gui.advance(5000)
      gui.send(second)
      gui.advance(5000)
      write_activity(20491, "stop")
      gui.send(first)
      gui.advance(100)
      write_activity(20492, "stop")
      gui.send(second)
      gui.advance(100)
      assert(gui.type(20492) == "stop" and told["20492"] == "thinking", "precondition: read, and not told")
      gui.advance(5000)
      assert(told["20492"] == "stop", "got " .. tostring(told["20492"]))
    end)
  end)

  test("a full read that takes minutes ends and says what is gone", function()
    local messages = {}
    with_waits({ auto_poll = true, on_view_change = recorder(messages) }, { dir = 6500 }, function(gui)
      local window = gui.show({ tabs = thinking_tabs(20501, 10), focused = false })
      gui.advance(200000)
      assert(#messages == 10, "each pane is told, got " .. #messages)
      window.close_tab(10)
      gui.advance(600000)
      assert(messages[11] == "scope_lost 20510" and #messages == 11, "got " .. table.concat(messages, ", ", 11))
    end)
  end)

  test("a pane that gives another pane's identity back does not lose it for the other", function()
    local messages = {}
    with_gui({ auto_poll = false, on_view_change = recorder(messages) }, function(gui)
      write_activity(20511, "thinking")
      write_activity(20512, "thinking")
      local copier = v2_pane(20514, seeded_wire(20512))
      local window = gui.show({ tabs = { { 20511 }, { copier } }, focused = true, active_pane_id = copier })
      local function read() gui.pass(1000); gui.event(window) end
      read()
      copier.attention = seeded_wire(20511)
      read()
      local told = #messages
      copier.attention = seeded_wire(20512)
      gui.pass(100)
      gui.event(window)
      assert(gui.type(20511) == "thinking", "the other pane keeps its mark")
      read()
      for index = told + 1, #messages do
        assert(messages[index] ~= "scope_lost 20511", "it is still open")
      end
      table.remove(window.mux_window().tabs(), 1)
      read()
      assert(gui.type(20511) == nil and messages[#messages] == "scope_lost 20511", "and is forgotten once it closes")
    end)
  end)

  test("a folder that never answers costs its window one minute of reads", function()
    local hung = false
    with_waits(by_plugin, { dir = function(pane_id)
      if pane_id ~= 20472 or hung then return 1 end
      hung = true
      return 1e9
    end }, function(gui)
      gui.show({ tabs = thinking_tabs(20471, 3), focused = false })
      gui.advance(1000)
      write_activity(20473, "notify")
      gui.advance(50000)
      assert(hung and gui.type(20473) == nil, "precondition: the read is still under way")
      gui.advance(75000)
      assert(gui.type(20473) == "notify", "got " .. tostring(gui.type(20473)))
    end)
  end)

  test("two panes that say they are the same one are redrawn when it changes", function()
    with_gui(by_events, function(gui)
      write_activity(20481, "thinking")
      local wire = seeded_wire(20481)
      local window = gui.show({ tabs = { { 20480 }, { { id = 20482, domain = "unix", attention = wire } },
        { { id = 20483, domain = "unix", attention = wire } } }, focused = true, active_pane_id = 20480 })
      gui.event(window, { fresh = true, active_pane = mux_pane(20480) })
      local before = #window.actions
      write_activity(20481, "notify")
      gui.event(window, { fresh = true, active_pane = mux_pane(20480) })
      assert(gui.type(20481) == "notify" and #window.actions == before + 1, "got " .. #window.actions - before)
    end)
  end)

  test("a read that takes nearly an interval is followed by as long without one", function()
    with_waits(by_plugin, { dir = 90 }, function(gui)
      gui.show({ tabs = thinking_tabs(20531, 10), focused = false })
      gui.advance(17900)
      assert(gui.reads[20531] == 10, "one read in 1.8 s, got " .. gui.reads[20531] .. " in 17.9 s")
    end)
  end)

  test("a window is read on time however long the others take", function()
    with_waits(by_plugin, { dir = 20 }, function(gui)
      gui.show({ tabs = thinking_tabs(20391, 10), focused = false })
      gui.show({ tabs = thinking_tabs(20401, 10), focused = false })
      gui.advance(10100)
      assert(gui.reads[20391] == 11, "once in each of 10 intervals and at the start, got " .. gui.reads[20391])
    end)
  end)

  test("a window that comes due while another is read does not wait another interval", function()
    with_waits(by_plugin, { dir = function(id) return id == 20545 and 0 or 20 end }, function(gui)
      write_activity(20545, "thinking")
      local window = gui.show({ tabs = { { 20545 } }, focused = false })
      gui.show({ tabs = thinking_tabs(20551, 10), focused = false })
      gui.advance(100)
      gui.send(window, { fresh = true })
      gui.advance(1000)
      assert(gui.reads[20545] == 2 and gui.reads[20551] == 2, "precondition: due while the other is read")
      gui.advance(400)
      assert(gui.reads[20545] == 3, "got " .. gui.reads[20545])
    end)
  end)

  test("a clock set back while a window is read does not stop the timer", function()
    with_waits(by_plugin, { dir = function(id) return id == 20571 and 0 or 20 end }, function(gui)
      local behind = 0
      local time = { call_after = wezterm.time.call_after, now = function()
        local ms = gui.ms - behind
        return { format_utc = function()
          return string.format("%d%09d", math.floor(ms / 1000), ms % 1000 * 1000000)
        end }
      end }
      with_override(wezterm, "time", time, function()
        write_activity(20571, "thinking")
        local window = gui.show({ tabs = { { 20571 } }, focused = false })
        gui.show({ tabs = thinking_tabs(20581, 10), focused = false })
        gui.advance(100)
        gui.send(window, { fresh = true })
        gui.advance(1000)
        assert(gui.reads[20571] == 2 and gui.reads[20581] == 2, "precondition: the other window is being read")
        behind = 1200
        write_activity(20571, "notify")
        gui.advance(1000)
        assert(gui.type(20571) == "notify", "got " .. tostring(gui.type(20571)))
      end)
    end)
  end)

  test("a window that closes while it is being read is left alone", function()
    local messages = {}
    with_waits({ auto_poll = true, on_view_change = recorder(messages) }, { dir = 5 }, function(gui)
      local window = gui.show({ tabs = thinking_tabs(20411, 4), focused = true, active_pane_id = 20411 })
      gui.advance(10)
      window.is_focused = function() error("receiving on an empty and closed channel") end
      gui.windows = {}
      gui.advance(100)
      assert(#messages == 0, "got " .. table.concat(messages, ", "))
    end)
  end)

  test("a window that is hidden while an event asks for its focus is left alone", function()
    with_waits(by_events, { window = 20 }, function(gui)
      write_activity(20418, "thinking")
      local window = gui.show({ tabs = { { 20418 } }, focused = true, active_pane_id = 20418 })
      gui.send(window)
      gui.advance(200)
      gui.send(window)
      gui.advance(5)
      gui.windows = {}
      gui.send(gui.show({ tabs = {} }))
      gui.advance(200)
      assert(gui.reads[20418] == 1, "its next full read is when it is shown again, got " .. gui.reads[20418])
    end)
  end)

  test("the interval is read from the userdata an old config_builder returns", function()
    with_gui(by_events, function(gui)
      write_activity(20416, "thinking")
      local fields = { status_update_interval = 1500 }
      local builder = newproxy(true)
      getmetatable(builder).__index = fields
      getmetatable(builder).__newindex = fields
      gui.config = builder
      gui.load()
      local window = gui.show({ tabs = { { 20416 } } })
      gui.event(window)
      gui.pass(1499)
      gui.event(window)
      assert(gui.reads[20416] == 1)
      gui.pass(1)
      gui.event(window)
      assert(gui.reads[20416] == 2)
    end)
  end)

  test("tabs on another machine stay current when the interval is longer than a fetch's memory", function()
    local wire = write_remote_pane(20421, "thinking")
    local late = write_remote_pane(20422, "thinking")
    with_remote_plugin(function(instance, harness)
      harness.config.status_update_interval = 20000
      local window = window_double({ tabs = { { { id = 20420, domain = "local" } },
        { work_pane(20423, wire) }, { work_pane(20424, late) } },
        focused = true, active_pane_id = { id = 20420, domain = "local" } })
      with_override(wezterm, "time", { now = function()
        return { format_utc = function() return string.format("%d%09d", harness.clock, 0) end }
      end }, function()
        local function run(seconds)
          for _ = 1, seconds do
            instance.poll(window, { call_after = harness.call_after })
            harness.fetch()
            harness.advance(1)
          end
        end
        run(41)
        assert(pane_view(work_pane(20423, wire), instance).type == "thinking")
        write_remote_pane(20421, "notify")
        write_remote_pane(20422, "notify")
        run(21)
        for _, pane in ipairs({ work_pane(20423, wire), work_pane(20424, late) }) do
          local view = pane_view(pane, instance)
          assert(view and view.type == "notify", "got " .. tostring(view and view.type))
        end
      end)
    end)
  end)

  test("tabs of another machine stay current in each window that shows it", function()
    local first = write_remote_pane(20425, "thinking")
    local second = write_remote_pane(20426, "thinking")
    with_remote_plugin(function(instance, harness)
      harness.config.status_update_interval = 20000
      local windows = {
        window_double({ tabs = { { work_pane(20427, first) } }, focused = false }),
        window_double({ tabs = { { work_pane(20428, second) } }, focused = false }),
      }
      with_override(wezterm, "time", { now = function()
        return { format_utc = function() return string.format("%d%09d", harness.clock, 0) end }
      end }, function()
        for _ = 1, 63 do
          for _, window in ipairs(windows) do instance.poll(window, { call_after = harness.call_after }) end
          harness.fetch()
          harness.advance(1)
        end
        for _, pane in ipairs({ work_pane(20427, first), work_pane(20428, second) }) do
          local view = pane_view(pane, instance)
          assert(view and view.type == "thinking", "got " .. tostring(view and view.type))
        end
      end)
    end)
  end)

  test("a fetch asks for the launch its own window found, not another window's older one", function()
    local before = write_remote_pane(20433, "thinking")
    local now = copy_json(before)
    now.launch_id = "00000000-0000-4000-8000-000000000998"
    with_remote_plugin(function(instance, harness)
      harness.config.status_update_interval = 60000
      for _, pane in ipairs({ work_pane(20434, before), work_pane(20435, now) }) do
        instance.poll(window_double({ tabs = { { pane } }, focused = false }), { call_after = harness.call_after })
        harness.fetch()
        harness.advance(3)
      end
      local command = table.concat(harness.commands[#harness.commands], " ")
      assert(command:find(now.launch_id, 1, true), "asked for the launch that ended")
    end)
  end)

  test("a tab kept as it was while its machine is asked again leaves no callbacks behind", function()
    local wire = write_remote_pane(20431, "thinking")
    with_remote_plugin(function(instance, harness)
      harness.clock = 1790000000
      write_sample(remote_state .. fixture_binding_dir(wire):sub(#test_dir + 1) .. "/activity.json", "activity", {
        address = wire.address, type = "thinking", event_id = next_event_id(), ttl_ms = 20000,
        written_at_unix_ns = string.format("%011d%09d", harness.clock, 0) })
      local pane = work_pane(20430, wire)
      local window = pane_window(pane)
      with_override(wezterm, "time", { call_after = harness.call_after, now = function()
        return { format_utc = function() return string.format("%d%09d", harness.clock, 0) end }
      end }, function()
        for _ = 1, 3 do
          instance.poll(window, { fresh = true })
          harness.fetch()
          harness.advance(3)
        end
        assert(pane_view(pane, instance).type == "thinking", "precondition: read from its machine")
        harness.scheduled = {}
        -- The agent starts again, and no fetch has read the new launch when
        -- what the old one showed runs out.
        pane.attention = copy_json(wire)
        pane.attention.launch_id = "00000000-0000-4000-8000-000000000999"
        window = pane_window(pane)
        harness.advance(20)
        instance.poll(window, { fresh = true })
        assert(#harness.scheduled == 1, "the fetch alone, got " .. #harness.scheduled)
      end)
    end)
  end)
end

-- ── The command's version at config load ─────────────────────────────────────

local BUILD, REBUILD = "⚠ build attention · ", "⚠ rebuild attention · "

--- A copy of the plugin with no command, whose manifest names `version`, or
--- 1.10.2 when none is given.
local function versioned_plugin_copy(version)
  local root = unbuilt_plugin_copy()
  local path = root .. "/protocol/v2.json"
  local manifest, replaced = read_path(path):gsub('"writer_version": "[%d.]+"',
    '"writer_version": "' .. (version or "1.10.2") .. '"')
  assert(replaced == 1, "the manifest names its version once, got " .. replaced)
  write_file(path, manifest)
  return root
end

--- Load the plugin in `root` as a config load does. Returns the instance, a
--- function that gives the warning its focused tab draws ("" for none), and
--- what the load logged as warnings. The tab carries a check: a tab with no
--- mark of its own is published from a second drawing whatever it shows, which
--- hides a warning that leaks into the published order.
local function load_copy(root, options)
  local instance = dofile(root .. "/plugin/init.lua")
  instance.apply_to_config({}, merge({ auto_poll = false, dir = test_dir, review_key = false }, options))
  local draw = latest_handler("format-tab-title")
  write_activity(7912, "stop")
  poll_win(pane_window(7912), nil, instance)
  local function drawn_warning()
    local text = rendered_text(draw_single(7910, 7911, { 7912 }, { is_active = true }, draw))
    return assert(text:match("^ 1: " .. MARK.stop .. " (.*)pane%-7912 $"), "unexpected title " .. text)
  end
  return instance, drawn_warning, table.concat(drain_warnings(), "\n")
end

test_cases({
  { name = "version check: an older patch", answer = "attention 1.10.1 (0123456789ab)\n", drawn = REBUILD, log = "is 1.10.1, older" },
  -- 9 is less than 10 as a number and greater as text.
  { name = "version check: an older minor version", answer = "attention 1.9.9 (0123456789ab)\n", drawn = REBUILD, log = "is 1.9.9, older" },
  { name = "version check: an older major version", answer = "attention 0.99.99 (unknown)\n", drawn = REBUILD, log = "is 0.99.99, older" },
  { name = "version check: the same version", answer = "attention 1.10.2 (0123456789ab)\n", drawn = "" },
  { name = "version check: the same version from another commit", answer = "attention 1.10.2 (ba9876543210-dirty)\n", drawn = "" },
  { name = "version check: a newer patch", answer = "attention 1.10.10 (0123456789ab)\n", drawn = "" },
  { name = "version check: a newer minor version", answer = "attention 1.11.0 (0123456789ab)\n", drawn = "" },
  { name = "version check: a newer major version", answer = "attention 2.0.0 (0123456789ab)\n", drawn = "" },
  { name = "version check: no version file", answer = nil, drawn = REBUILD, log = "no version that can be read" },
  { name = "version check: an empty version file", answer = "", drawn = REBUILD, log = "no version that can be read" },
  { name = "version check: a version file with two numbers", answer = "attention 1.10 (0123456789ab)\n", drawn = REBUILD,
    log = "no version that can be read" },
  { name = "version check: a version file with four numbers", answer = "attention 1.10.2.1\n", drawn = REBUILD,
    log = "no version that can be read" },
  { name = "version check: a version file that names another program", answer = "other 1.10.2\n", drawn = REBUILD,
    log = "no version that can be read" },
  { name = "version check: a version file of raw bytes", answer = "\0\255\27[31m" .. string.rep("\1", 4096), drawn = REBUILD,
    log = "no version that can be read" },
  { name = "version check: a directory where the version file goes", directory = true, drawn = REBUILD,
    log = "no version that can be read" },
  { name = "version check: a manifest whose own version is not one", version = "next", answer = nil, drawn = "" },
}, function(case)
  local root = versioned_plugin_copy(case.version)
  install_writer(root, case.answer)
  if case.directory then mkdir_p(root .. "/libexec/attention-rs.version") end
  os.remove(tab_order_path(7910))
  local _, drawn_warning, logged
  local started = with_plugin_command(nil, function() _, drawn_warning, logged = load_copy(root) end)
  assert(#started == 0, "the version is read, never asked for")
  assert(drawn_warning() == case.drawn, "expected '" .. case.drawn .. "', got '" .. drawn_warning() .. "'")
  if case.log then
    assert(logged:find(case.log, 1, true) and logged:find(root, 1, true)
        and logged:find("scripts/install-cli.sh", 1, true),
      "the log says what is old and how to replace it, got " .. logged)
    assert(not logged:find("[%z\1-\9\11-\31]"), "the log never repeats what the file holds")
  else
    assert(logged == "", "nothing to log, got " .. logged)
  end
  local published = assert(read_tab_order(7910), "the drawn window should be published")
  assert(published.tabs[1].text == " 1: " .. MARK.stop .. " pane-7912 ",
    "the published order leaves the warning out, got " .. published.tabs[1].text)
end)

test("a missing command is drawn on the focused tab alone, and never published", function()
  os.remove(tab_order_path(7910))
  local _, drawn_warning = load_copy(versioned_plugin_copy())
  assert(drawn_warning() == BUILD, "got '" .. drawn_warning() .. "'")
  local published = assert(read_tab_order(7910), "the drawn window should be published")
  assert(published.tabs[1].text == " 1: " .. MARK.stop .. " pane-7912 ", "got " .. published.tabs[1].text)
  local unfocused = rendered_text(draw_single(7913, 7914, { 7915 }, nil, latest_handler("format-tab-title")))
  assert(unfocused == " 1: pane-7915 ", "only the focused tab does, got " .. unfocused)
end)

test("a config reload after a build clears the warning, and the build alone does not", function()
  local root = versioned_plugin_copy()
  local _, missing = load_copy(root)
  install_writer(root, "attention 1.9.0 (0123456789ab)\n")
  assert(missing() == BUILD, "a loaded config keeps what it found, got '" .. missing() .. "'")
  local _, old = load_copy(root)
  assert(old() == REBUILD, "got '" .. old() .. "'")
  install_writer(root, "attention 1.10.2 (0123456789ab)\n")
  assert(old() == REBUILD, "a loaded config keeps what it found, got '" .. old() .. "'")
  local _, current = load_copy(root)
  assert(current() == "", "got '" .. current() .. "'")
end)

test("an old command that answers keeps its warning", function()
  local root = versioned_plugin_copy()
  install_writer(root, "attention 1.9.0 (0123456789ab)\n")
  local instance, drawn_warning = load_copy(root)
  write_activity(7916, "notify")
  local answered = with_plugin_command(acknowledging_answer, function()
    poll_win(pane_window(7916, true), nil, instance)
  end)
  assert(#answered == 1 and instance._writer_outdated == false,
    "precondition: the command ran and answered")
  assert(drawn_warning() == REBUILD, "got '" .. drawn_warning() .. "'")
end)

test("a command in a clone of its own is compared with the plugin that loads it", function()
  local root = versioned_plugin_copy()
  local clone = test_dir .. "/own-clone"
  install_writer(clone, "attention 1.10.1 (0123456789ab)\n")
  local _, old, logged = load_copy(root, { integration_root = clone })
  assert(old() == REBUILD, "got '" .. old() .. "'")
  assert(logged:find("attention command in " .. clone .. " is 1.10.1", 1, true)
      and logged:find("Update that clone", 1, true),
    "building an old clone again changes nothing, so the log says to update it, got " .. logged)
  install_writer(clone, "attention 1.11.0 (0123456789ab)\n")
  local _, newer = load_copy(root, { integration_root = clone })
  assert(newer() == "", "a clone ahead of the plugin is not old, got '" .. newer() .. "'")
  install_writer(clone, nil)
  local _, unversioned, unversioned_log = load_copy(root, { integration_root = clone })
  assert(unversioned() == "",
    "a clone at a release that writes no version file cannot clear it, got '" .. unversioned() .. "'")
  assert(unversioned_log:find("has no version that can be read", 1, true),
    "the log still says it, got " .. unversioned_log)
end)

test("a GUI that reads other machines is not told to build a command here", function()
  local root = versioned_plugin_copy()
  local options = { remote_domains = { far = { command = { "ssh", "far" }, socket = "/far.sock" } } }
  local _, missing, logged = load_copy(root, options)
  assert(missing() == "", "got '" .. missing() .. "'")
  assert(logged:find("libexec/attention-rs is missing", 1, true), "the log still names it, got " .. logged)
  install_writer(root, "attention 1.10.1 (0123456789ab)\n")
  local _, old = load_copy(root, options)
  assert(old() == REBUILD, "a command built here is one in use, got '" .. old() .. "'")
end)

test("a setup where no build would help draws no warning", function()
  local root = versioned_plugin_copy()
  local _, relative = load_copy(root, { integration_root = "clones/attention" })
  assert_errors_contain("v2 integration root is unavailable", 1)
  assert(relative() == "", "a root that is not a path, got '" .. relative() .. "'")
  with_overrides({
    { package, "config", "\\\n;\n?\n!\n-\n" },
    -- cmd.exe's commands mean nothing to this shell.
    { os, "execute", function() return 0 end },
  }, function()
    local _, windows = load_copy(root)
    assert(windows() == "", "the command does not build on Windows, got '" .. windows() .. "'")
  end)
end)

-- Exporting WEZTERM_ATTENTION_ROOT tells producers to invoke this checkout's shim;
-- doing so before the writer binary exists would make every hook fail.
test("the v2 root is exported only once the writer it selects is installed", function()
  local root = test_dir .. "/integration-root"
  mkdir_p(root .. "/bin")
  mkdir_p(root .. "/libexec")
  write_file(root .. "/bin/attention", "#!/bin/sh\nexit 3\n")
  drain_errors()
  local _, unbuilt_config = load_test_plugin({ integration_root = root })
  local unbuilt_env = unbuilt_config.set_environment_variables or {}
  assert(unbuilt_env.WEZTERM_ATTENTION_ROOT == nil,
    "a checkout with no writer must not claim the v2 root")
  assert(unbuilt_env.WEZTERM_ATTENTION_DIR == test_dir,
    "the state directory is exported all the same")
  assert(#drain_errors() == 0,
    "a checkout not yet built is named as a warning, not reported as a fault")

  write_file(root .. "/libexec/attention-rs", "#!/bin/sh\nexit 0\n")
  local _, built_config = load_test_plugin({ integration_root = root })
  assert((built_config.set_environment_variables or {}).WEZTERM_ATTENTION_ROOT == root,
    "an installed writer must be selected")
  assert(#drain_errors() == 0, "an installed writer must log nothing")
end)

local function mux_pane_spec(id, extra)
  return merge({ id = id, domain = "mux" }, extra)
end

local function build_tab_entry(spec)
  local kind = spec[1]
  if kind == "gone" then return gone_tab(spec[2]) end
  if kind == "panes" then return mux_tab(spec[2], spec[3]) end
  if kind == "local" then return mux_tab(spec[2], { { id = spec[3], domain = "local" } }) end
  if kind == "wire" then
    return mux_tab(spec[2], { mux_pane_spec(spec[3], { attention = seeded_wire(spec[4]) }) })
  end
  if kind == "published" then
    return mux_tab(spec[2], { mux_pane_spec(spec[3], { published = spec[4] }) })
  end
  if kind == "unidentified" then return mux_tab(spec[2], { mux_pane_spec(spec[3]) }) end
  if kind == "unresolvable" then
    return mux_tab(spec[2], { { id = spec[3], unresolvable = true } })
  end
  if kind == "seeded_v2" then
    return mux_tab(spec[2], { v2_pane(spec[3], seeded_wire(spec[3])) })
  end
  if kind == "materialized_v2" then
    return mux_tab(spec[2], { v2_pane(spec[3], materialize_v2_fixture(spec[4])) })
  end
  error("unknown tab entry kind: " .. tostring(kind))
end

local function build_tabs(specs, anchor)
  local tabs = {}
  if anchor then tabs[1] = build_tab_entry({ "local", anchor[1], anchor[2] }) end
  for _, spec in ipairs(specs) do tabs[#tabs + 1] = build_tab_entry(spec) end
  return tabs
end

test_cases({
  -- Reuse one window id across polls so the absence check compares against prior ticks.
  -- Protection lasts only while the tab stays listed; once WezTerm drops it, absent panes retire.
  { name = "a tab that vanishes mid-poll costs neither the later tabs nor what they show",
    window = 7700, seed = { { 7701, "stop" }, { 7702, "notify" } },
    ticks = {
      { { { "panes", 61, { 7701 } }, { "panes", 62, { 7702 } } },
        { [7701] = "stop", [7702] = "notify" } },
      { { { "gone", 62 }, { "panes", 61, { 7701 } } },
        { [7701] = "notify", [7702] = "notify" },
        write = { 7701, "notify" }, use_pcall = true },
      { { { "panes", 61, { 7701 } } }, { [7702] = ABSENT } },
    } },
  -- WezTerm tracks window tabs separately from mux drops and defers pruning during activity,
  -- so an unreadable tab can persist across ticks and could have received a moved pane.
  { name = "an unreadable tab defers retiring its panes, and answering releases it",
    window = 7800, seed = { { 7801, "stop" }, { 7802, "notify" }, { 7803, "stop" } },
    ticks = {
      { { { "panes", 81, { 7801, 7803 } }, { "panes", 82, { 7802 } } }, { [7803] = "stop" } },
      { { { "gone", 82 }, { "panes", 81, { 7801 } } }, { [7802] = "notify", [7803] = "stop" } },
      { { { "panes", 81, { 7801 } } }, { [7803] = ABSENT } },
    } },
  { name = "a remembered domain keeps what a pane showed but cannot retire it",
    window = 7600, seed = { { 7601, "stop" }, { 7602, "notify" } },
    ticks = {
      { { { "panes", 61, { 7601 } }, { "panes", 62, { 7602 } } }, { [7602] = "notify" } },
      { { { "gone", 61 }, { "panes", 62, {} } }, { [7602] = "notify" } },
      { { { "panes", 62, { 7601 } } }, { [7602] = ABSENT } },
    } },
  -- Reattached mux panes briefly appear with a fresh local id and no WEZTERM_ATTENTION;
  -- treating them as proof the domain returned would delete records (including review flags).
  { name = "an unresolved pane on a domain is not proof an identity there is gone",
    window = 4200, anchor = { 421, 900 }, seed = { { 8842, "stop" } },
    ticks = {
      { { { "wire", 422, 8700, 8842 } }, { [8842] = "stop" } },
      { {}, { [8842] = "stop" } },
      { { { "unidentified", 422, 8701 } }, { [8842] = "stop" } },
      { { { "published", 422, 8702, 8843 } }, { [8842] = ABSENT } },
    } },
  -- Tab 442 stops answering while sibling keeps the domain present; uncertainty must persist.
  { name = "identity uncertainty survives the tab that raised it going quiet",
    window = 4400, anchor = { 441, 910 }, seed = { { 8844, "stop" } },
    ticks = {
      { { { "wire", 442, 8704, 8844 } }, { [8844] = "stop" } },
      { {}, { [8844] = "stop" } },
      { { { "unidentified", 442, 8705 }, { "published", 443, 703, 8845 } }, { [8844] = "stop" } },
      { { { "gone", 442 }, { "published", 443, 703, 8845 } }, { [8844] = "stop" } },
      { { { "published", 443, 703, 8845 } }, { [8844] = ABSENT } },
    } },
  -- First-read failure has no prior membership to bound it, blocking absence across the window.
  { name = "a tab nobody has ever read bounds nothing, so it settles nothing",
    window = 4800, anchor = { 481, 920 }, seed = { { 48, "stop" } },
    ticks = {
      { { { "wire", 482, 707, 48 } }, { [48] = "stop" } },
      { {}, { [48] = "stop" } },
      { { { "gone", 484 }, { "published", 483, 706, 49 } }, { [48] = "stop" } },
      { { { "gone", 484 }, { "published", 483, 706, 49 } }, { [48] = "stop" } },
      { { { "published", 483, 706, 49 } }, { [48] = ABSENT } },
    } },
  { name = "a pane that changes storage key keeps its records and gives up the old key",
    window = 5000, seed = { { 50, "stop" } }, keep_records = 50,
    ticks = {
      { { { "seeded_v2", 501, 50 } }, { [50] = "stop" } },
      { { { "materialized_v2", 501, 50, 5051 } }, { [50] = ABSENT }, fixture_opts = true },
    } },
  { name = "a live pane that has not identified itself retires no name",
    window = 5800, anchor = { 581, 950 }, seed = { { 58, "stop" } },
    ticks = {
      { { { "wire", 582, 810, 58 } }, { [58] = "stop" } },
      { { { "unidentified", 582, 810 } }, { [58] = "stop" } },
    } },
  -- Unresolvable handles land in an unknown-domain bucket, leaving the old domain observed
  -- and resolved so decide_absence itself must refuse to retire the pane's old key.
  { name = "a pane that answers only with its id decides nothing about its old name",
    window = 8871, seed = { { 8870, "stop" } }, drain = true,
    ticks = {
      { { { "wire", 887, 8872, 8870 }, { "published", 888, 8873, 8874 } }, { [8870] = "stop" } },
      { { { "unresolvable", 887, 8872 }, { "published", 888, 8873, 8874 } }, { [8870] = "stop" } },
    } },
  -- Reading the same GUI pane under a new storage key is a direct replacement; an unrelated
  -- unreadable tab must not keep the old key alive until a reconnect severs the link.
  { name = "a proven replacement survives uncertainty about something else",
    runs = {
      { window = 5252, anchor = { 521, 930 }, seed = { { 52, "stop" } }, ticks = {
        { { { "seeded_v2", 523, 52 } }, { [52] = "stop" }, fixture_opts = true },
        { { { "local", 522, 931 }, { "materialized_v2", 523, 52, 452 } },
          { [52] = ABSENT }, fixture_opts = true },
      } },
      { window = 5254, anchor = { 521, 930 }, seed = { { 54, "stop" } }, ticks = {
        { { { "seeded_v2", 523, 54 } }, { [54] = "stop" }, fixture_opts = true },
        { { { "gone", 522 }, { "materialized_v2", 523, 54, 454 } },
          { [54] = ABSENT }, fixture_opts = true },
      } },
    } },
}, function(case)
  for _, run in ipairs(case.runs or { case }) do
    for _, entry in ipairs(run.seed) do write_activity(entry[1], entry[2]) end
    for index, tick in ipairs(run.ticks) do
      if tick.write then write_activity(tick.write[1], tick.write[2]) end
      local tabs = build_tabs(tick[1], run.anchor)
      local opts = tick.fixture_opts and fixture_poll_options() or nil
      if tick.use_pcall then
        local win = window_double({ window_id = run.window, tabs = tabs })
        local ok, err = pcall(attention.poll, win)
        assert(ok, "tick " .. index .. " raised: " .. tostring(err))
      else
        poll_tabs(run.window, tabs, opts)
      end
      for pane_id, want in pairs(tick[2]) do
        local expected = unwrap(want)
        assert(get_attention(pane_id) == expected,
          "tick " .. index .. " pane " .. pane_id .. ": expected " .. tostring(expected)
            .. ", got " .. tostring(get_attention(pane_id)))
      end
    end
    if run.keep_records then assert(activity_exists(run.keep_records)) end
    if run.drain then drain_errors() end
  end
end)

test("a scope nobody could look at is not a scope that was lost", function()
  local wire = materialize_v2_fixture(13101, hex64("d"))
  local instance, messages = load_observing_plugin({ settled_title_fallback = false })
  local present = window_double({
    window_id = 13111, tabs = { mux_tab(131, { mux_pane_spec(13101, { attention = wire }) }) },
  })
  poll_win(present, nil, instance)
  assert(#messages == 1 and messages[1].kind == "initial", "the scope should arrive once")
  local raced = window_double({ window_id = 13111, tabs = { gone_tab(131) } })
  assert(pcall(poll_win, raced, nil, instance), "an unreadable tab must not abort delivery")
  assert(#messages == 1, "an unreadable tab must report nothing: the scope is unknown, not lost")
  poll_win(present, nil, instance)
  assert(#messages == 1, "the scope survived, so its return is not a new one")
end)

-- Exercises the second tab-list walk (finding the focused pane's tab after inventory).
test("a vanished tab does not stop the focused pane being acknowledged", function()
  write_activity(7901, "stop")
  local ok
  with_plugin_command(acknowledging_answer, function()
    ok = pcall(poll_focused, {
      window_id = 7900, active_pane_id = 7901, tabs = { gone_tab(91), mux_tab(92, { 7901 }) },
    })
  end)
  assert(ok and acknowledgement_exists(7901))
end)

test_cases({
  { name = "a pane this tick could not read is not acknowledged",
    window = 7950, pane = 7951, holding = 95, act = "stop", pre = "ack_then_notify" },
  { name = "a carried pane is not evidence the user saw it",
    window = 7850, pane = 7851, holding = 85, act = "notify", pre = "cache_unfocused" },
}, function(case)
  write_activity(case.pane, case.act)
  local readable = { mux_tab(case.holding, { case.pane }) }
  if case.pre == "ack_then_notify" then
    poll_acks({ window_id = case.window, active_pane_id = case.pane, tabs = readable })
    assert(acknowledgement_exists(case.pane))
    assert(os.remove(seeded_records_root(case.pane) .. "/ack.json"))
    write_activity(case.pane, "notify")
  else
    attention.poll(window_double({
      window_id = case.window, tabs = readable, active_pane_id = case.pane,
    }))
    assert(get_attention(case.pane) == case.act)
  end
  local spawned = poll_acks({
    window_id = case.window, active_pane_id = case.pane, tabs = { gone_tab(case.holding) },
  })
  assert(#spawned == 0, "an unreadable or carried pane must not be acknowledged")
  poll_acks({ window_id = case.window, active_pane_id = case.pane, tabs = readable })
  assert(acknowledgement_exists(case.pane), "the next readable tick acknowledges it")
end)

test_cases({
  -- is_focused() runs between inventory read and ack, matching the real producer race window.
  { name = "an event published between the two reads is not the one dismissed",
    fixture = 73, gui_pane = 9073, new_event = "00000000-0000-4000-8000-000000000073",
    expect_spawned = true },
  { name = "seeing no event is a reason to refuse, not a reason to skip the check",
    fixture = 74, gui_pane = 9074, new_event = "00000000-0000-4000-8000-000000000074",
    remove_before = true },
}, function(case)
  local wire = materialize_v2_fixture(case.fixture)
  local binding_dir = fixture_binding_dir(wire)
  local activity_path = binding_dir .. "/activity.json"
  local ack_path = binding_dir .. "/ack.json"
  local saved_activity = case.remove_before and decode_json(assert(read_path(activity_path))) or nil
  if case.remove_before then assert(os.remove(activity_path)) end
  local ack_before = assert(read_path(ack_path))
  local pane_spec = v2_pane(case.gui_pane, wire)
  local raced = false
  local function race_poll()
    poll_win(pane_window(pane_spec, {
      focused = true, active_pane_id = pane_spec,
      on_focus_check = function()
        if raced then return end
        raced = true
        if saved_activity then
          saved_activity.event_id = case.new_event
          write_json_path(activity_path, saved_activity)
        else
          update_json(activity_path, { event_id = case.new_event })
        end
      end,
    }))
  end
  if case.expect_spawned then
    local spawned = with_plugin_command(acknowledging_answer, race_poll)
    assert(#spawned == 1 and plugin_arguments(spawned[1]):find(
      "--activity-event-id " .. SAMPLES.activity.event_id, 1, true))
    assert(cached_view(wire).event_id == case.new_event)
  else
    race_poll()
  end
  assert(raced and read_path(ack_path) == ack_before)
end)

test_cases({
  { name = "an activity replaced before its acknowledgement is not acknowledged unseen",
    pane = 501, initial = "stop", sibling = { 502, "notify" },
    replacements = { "thinking", "notify" }, check_replacement = true },
  { name = "another window's poll cannot decide what this one acknowledges",
    pane = 46, initial = "notify", window = 4601, watcher = 4602, tab_id = 461,
    replacements = { "notify" } },
}, function(case)
  for _, replacement in ipairs(case.replacements) do
    local shown = write_activity(case.pane, case.initial)
    if case.sibling then write_activity(case.sibling[1], case.sibling[2]) end
    local watcher = case.watcher and window_double({
      window_id = case.watcher, tabs = { mux_tab(case.tab_id, { case.pane }) },
    }) or nil
    local raced = false
    local spec = {
      window_id = case.window, active_pane_id = case.pane,
      panes = not case.tab_id and { case.pane, case.sibling[1] } or nil,
      tabs = case.tab_id and { mux_tab(case.tab_id, { case.pane }) } or nil,
      on_focus_check = function()
        if raced then return end
        raced = true
        write_activity(case.pane, replacement)
        if watcher then attention.poll(watcher) end
      end,
    }
    local spawned = poll_acks(spec)
    assert(raced and #spawned == 1 and plugin_arguments(spawned[1]):find(
      "--activity-event-id " .. shown, 1, true))
    assert(not acknowledgement_exists(case.pane))
    if case.check_replacement then assert(get_attention(case.pane) == replacement) end
  end
end)

test("a poll reads realm.json and incarnation.json once across panes in the same incarnation", function()
  local p1 = 8891
  local p2 = 8892
  local p3 = 8893
  write_activity(p1, "stop")
  write_activity(p2, "thinking")
  write_activity(p3, "notify")
  local fresh = load_test_plugin({ settled_title_fallback = false, request_redraw = false })
  local realm_opens = 0
  local inc_opens = 0
  local orig_open = io.open
  with_override(io, "open", function(path, mode)
    if type(path) == "string" then
      if path:match("/realm%.json$") then realm_opens = realm_opens + 1 end
      if path:match("/incarnation%.json$") then inc_opens = inc_opens + 1 end
    end
    return orig_open(path, mode)
  end, function()
    fresh.poll(window_double({ window_id = 8890, tabs = {
      mux_tab(1, { { id = 8891, attention = seeded_wire(p1) } }),
      mux_tab(2, { { id = 8892, attention = seeded_wire(p2) } }),
      mux_tab(3, { { id = 8893, attention = seeded_wire(p3) } }),
    } }))
  end)
  assert(realm_opens == 1, "expected 1 realm.json read per poll, got " .. tostring(realm_opens))
  assert(inc_opens == 1, "expected 1 incarnation.json read per poll, got " .. tostring(inc_opens))
  assert(fresh.get_attention(p1) == "stop" and fresh.get_attention(p2) == "thinking"
    and fresh.get_attention(p3) == "notify")
  drain_errors()
end)

test("on_view_change stays silent on unchanged polls and delivers when activity clears on a reused lifecycle", function()
  local p = 8895
  write_activity(p, "stop")
  local fresh,
  messages = load_observing_plugin({ settled_title_fallback = false, request_redraw = false })
  local win = window_double({
    window_id = 8894, tabs = { mux_tab(1, { { id = 8895, attention = seeded_wire(p) } }) },
  })
  fresh.poll(win)
  assert(#messages == 1 and messages[1].kind == "initial", "first poll delivers initial")
  fresh.poll(win)
  assert(#messages == 1, "unchanged poll delivers nothing")
  write_activity(p, "notify")
  fresh.poll(win)
  assert(#messages == 2 and messages[2].kind == "updated" and messages[2].view.type == "notify",
    "changed activity still delivers updated view")
  drain_errors()
end)

test("request_tab_bar_redraw prefers window:redraw_tab_bar() over ActivateTabRelative(0)", function()
  write_activity(8898, "thinking")
  local fresh = load_test_plugin({ settled_title_fallback = false, request_redraw = true })
  local redraws = 0
  local w = tab_window({ 8897, 8898 }, { window_id = 8896, focused = true, active_pane_id = 8897 })
  w.redraw_tab_bar = function(self)
    assert(self == w, "redraw_tab_bar must receive window as self")
    redraws = redraws + 1
  end
  poll_win(w, { now_ms = 9000 }, fresh)
  assert(redraws == 1, "expected 1 redraw_tab_bar call, got " .. tostring(redraws))
  assert(#w.actions == 0, "must not fall back to ActivateTabRelative(0) when redraw_tab_bar exists")

  -- A failing redraw disables further redraw attempts on this window and logs once.
  w.redraw_tab_bar = function() error("boom") end
  write_activity(8898, "notify")
  poll_win(w, { now_ms = 10000 }, fresh)
  assert(#w.actions == 0, "erroring redraw_tab_bar must not fall through to ActivateTabRelative")
  assert_errors_contain("tab bar redraw failed", 1, "expected one error log")
  write_activity(8898, "stop")
  poll_win(w, { now_ms = 11000 }, fresh)
  assert(#drain_errors() == 0, "disabled window must stay quiet on later changes")
end)

test("a paused agy lead hides only its working mark while no subagent is reliably running", function()
  local pane_id = 8901
  local wire = seeded_wire(pane_id)
  local root = seeded_records_root(pane_id)
  local child_path = root .. "/children.json"
  local review_path = user_review_path(pane_id)

  local function set_provider(provider)
    if not path_exists(seeded_pane_root(pane_id) .. "/claim.json") then seed_pane(pane_id) end
    local binding = seeded_record(pane_id, "binding")
    binding.provider = provider
    write_json_path(root .. "/binding.json", binding)
  end

  local function set_children(mode, provider)
    os.remove(child_path)
    if mode == "missing" then return end
    if mode == "invalid" then
      write_file(child_path, "{}")
      return
    end
    local set = seeded_record(pane_id, "child_presence_set")
    set.provider = provider or "agy"
    set.revision = next_event_id()
    set.parent_clear = nil
    set.lifetime_end = nil
    set.live = {}
    if mode == "running" or mode == "waiting" then
      set.live[1] = {
        agent_id = "agy-child-1",
        last_event = mode == "waiting" and "permission" or "tool",
        status = mode,
        last_mono_ns = "00000000300000000001",
      }
    end
    write_child_set(child_path, set)
  end

  local fresh = load_test_plugin({ settled_title_fallback = false, request_redraw = false })
  local win = window_double({
    window_id = 8900,
    tabs = { mux_tab(1, { { id = pane_id, attention = wire } }) },
  })
  local now_step = 20000
  local function poll_and_check(name, opts)
    local provider = opts.provider or "agy"
    set_provider(provider)
    os.remove(review_path)
    if opts.review then write_activity(pane_id, "review") end
    local extra = { source = provider }
    if opts.quiet then extra.hold_notes = QUIET_WEZPUP end
    if opts.unseen then
      extra.unseen_stop = {
        source = provider,
        event_id = "00000000-0000-4000-8000-000000000099",
        observed_mono_ns = "00000000002000000000",
        written_at_unix_ns = SAMPLES.activity.written_at_unix_ns,
      }
    end
    write_activity(pane_id, opts.kind or "thinking", nil, opts.label, extra)
    if opts.children ~= "keep" then set_children(opts.children or "empty", provider) end
    local orig_open = io.open
    local function do_poll()
      now_step = now_step + 1000
      poll_win(win, { now_ms = now_step }, fresh)
    end
    if opts.unreadable_children then
      with_override(io, "open", function(path, mode)
        if path == child_path then return nil, "Permission denied" end
        return orig_open(path, mode)
      end, do_poll)
    else
      do_poll()
    end
    local view = pane_view(pane_id, fresh)
    local visible = visible_for({ pane_id }, fresh)
    assert(view.type == opts.expected,
      string.format("%s: expected view.type=%s, got %s", name, tostring(opts.expected), tostring(view.type)))
    assert(visible.type == opts.expected,
      string.format("%s: expected visible.type=%s, got %s", name, tostring(opts.expected), tostring(visible.type)))
    local want_raw = opts.unseen and "stop" or (opts.kind or "thinking")
    assert(view.activity_type == want_raw,
      string.format("%s: expected activity_type=%s, got %s", name, want_raw, tostring(view.activity_type)))
    if opts.expected == nil then
      assert(view.frame == nil and view.label == nil and visible.indicator == "" and visible.color == nil,
        string.format("%s: hidden pause leaked mark/frame/label: frame=%s label=%s ind=%q color=%s",
          name, tostring(view.frame), tostring(view.label), tostring(visible.indicator), tostring(visible.color)))
    end
    if opts.expect_uncertain ~= nil then
      assert(view.subagents_uncertain == opts.expect_uncertain,
        string.format("%s: expected subagents_uncertain=%s, got %s",
          name, tostring(opts.expect_uncertain), tostring(view.subagents_uncertain)))
    end
    if opts.expect_presence then
      assert(view.pane_presence == opts.expect_presence,
        string.format("%s: expected pane_presence=%s, got %s",
          name, opts.expect_presence, tostring(view.pane_presence)))
    end
    if opts.expect_thinking_quiet ~= nil then
      assert(view.thinking_quiet == opts.expect_thinking_quiet,
        string.format("%s: expected thinking_quiet=%s, got %s",
          name, tostring(opts.expect_thinking_quiet), tostring(view.thinking_quiet)))
    end
    if opts.expect_subagents ~= nil then
      assert(view.subagents == opts.expect_subagents,
        string.format("%s: expected subagents=%d, got %s", name, opts.expect_subagents, tostring(view.subagents)))
    end
    drain_errors()
  end

  poll_and_check("ordinary work", { label = nil, children = "empty", expected = "thinking" })
  poll_and_check("paused with empty child set", {
    label = "paused", children = "empty", expected = nil, expect_uncertain = false, expect_subagents = 0,
  })
  poll_and_check("paused with unreadable cached zero", {
    label = "paused", children = "keep", unreadable_children = true, expected = "thinking",
    expect_presence = "unavailable",
  })
  poll_and_check("paused with missing child file", {
    label = "paused", children = "missing", expected = nil, expect_uncertain = false, expect_subagents = 0,
  })
  poll_and_check("paused with one running subagent", {
    label = "paused", children = "running", expected = "thinking", expect_subagents = 1,
  })
  poll_and_check("paused with waiting subagent", {
    label = "paused", children = "waiting", expected = "notify", expect_subagents = 1,
  })
  poll_and_check("paused after last subagent ends", {
    label = "paused", children = "empty", expected = nil, expect_subagents = 0,
  })
  poll_and_check("paused with corrupt child file", {
    label = "paused", children = "invalid", expected = "thinking", expect_uncertain = true,
  })
  -- Fresh plugin instance so there is no cached child set.
  fresh = load_test_plugin({ settled_title_fallback = false, request_redraw = false })
  poll_and_check("paused with unreadable uncached child file", {
    label = "paused", children = "empty", unreadable_children = true, expected = "thinking",
    expect_uncertain = true, expect_presence = "unavailable",
  })
  poll_and_check("paused with user review", {
    label = "paused", children = "empty", review = true, expected = "review",
  })
  poll_and_check("paused quiet turn with no children", {
    label = "paused", children = "empty", quiet = true, expected = nil, expect_thinking_quiet = false,
  })
  poll_and_check("paused quiet turn with running child", {
    label = "paused", children = "running", quiet = true, expected = "thinking", expect_thinking_quiet = true,
  })
  poll_and_check("paused quiet turn with unseen completion", {
    label = "paused", children = "empty", quiet = true, unseen = true, expected = "stop",
  })
  poll_and_check("paused label on another provider stays working", {
    label = "paused", children = "empty", provider = "claude", expected = "thinking",
  })
  poll_and_check("new invocation clears pause", {
    label = nil, children = "empty", expected = "thinking",
  })
  poll_and_check("pending question wins", {
    kind = "notify", label = nil, children = "empty", expected = "notify",
  })
  poll_and_check("real turn end shows stop", {
    kind = "stop", label = nil, children = "empty", expected = "stop",
  })
end)

os.execute("rm -rf " .. shell_quote(test_dir))

io.write(string.format("%d passed, %d failed\n", passed, failed))
if failed > 0 then os.exit(1) end
