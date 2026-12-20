return function(context)
  local wezterm = context.wezterm
  local protocol_path = context.protocol_path

  local container_kinds = setmetatable({}, { __mode = "k" })

  -- Record trees held in memory rather than on this machine's disk, by the
  -- root they are read under: another machine's records, fetched over ssh.
  -- A root is never an absolute path, so no state directory can be one. Each
  -- tree answers `read(relative)` with the bytes, or nil and why, and
  -- `list(relative_directory)` with the file names in it, or nil when it
  -- cannot say.
  local mounted = {}

  local function mount(root, tree)
    mounted[root] = tree
  end

  local function mounted_tree(path)
    for root, tree in pairs(mounted) do
      if path:sub(1, #root + 1) == root .. "/" then return tree, path:sub(#root + 2), root end
    end
    return nil
  end

  local function read_all(path, maximum)
    local tree, relative = mounted_tree(path)
    local content, problem
    if tree then
      content, problem = tree.read(relative)
      if not content then return nil, problem end
    else
      local file, open_err = io.open(path, "r")
      if not file then return nil, open_err end
      local closed, close_err
      content, problem = file:read(maximum and maximum + 1 or "*a")
      if maximum and content == nil and problem == nil then content = "" end
      closed, close_err = file:close()
      if not content then return nil, problem end
      if not closed then return nil, close_err end
    end
    if maximum and #content > maximum then return nil, "record exceeds its bound", "invalid" end
    return content
  end

  local function decode_json(content)
    local ok, value = pcall(wezterm.json_parse, content)
    if not ok then return nil, value end
    -- Preserve raw container kinds, including empty [] versus {}, which some
    -- WezTerm JSON decoders otherwise collapse to the same Lua table.
    local cursor, len = 1, #content
    local function skip_string(decode_key)
      local start = cursor
      local pos = cursor + 1
      local has_escape = false
      while pos <= len do
        local hit = content:find('["\\]', pos)
        if not hit then error("unterminated string") end
        if content:byte(hit) == 92 then
          has_escape = true
          pos = hit + 2
        else
          cursor = hit + 1
          if not decode_key then return nil end
          if not has_escape then return content:sub(start + 1, hit - 1) end
          return wezterm.json_parse(content:sub(start, hit))
        end
      end
      error("unterminated string")
    end
    local walk
    walk = function(node)
      cursor = content:find("%S", cursor) or (len + 1)
      local byte = content:byte(cursor)
      if byte == 34 then skip_string(false); return end
      if byte ~= 123 and byte ~= 91 then
        cursor = content:find("[,}%]%s]", cursor) or (len + 1)
        return
      end
      local is_obj = byte == 123
      if type(node) == "table" then container_kinds[node] = is_obj and "{" or "[" end
      cursor = content:find("%S", cursor + 1) or (len + 1)
      local index, closing = 1, is_obj and 125 or 93
      while content:byte(cursor) ~= closing do
        local key = index
        if is_obj then
          key = skip_string(true)
          cursor = (content:find(":", cursor, true) or len) + 1
        end
        walk(type(node) == "table" and node[key] or nil)
        cursor = content:find("%S", cursor) or (len + 1)
        if content:byte(cursor) ~= 44 then break end
        cursor = content:find("%S", cursor + 1) or (len + 1)
        index = index + 1
      end
      cursor = cursor + 1
    end
    local shaped = pcall(walk, value)
    if not shaped then return nil, "JSON container shape unavailable" end
    return value
  end

  --- Rust's char::is_control: U+0000-U+001F, U+007F and U+0080-U+009F. In
  --- UTF-8 every C1 character is 0xC2 followed by 0x80-0x9F, and 0xC2 is never
  --- a continuation byte, so the byte test cannot match inside another
  --- character.
  local function has_control_character(value)
    return value:find("[%z\1-\31\127]") ~= nil or value:find("\194[\128-\159]") ~= nil
  end

  local protocol
  local protocol_load_error
  local function valid_tool_classification(parsed)
    local declarations = parsed.tool_classification
    if type(declarations) ~= "table" then return false end
    local providers = {}
    for _, provider in ipairs(parsed.enums and parsed.enums.providers or {}) do
      providers[provider] = true
      if type(declarations[provider]) ~= "table" then return false end
    end
    for provider, tools in pairs(declarations) do
      if not providers[provider] or type(tools) ~= "table" then return false end
      for name, class in pairs(tools) do
        if type(name) ~= "string" or #name == 0 or #name > parsed.limits.safe_label_max_bytes
            or has_control_character(name) or type(class) ~= "table" then return false end
        for key in pairs(class) do if key ~= "tool_class" and key ~= "question_mode" then return false end end
        if class.tool_class == "question" then
          if class.question_mode ~= "blocking" and class.question_mode ~= "nonblocking" then return false end
        elseif (class.tool_class ~= "generic" and class.tool_class ~= "permission") or class.question_mode ~= nil then return false end
      end
    end
    return true
  end
  if protocol_path then
    local raw, read_err = read_all(protocol_path)
    if raw then
      local parsed, parse_err = decode_json(raw)
      if type(parsed) == "table"
          and parsed.manifest_schema == 2
          and type(parsed.tool_classification) == "table"
          and type(parsed.limits) == "table"
          and type(parsed.enums) == "table"
          and type(parsed.records) == "table"
          and type(parsed.wire) == "table"
          and type(parsed.digests) == "table"
          and parsed.digests.algorithm == "sha256"
          and parsed.digests.encoding == "lowercase_hex"
          and type(parsed.limits.canonical_decimal_max_digits) == "number"
          and type(parsed.limits.safe_label_max_bytes) == "number"
          and type(parsed.enums.providers) == "table"
          and valid_tool_classification(parsed) then
        protocol = parsed
      else
        protocol_load_error = parse_err or "manifest is not a protocol object"
      end
    else
      protocol_load_error = read_err or "manifest could not be read"
    end
  else
    protocol_load_error = "plugin root could not be derived"
  end

  local function index_list(list)
    local set = {}
    for _, item in ipairs(list or {}) do set[item] = true end
    return set
  end

  local enum_sets, lifecycle_enum_sets, lifecycle_source_sets, turn_end_source_sets = {}, {}, {}, {}
  local function build_protocol_indexes(parsed)
    for name, list in pairs(parsed.enums) do enum_sets[name] = index_list(list) end
    for name, list in pairs(parsed.lifecycle_enums or {}) do lifecycle_enum_sets[name] = index_list(list) end
    for provider, kinds in pairs(parsed.lifecycle_sources or {}) do
      local map = {}
      for kind, list in pairs(kinds) do map[kind] = index_list(list) end
      lifecycle_source_sets[provider] = map
    end
    for provider, kinds in pairs(parsed.turn_end_sources or {}) do
      local map = {}
      for kind, list in pairs(kinds) do map[kind] = index_list(list) end
      turn_end_source_sets[provider] = map
    end
  end
  if protocol then build_protocol_indexes(protocol) end

  local function diagnostic(code, message, context)
    return {
      code = code,
      message = message,
      context = context or {},
    }
  end

  local function invalid(message, context)
    return diagnostic("record_invalid", message, context)
  end

  local function is_integer(value)
    return type(value) == "number" and value == math.floor(value)
  end

  local function is_hex64(value)
    return type(value) == "string" and #value == 64 and not value:find("[^0-9a-f]")
  end

  local function is_uuid(value)
    return type(value) == "string"
      and #value == 36
      and not value:find("[A-F]")
      and value:match("^%x%x%x%x%x%x%x%x%-%x%x%x%x%-%x%x%x%x%-%x%x%x%x%-%x%x%x%x%x%x%x%x%x%x%x%x$") ~= nil
  end

  local function is_ns20(value)
    return type(value) == "string" and #value == 20 and not value:find("[^0-9]")
  end

  local function is_canonical_decimal(value, max_digits)
    if type(value) ~= "string" or not value:match("^%d+$") then return false end
    if #value > 1 and value:sub(1, 1) == "0" then return false end
    return not max_digits or #value <= max_digits
  end

  local function is_safe_text(value, max_bytes)
    return type(value) == "string"
      and #value > 0
      and #value <= max_bytes
      and not has_control_character(value)
  end

  local U32 = 4294967296

  local function u32(value)
    return value % U32
  end

  --- 32-bit operators for sha256: LuaJIT's `bit` library, which the specs
  --- run under, or Lua 5.4's integer operators, which WezTerm embeds. The
  --- operators are compiled from text because LuaJIT cannot parse them.
  local function load_bit_operators()
    local ok, bit = pcall(require, "bit")
    if ok and type(bit) == "table" then
      return {
        band = function(a, b) return u32(bit.band(a, b)) end,
        bxor = function(a, b) return u32(bit.bxor(a, b)) end,
        bnot = function(a) return u32(bit.bnot(a)) end,
        rshift = function(a, n) return u32(bit.rshift(a, n)) end,
        ror = function(a, n) return u32(bit.ror(a, n)) end,
      }
    end
    return assert(load([[
      return {
        band = function(a, b) return (a & b) & 0xffffffff end,
        bxor = function(a, b) return (a ~ b) & 0xffffffff end,
        bnot = function(a) return (~a) & 0xffffffff end,
        rshift = function(a, n) return (a >> n) & 0xffffffff end,
        ror = function(a, n)
          return ((a >> n) | ((a << (32 - n)) & 0xffffffff)) & 0xffffffff
        end,
      }
    ]]))()
  end

  local bit_operators = load_bit_operators()

  local function bit_and(left, right, ...)
    local result = bit_operators.band(left, right)
    if select("#", ...) > 0 then return bit_and(result, ...) end
    return u32(result)
  end

  local function bit_xor(left, right, ...)
    local result = bit_operators.bxor(left, right)
    if select("#", ...) > 0 then return bit_xor(result, ...) end
    return u32(result)
  end

  local SHA256_K = {
    0x428a2f98, 0x71374491, 0xb5c0fbcf, 0xe9b5dba5, 0x3956c25b, 0x59f111f1,
    0x923f82a4, 0xab1c5ed5, 0xd807aa98, 0x12835b01, 0x243185be, 0x550c7dc3,
    0x72be5d74, 0x80deb1fe, 0x9bdc06a7, 0xc19bf174, 0xe49b69c1, 0xefbe4786,
    0x0fc19dc6, 0x240ca1cc, 0x2de92c6f, 0x4a7484aa, 0x5cb0a9dc, 0x76f988da,
    0x983e5152, 0xa831c66d, 0xb00327c8, 0xbf597fc7, 0xc6e00bf3, 0xd5a79147,
    0x06ca6351, 0x14292967, 0x27b70a85, 0x2e1b2138, 0x4d2c6dfc, 0x53380d13,
    0x650a7354, 0x766a0abb, 0x81c2c92e, 0x92722c85, 0xa2bfe8a1, 0xa81a664b,
    0xc24b8b70, 0xc76c51a3, 0xd192e819, 0xd6990624, 0xf40e3585, 0x106aa070,
    0x19a4c116, 0x1e376c08, 0x2748774c, 0x34b0bcb5, 0x391c0cb3, 0x4ed8aa4a,
    0x5b9cca4f, 0x682e6ff3, 0x748f82ee, 0x78a5636f, 0x84c87814, 0x8cc70208,
    0x90befffa, 0xa4506ceb, 0xbef9a3f7, 0xc67178f2,
  }

  local function sha256(message)
    if type(message) ~= "string" then return nil end
    local constants = SHA256_K
    local hashes = {
      0x6a09e667, 0xbb67ae85, 0x3c6ef372, 0xa54ff53a,
      0x510e527f, 0x9b05688c, 0x1f83d9ab, 0x5be0cd19,
    }
    local bytes = { message:byte(1, #message) }
    local bit_length = #bytes * 8
    bytes[#bytes + 1] = 0x80
    while #bytes % 64 ~= 56 do bytes[#bytes + 1] = 0 end
    for shift = 56, 32, -8 do bytes[#bytes + 1] = 0 end
    for shift = 24, 0, -8 do
      bytes[#bytes + 1] = math.floor(bit_length / 2 ^ shift) % 256
    end

    for offset = 1, #bytes, 64 do
      local words = {}
      for index = 0, 15 do
        local start = offset + index * 4
        words[index + 1] = bytes[start] * 0x1000000
          + bytes[start + 1] * 0x10000 + bytes[start + 2] * 0x100 + bytes[start + 3]
      end
      for index = 17, 64 do
        local word15, word2 = words[index - 15], words[index - 2]
        local sigma0 = bit_xor(bit_operators.ror(word15, 7),
          bit_operators.ror(word15, 18), bit_operators.rshift(word15, 3))
        local sigma1 = bit_xor(bit_operators.ror(word2, 17),
          bit_operators.ror(word2, 19), bit_operators.rshift(word2, 10))
        words[index] = u32(words[index - 16] + sigma0 + words[index - 7] + sigma1)
      end

      local a, b, c, d = hashes[1], hashes[2], hashes[3], hashes[4]
      local e, f, g, h = hashes[5], hashes[6], hashes[7], hashes[8]
      for index = 1, 64 do
        local sum1 = bit_xor(bit_operators.ror(e, 6),
          bit_operators.ror(e, 11), bit_operators.ror(e, 25))
        local choice = bit_xor(bit_and(e, f), bit_and(bit_operators.bnot(e), g))
        local temp1 = u32(h + sum1 + choice + constants[index] + words[index])
        local sum0 = bit_xor(bit_operators.ror(a, 2),
          bit_operators.ror(a, 13), bit_operators.ror(a, 22))
        local majority = bit_xor(bit_and(a, b), bit_and(a, c), bit_and(b, c))
        local temp2 = u32(sum0 + majority)
        h, g, f, e, d, c, b, a = g, f, e, u32(d + temp1), c, b, a, u32(temp1 + temp2)
      end
      hashes[1], hashes[2], hashes[3], hashes[4] =
        u32(hashes[1] + a), u32(hashes[2] + b), u32(hashes[3] + c), u32(hashes[4] + d)
      hashes[5], hashes[6], hashes[7], hashes[8] =
        u32(hashes[5] + e), u32(hashes[6] + f), u32(hashes[7] + g), u32(hashes[8] + h)
    end

    local result = {}
    for index = 1, 8 do result[index] = string.format("%08x", u32(hashes[index])) end
    return table.concat(result)
  end

  local user_review_owner_key = sha256("user")

  --- Single jumping scan over raw JSON text. Rejects unquoted `null` literals
  --- and, when `max_depth` is given, enforces container nesting depth and
  --- canonical unsigned 64-bit integer tokens in the same pass.
  local function scan_raw_json(content, max_depth)
    local pos, len, depth = 1, #content, 0
    local pattern = max_depth and '["n{}%[%]0-9%-]' or '["n]'
    while pos <= len do
      local hit = content:find(pattern, pos)
      if not hit then break end
      local byte = content:byte(hit)
      if byte == 34 then -- '"'
        local cur = hit + 1
        while true do
          local s = content:find('["\\]', cur)
          if not s then return max_depth and "lifecycle" or nil end
          if content:byte(s) == 92 then cur = s + 2 else pos = s + 1; break end
        end
      elseif byte == 110 then -- 'n'
        if content:sub(hit, hit + 3) == "null" then return "null" end
        pos = hit + 1
      elseif byte == 123 or byte == 91 then -- '{' or '['
        depth = depth + 1
        if depth > max_depth then return "lifecycle" end
        pos = hit + 1
      elseif byte == 125 or byte == 93 then -- '}' or ']'
        depth = depth - 1
        if depth < 0 then return "lifecycle" end
        pos = hit + 1
      else -- number token (digit or '-')
        local finish = content:find("[^0-9eE+%.%-]", hit) or (len + 1)
        local token = content:sub(hit, finish - 1)
        if not is_canonical_decimal(token, 20) or (#token == 20 and token > "18446744073709551615") then
          return "lifecycle"
        end
        pos = finish
      end
    end
    if max_depth and depth ~= 0 then return "lifecycle" end
    return nil
  end

  local function json_contains_null_literal(content)
    return scan_raw_json(content, nil) == "null"
  end

  local function list_contains(values, wanted)
    if type(values) ~= "table" then return false end
    for _, value in ipairs(values) do
      if value == wanted then return true end
    end
    return false
  end

  local function exact_fields(value, required, optional)
    if type(value) ~= "table" then return false, "value must be an object" end
    local allowed = {}
    for _, field in ipairs(required or {}) do
      allowed[field] = true
      if value[field] == nil then return false, "missing required field " .. field end
    end
    for _, field in ipairs(optional or {}) do allowed[field] = true end
    for field in pairs(value) do
      if not allowed[field] then return false, "unknown field " .. tostring(field) end
    end
    return true
  end

  local function validate_pane_address(value)
    local ok, err = exact_fields(value,
      { "realm_id", "incarnation_id", "pane_id" }, {})
    if not ok then return nil, err end
    if not is_hex64(value.realm_id) then return nil, "invalid realm_id" end
    if not is_hex64(value.incarnation_id) then return nil, "invalid incarnation_id" end
    local max_digits = protocol and protocol.limits.pane_id_max_digits or 20
    if not is_canonical_decimal(value.pane_id, max_digits) then return nil, "invalid pane_id" end
    return value
  end

  local function same_address(left, right)
    return left and right
      and left.realm_id == right.realm_id
      and left.incarnation_id == right.incarnation_id
      and left.pane_id == right.pane_id
  end

  local function validate_activity_target(value)
    if type(value) ~= "table" then return nil, "invalid activity target" end
    if value.kind == "launch" then
      local ok, err = exact_fields(value, { "kind" }, {})
      if not ok then return nil, err end
      return value
    end
    if value.kind == "binding" then
      local ok, err = exact_fields(value, { "kind", "binding_id" }, {})
      if not ok then return nil, err end
      if not is_hex64(value.binding_id) then return nil, "invalid target binding_id" end
      return value
    end
    return nil, "invalid activity target kind"
  end

  --- A JSON array: a table with no object marker from the decoder, keyed
  --- 1..n with nothing else in it.
  local function is_array(value)
    if type(value) ~= "table" or container_kinds[value] == "{" then return false end
    local count = #value
    for key in pairs(value) do
      if type(key) ~= "number" or key % 1 ~= 0 or key < 1 or key > count then return false end
    end
    return true
  end

  local validate_shape
  local function valid_check(check)
    if not validate_shape(check, protocol.lifecycle_shapes.hold_check_outcome) then return false end
    local bypassed = check.stage == "not_dispatched"
    if not check.name:match("^[a-z][a-z0-9_%-]*$")
      or bypassed ~= (check.reason ~= nil) or bypassed ~= (check.check_id == nil)
      or (bypassed and check.elapsed_ms ~= 0)
      or ((bypassed or check.stage == "not_started") and check.exit_code ~= nil)
      or (check.stage == "completed" and check.exit_code ~= 0) then return false end
    return not check.note or (check.stage == "completed" and check.exit_code == 0)
  end

  local shape_fields = {
    child_parent_clear = "child_parent_clear",
    child_lifetime_end = "child_lifetime_end",
    prompt_reference = "prompt_reference",
    unseen_stop = "unseen_stop",
    lifecycle_pools = "pools",
    observation_pool = "pool",
    native_correlation = "correlation",
  }
  local enum_fields = {
    provider = "providers",
    subagent_provider = "subagent_providers",
    subagent_status = "subagent_statuses",
    activity_type = "activity_types",
    end_reason = "end_reasons",
    child_presence_event = "child_presence_events",
    child_presence_status = "child_presence_statuses",
  }
  local function all_shape_items(value, shape_name, max_count, mark_array)
    if not is_array(value) or (max_count and #value > max_count) then return false end
    if mark_array then container_kinds[value] = "[" end
    local spec = protocol.lifecycle_shapes[shape_name]
    for _, item in ipairs(value) do
      if not validate_shape(item, spec) then return false end
    end
    return true
  end

  local field_validators
  field_validators = {
    hold_note = function(v)
      return validate_shape(v, protocol.lifecycle_shapes.hold_note) ~= nil
        and ((v.hold == true and v.quiet == nil) or (v.quiet == true and v.hold == nil))
        and v.answer:match("^[a-z][a-z0-9_]*$") ~= nil
    end,
    hold_notes = function(v, limits)
      if type(v) ~= "table" or is_array(v) or next(v) == nil then return false end
      for name, note in pairs(v) do
        if not is_safe_text(name, limits.safe_label_max_bytes) or not name:match("^[a-z][a-z0-9_%-]*$")
          or not field_validators.hold_note(note, limits) then return false end
      end
      return true
    end,
    hold_check_array = function(v)
      if not is_array(v) then return false end
      container_kinds[v] = "["
      for _, check in ipairs(v) do if not valid_check(check) then return false end end
      return true
    end,
    turn_end = function(v)
      if not validate_shape(v, protocol.lifecycle_shapes.turn_end) then return false end
      local names, held = {}, false
      for _, check in ipairs(v.hold_checks) do
        if names[check.name] then return false end
        names[check.name], held = true, held or (check.note ~= nil and check.note.hold == true)
      end
      if v.status == "unconfirmed" then return v.held == nil end
      return v.held == (v.status == "recorded" and held)
    end,
    unsigned_integer = function(v) return is_integer(v) and v >= 0 and v <= 18446744073709551615 end,
    exit_code = function(v) return is_integer(v) and v >= -2147483648 and v <= 2147483647 end,
    child_presence_entries = function(v) return all_shape_items(v, "child_presence_entry") end,
    prompt_answers = function(v, limits)
      return all_shape_items(v, "prompt_answer", limits.lifecycle_pool_max_count, true)
    end,
    child_agent_ids = function(v, limits)
      if not is_array(v) then return false end
      for _, item in ipairs(v) do
        if not is_safe_text(item, limits.safe_label_max_bytes) then return false end
      end
      return true
    end,
    lifecycle_actor = function(v)
      return type(v) == "table" and (v.kind == "lead" or v.kind == "child")
        and validate_shape(v, protocol.lifecycle_shapes[v.kind], v.kind) ~= nil
    end,
    observation_array = function(v, limits)
      if not is_array(v) or #v > limits.lifecycle_pool_max_count then return false end
      container_kinds[v] = "["
      for _, item in ipairs(v) do
        local spec = type(item) == "table" and protocol.lifecycle_variants[item.kind]
        if not spec or not validate_shape(item, spec, item.kind) then return false end
      end
      return true
    end,
    record_kind = function(v, _, expected_kind) return v == expected_kind end,
    record_schema = function(v) return v == protocol.record_schema end,
    wire_version = function(v) return v == protocol.wire_version end,
    decimal_ns20 = is_ns20,
    monotonic_ns20 = is_ns20,
    unix_ns20 = is_ns20,
    hex64 = is_hex64,
    uuid = is_uuid,
    canonical_decimal = function(v, limits) return is_canonical_decimal(v, limits.canonical_decimal_max_digits) end,
    pane_address = function(v) return validate_pane_address(v) ~= nil end,
    activity_target = function(v) return validate_activity_target(v) ~= nil end,
    absolute_path = function(v, limits) return is_safe_text(v, limits.path_max_bytes) and v:sub(1, 1) == "/" end,
    safe_label = function(v, limits) return is_safe_text(v, limits.safe_label_max_bytes) end,
    model = function(v, limits) return is_safe_text(v, limits.model_max_bytes) end,
    writer_version = function(v, limits) return is_safe_text(v, limits.writer_version_max_bytes) end,
    boolean = function(v) return type(v) == "boolean" end,
    nonnegative_integer = function(v, limits) return is_integer(v) and v >= 0 and v <= limits.frame_max end,
    positive_integer = function(v, limits) return is_integer(v) and v > 0 and v <= limits.ttl_ms_max end,
    subagent_ttl_ms = function(v, limits) return v == limits.subagent_ttl_ms end,
  }

  local function validate_field(field_type, value, expected_kind)
    local shape_name = shape_fields[field_type]
    if shape_name then return validate_shape(value, protocol.lifecycle_shapes[shape_name]) ~= nil end
    local enum_name = enum_fields[field_type]
    if enum_name then return enum_sets[enum_name] and enum_sets[enum_name][value] == true or false end
    local lifecycle_enum = lifecycle_enum_sets[field_type]
    if lifecycle_enum then return lifecycle_enum[value] == true end
    local fn = field_validators[field_type]
    return fn ~= nil and fn(value, protocol.limits, expected_kind) or false
  end

  validate_shape = function(value, spec, expected_kind)
    if type(value) == "table" and container_kinds[value] == "[" then return nil, "array is not an object" end
    local ok, err = exact_fields(value, spec.required, spec.optional)
    if not ok then return nil, err end
    for field, field_value in pairs(value) do
      local field_type = spec.types and spec.types[field]
      if not field_type or not validate_field(field_type, field_value, expected_kind) then
        return nil, "invalid " .. tostring(field)
      end
    end
    return value
  end

  local function compact_size(value)
    local kind = type(value)
    if kind == "string" then return #value + 2 + select(2, value:gsub('[\\"]', "")) end
    if kind == "boolean" then return value and 4 or 5 end
    if kind == "number" then return #string.format("%.0f", value) end
    if kind ~= "table" then return math.huge end
    local bytes, count = 2, 0
    for key, item in pairs(value) do
      bytes = bytes + compact_size(item)
      if container_kinds[value] ~= "[" then bytes = bytes + compact_size(key) + 1 end
      count = count + 1
    end
    return bytes + math.max(0, count - 1)
  end

  local function observation_pool(item)
    if item.kind == "tool_preflight" or item.kind == "tool_result" then return item.tool_class == "generic" and "general" or "requests" end
    if item.kind == "approval_requested" or item.kind == "automatic_denial" or item.kind == "elicitation_requested" or item.kind == "elicitation_action_selected" or item.kind == "notice" then return "requests" end
    return "general"
  end

  local function observation_key(item)
    local c = item.correlation or {}
    local namespace, id
    if item.kind == "tool_preflight" or item.kind == "tool_result" or item.kind == "approval_requested" or item.kind == "automatic_denial" then namespace, id = "tool_call_id", c.tool_call_id
    elseif item.kind == "elicitation_requested" or item.kind == "elicitation_action_selected" then namespace, id = "elicitation_id", c.elicitation_id
    elseif c.message_id then namespace, id = "message_id", c.message_id else namespace, id = "turn_id", c.turn_id end
    if not id then namespace = "observation_id" end
    -- Length prefixes prevent safe-label separators from merging identities.
    local parts = {}
    for _, text in ipairs({ item.kind, item.actor.kind, item.actor.agent_id or "", namespace or "", id or item.observation_id, c.turn_id or "", c.mcp_server_name or "" }) do parts[#parts + 1] = #text .. ":" .. text end
    return table.concat(parts)
  end

  local function classify_lifecycle_tool(provider, tool_name)
    local tools = protocol and protocol.tool_classification[provider]
    local class = tools and tools[tool_name]
    if class then return class.tool_class, class.question_mode end
    return "generic", nil
  end

  -- The digest of each sub-agent id checked so far. One id recurs in every
  -- observation its sub-agent makes, and hashing it in Lua is about two fifths
  -- of what validating a snapshot of children's observations costs. Starting
  -- over past 4096 ids bounds it.
  local agent_keys, agent_key_count = {}, 0
  local function agent_key_of(agent_id)
    local key = agent_keys[agent_id]
    if key then return key end
    if agent_key_count >= 4096 then agent_keys, agent_key_count = {}, 0 end
    key = sha256(agent_id)
    agent_keys[agent_id], agent_key_count = key, agent_key_count + 1
    return key
  end

  -- Records holding lifecycle observations: the lead's snapshot or the one its
  -- children write beside it. Both are read under the lifecycle bounds and
  -- checked by the same rules, and the children's also holds no lead
  -- observation.
  local function is_lifecycle_snapshot_kind(kind)
    return kind == "lifecycle_snapshot" or kind == "child_lifecycle_snapshot"
  end

  local quiet_providers = { claude = true, codex = true, agy = true }

  local function validate_lifecycle(value)
    local limits, keys, ids = protocol.limits, {}, {}
    local provider_sources = lifecycle_source_sets[value.provider]
    local provider_ends = turn_end_source_sets[value.provider]
    local pools_bytes = 0
    for name, pool in pairs(value.pools) do
      local count = #pool.observations
      if count > limits.lifecycle_pool_max_count then return false end
      local items_bytes, prior = 0, nil
      for _, item in ipairs(pool.observations) do
        local item_bytes = compact_size(item)
        local native_bytes = item.turn_end and (item_bytes - 12 - compact_size(item.turn_end)) or item_bytes
        if native_bytes > limits.lifecycle_native_observation_max_bytes
          or item_bytes > limits.lifecycle_observation_max_bytes then return false end
        if item.turn_end then
          local ends = provider_ends and provider_ends[item.kind]
          if item.actor.kind ~= "lead" or not (ends and ends[item.source_event])
            or item_bytes - native_bytes > limits.lifecycle_envelope_max_bytes then return false end
          for _, check in ipairs(item.turn_end.hold_checks) do
            if check.note and (item.source_event ~= "Stop"
              or item.kind ~= "response_finished"
              or (check.note.hold and value.provider ~= "claude")
              or (check.note.quiet and not quiet_providers[value.provider])) then return false end
          end
        end
        local allowed = provider_sources and provider_sources[item.kind]
        if not (allowed and allowed[item.source_event]) then return false end
        if item.correlation and item.correlation.mcp_server_name and item.kind ~= "elicitation_requested" and item.kind ~= "elicitation_action_selected" then return false end
        local key, order = observation_key(item), item.observed_mono_ns .. item.observation_id
        if keys[key] or ids[item.observation_id] or (prior and prior > order) or observation_pool(item) ~= name
          or (pool.retention_floor_mono_ns and item.observed_mono_ns <= pool.retention_floor_mono_ns) then return false end
        keys[key], ids[item.observation_id], prior = true, true, order
        items_bytes = items_bytes + item_bytes
        if item.correlation and item.correlation.elicitation_id and not item.correlation.mcp_server_name then return false end
        -- The children's snapshot holds only children's observations.
        -- lifecycle.json may hold both, from before children had their own
        -- file, so it is not checked the other way.
        if value.kind == "child_lifecycle_snapshot" and item.actor.kind ~= "child" then return false end
        if item.actor.kind == "child" and (value.provider == "pi" or agent_key_of(item.actor.agent_id) ~= item.actor.agent_key) then return false end
        if item.kind == "tool_preflight" or item.kind == "tool_result" then
          local class, mode = classify_lifecycle_tool(value.provider, item.tool_name)
          if item.tool_class ~= class or item.question_mode ~= mode then return false end
          if mode == "nonblocking" then
            if item.actor.kind ~= "lead" then return false end
            if item.kind == "tool_result" and (item.source_event ~= "PostToolUse" or item.result_surface ~= "post_hook" or item.is_error == true or item.interrupted == true) then return false end
          end
        end
      end
      local pool_bytes = 19 + items_bytes + math.max(0, count - 1)
        + (pool.retention_floor_mono_ns and (27 + compact_size(pool.retention_floor_mono_ns)) or 0)
      if pool_bytes > limits.lifecycle_pool_max_bytes then return false end
      pools_bytes = pools_bytes + pool_bytes
    end
    local envelope = 3 -- `{` + `}` + trailing `\n`
    local top_count = 0
    for key, field in pairs(value) do
      top_count = top_count + 1
      envelope = envelope + compact_size(key) + 1 + (key == "pools" and 24 or compact_size(field))
    end
    envelope = envelope + math.max(0, top_count - 1)
    local bytes = envelope + pools_bytes
    return bytes <= limits.lifecycle_max_json_bytes and envelope <= limits.lifecycle_envelope_max_bytes
  end

  local function parse_wire_value(value)
    if not protocol then
      return nil, diagnostic("probe_unavailable", "v2 protocol manifest is unavailable", {
        detail = tostring(protocol_load_error),
      })
    end
    if type(value) == "table" and is_integer(value.wire)
        and value.wire > protocol.wire_version then
      return nil, diagnostic("future_schema", "WEZTERM_ATTENTION uses a future wire version")
    end
    local parsed, err = validate_shape(value, protocol.wire)
    if not parsed then return nil, invalid("invalid WEZTERM_ATTENTION: " .. tostring(err)) end
    return parsed
  end

  -- Every wire field is fixed-width, so the writer's value is a few hundred
  -- bytes. A user var is whatever the pane last printed, though, and it is read
  -- on every poll; this bound stops a printed megabyte from being scanned each
  -- time while leaving room for any whitespace a JSON encoder might add.
  local wire_max_bytes = 4096

  -- Every pane's user var is parsed on every poll, and it changes only when the
  -- pane publishes again. The answer depends on nothing but the text, so it is
  -- kept per text; the table is emptied when it grows past any plausible
  -- number of panes rather than tracking which texts are still in use.
  local parsed_wires, parsed_wire_count = {}, 0

  local function parse_wire_text(content)
    if json_contains_null_literal(content) then
      return nil, invalid("WEZTERM_ATTENTION contains unsupported null")
    end
    local value, parse_err = decode_json(content)
    if value == nil then
      return nil, invalid("WEZTERM_ATTENTION is not valid JSON", { detail = tostring(parse_err) })
    end
    return parse_wire_value(value)
  end

  local function parse_wire_json(content)
    if type(content) ~= "string" or content == "" then
      return nil, invalid("WEZTERM_ATTENTION must be non-empty JSON")
    end
    if #content > wire_max_bytes then
      return nil, invalid("WEZTERM_ATTENTION is longer than any identity")
    end
    local known = parsed_wires[content]
    if known then return known.wire, known.diagnostic end
    local wire, wire_diagnostic = parse_wire_text(content)
    if parsed_wire_count >= 1024 then parsed_wires, parsed_wire_count = {}, 0 end
    parsed_wires[content] = { wire = wire, diagnostic = wire_diagnostic }
    parsed_wire_count = parsed_wire_count + 1
    return wire, wire_diagnostic
  end

  -- A claim or a host record names the process that owns it with all four
  -- owner fields or none. One with only some is neither a shell claim nor a self-owned one.
  local claim_owner_fields = { "owner_pid", "owner_started_sec", "owner_started_usec", "owner_boot_session_id" }

  local function claim_owner_is_whole(value)
    local present = 0
    for _, field in ipairs(claim_owner_fields) do
      if value[field] ~= nil then present = present + 1 end
    end
    if present == 0 then return true end
    if present ~= #claim_owner_fields then return false end
    -- Canonical decimals have no leading zeros, so length orders them first.
    local function at_most(token, maximum)
      return #token < #maximum or (#token == #maximum and token <= maximum)
    end
    return value.owner_pid ~= "0" and at_most(value.owner_pid, "2147483647")
      and at_most(value.owner_started_sec, "18446744073709551615")
      and at_most(value.owner_started_usec, "999999")
  end

  local function parse_v2_record(value, expected_kind)
    if not protocol then
      return nil, diagnostic("probe_unavailable", "v2 protocol manifest is unavailable", {
        detail = tostring(protocol_load_error),
      })
    end
    if type(value) ~= "table" then return nil, invalid("record must be an object") end
    if is_integer(value.schema) and value.schema > protocol.record_schema then
      return nil, diagnostic("future_schema", "record uses a future schema", {
        kind = tostring(value.kind), schema = value.schema,
      })
    end
    if expected_kind and value.kind ~= expected_kind then
      return nil, invalid("record kind does not match its path", {
        expected = expected_kind, actual = tostring(value.kind),
      })
    end
    local kind = expected_kind or value.kind
    local spec = type(kind) == "string" and protocol.records[kind] or nil
    if not spec then return nil, invalid("unknown record kind") end
    local parsed, err = validate_shape(value, spec, kind)
    if not parsed then return nil, invalid("invalid " .. kind .. " record: " .. tostring(err)) end
    if kind == "activity" and parsed.hold_notes then
      -- A turn end carries hold or quiet notes; a lead's thinking carries only
      -- the quiet note its turn was given when it started.
      if (parsed.type ~= "stop" and parsed.type ~= "thinking") or parsed.target.kind ~= "binding" then
        return nil, invalid("hold notes require a binding stop or thinking")
      end
      for _, note in pairs(parsed.hold_notes) do
        local supported = (note.quiet and quiet_providers[parsed.source])
          or (parsed.source == "claude" and parsed.type == "stop")
        if not supported then
          return nil, invalid("hold note is not supported for this activity or provider")
        end
      end
    end
    if kind == "activity" and parsed.unseen_stop then
      -- A binding's stop the user has not seen is kept under a turn a quiet
      -- check proved an application's, or a prompt's thinking.
      local quiet = false
      for _, note in pairs(parsed.hold_notes or {}) do
        if note.quiet then quiet = true end
      end
      if parsed.target.kind ~= "binding" or (parsed.type ~= "thinking" and not quiet) then
        return nil, invalid("an unseen stop is kept only under a quiet activity or a thinking")
      end
    end
    if kind == "subagent_presence" and sha256(parsed.agent_id) ~= parsed.agent_key then
      return nil, invalid("subagent_presence agent_key does not match agent_id")
    end
    if kind == "review" and sha256(parsed.owner_id) ~= parsed.owner_key then
      return nil, invalid("review owner_key does not match owner_id")
    end
    if (kind == "claim" or kind == "host") and not claim_owner_is_whole(parsed) then
      return nil, invalid(kind .. " names only part of its owner")
    end
    if is_lifecycle_snapshot_kind(kind) and not validate_lifecycle(parsed) then return nil, invalid("lifecycle snapshot violates its contract") end
    if kind == "child_presence_set" then
      local function unique(ids)
        local seen = {}
        for _, id in ipairs(ids) do
          if seen[id] then return false end
          seen[id] = true
        end
        return true
      end
      local live = {}
      for index, child in ipairs(parsed.live) do live[index] = child.agent_id end
      if not unique(live) then return nil, invalid("a child appears twice in the live set") end
      if parsed.parent_clear and not unique(parsed.parent_clear.removed) then
        return nil, invalid("a child appears twice among those a parent stop removed")
      end
    end
    return parsed
  end

  local function parse_v2_record_json(content, expected_kind)
    if type(content) ~= "string" or content == "" then
      return nil, invalid("record JSON is empty")
    end
    if protocol and #content > protocol.limits.max_json_bytes then
      return nil, invalid("record exceeds the JSON size limit")
    end
    local lifecycle_expected = is_lifecycle_snapshot_kind(expected_kind)
    if lifecycle_expected and protocol and #content > protocol.limits.lifecycle_max_json_bytes then
      return nil, invalid("lifecycle JSON exceeds its bounds or contains a noncanonical integer")
    end
    local raw_problem = scan_raw_json(content, lifecycle_expected and protocol and protocol.limits.lifecycle_max_depth or nil)
    if raw_problem == "null" then
      return nil, invalid("record contains unsupported null")
    elseif raw_problem == "lifecycle" then
      return nil, invalid("lifecycle JSON exceeds its bounds or contains a noncanonical integer")
    end
    local value, parse_err = decode_json(content)
    if value == nil then
      return nil, invalid("record is not valid JSON", { detail = tostring(parse_err) })
    end
    if type(value) == "table" and is_lifecycle_snapshot_kind(value.kind) and not lifecycle_expected then
      if protocol and (#content > protocol.limits.lifecycle_max_json_bytes
        or scan_raw_json(content, protocol.limits.lifecycle_max_depth) ~= nil) then
        return nil, invalid("lifecycle JSON exceeds its bounds or contains a noncanonical integer")
      end
    end
    return parse_v2_record(value, expected_kind)
  end

  local function compare_ns20(left, right)
    if not is_ns20(left) or not is_ns20(right) then return nil end
    if left < right then return -1 end
    if left > right then return 1 end
    return 0
  end

  local function unix_ns_parts(value)
    if not is_ns20(value) then return nil end
    return tonumber(value:sub(1, 11)), tonumber(value:sub(12, 20))
  end

  local function format_unix_ns20(value)
    if type(value) ~= "string" or value == "" or value:find("[^0-9]") or #value > 20 then
      return nil
    end
    return string.rep("0", 20 - #value) .. value
  end

  local function wezterm_now_unix_ns20()
    if not (wezterm.time and type(wezterm.time.now) == "function") then
      return nil, "probe_unavailable"
    end
    local ok, value = pcall(function()
      return wezterm.time.now():format_utc("%s%9f")
    end)
    if not ok then return nil, "probe_unavailable" end
    local padded = format_unix_ns20(value)
    if not padded then return nil, "probe_unavailable" end
    return padded
  end

  local function add_ms_to_unix_ns(value, ttl_ms)
    local seconds, nanos = unix_ns_parts(value)
    if not seconds or not is_integer(ttl_ms) or ttl_ms <= 0 then return nil end
    seconds = seconds + math.floor(ttl_ms / 1000)
    nanos = nanos + (ttl_ms % 1000) * 1000000
    if nanos >= 1000000000 then
      seconds = seconds + 1
      nanos = nanos - 1000000000
    end
    if seconds > 99999999999 then return nil end
    return string.format("%011d%09d", seconds, nanos)
  end

  local function seconds_until_after(now_value, boundary)
    local now_seconds, now_nanos = unix_ns_parts(now_value)
    local boundary_seconds, boundary_nanos = unix_ns_parts(boundary)
    if not now_seconds or not boundary_seconds then return nil end
    local seconds = boundary_seconds - now_seconds
    local nanos = boundary_nanos - now_nanos + 1
    if nanos < 0 then
      seconds = seconds - 1
      nanos = nanos + 1000000000
    elseif nanos >= 1000000000 then
      seconds = seconds + 1
      nanos = nanos - 1000000000
    end
    if seconds < 0 then return 0 end
    return seconds + nanos / 1000000000
  end

  local function age_exceeds_ms(now_value, written_value, ttl_ms)
    if not is_ns20(written_value) then return nil, "record_invalid" end
    if not is_ns20(now_value) then return nil, "probe_unavailable" end
    if now_value < written_value then return nil, "clock_skew" end
    local boundary = add_ms_to_unix_ns(written_value, ttl_ms)
    if not boundary then return nil, "record_invalid" end
    return now_value > boundary, nil, boundary
  end

  local function address_cache_key(address)
    return table.concat({ "v2", address.realm_id, address.incarnation_id, address.pane_id }, ":")
  end

  local function v2_pane_root(dir, address)
    return table.concat({
      dir, "v2/realms", address.realm_id, "incarnations", address.incarnation_id,
      "panes", address.pane_id,
    }, "/")
  end

  local function binding_root(dir, address, launch_id, binding_id)
    return table.concat({
      v2_pane_root(dir, address), "launches", launch_id, "bindings", binding_id,
    }, "/")
  end

  -- The bytes, and the kind they were parsed as, that each parsed record came
  -- from. A poll reads every record of every pane again, and nearly all of them
  -- are unchanged since the last poll; handing back the previous record for the
  -- same bytes skips the parse and validation, which for a full lifecycle
  -- snapshot is most of what a poll costs. Weak keys: a record nobody holds any
  -- more takes its bytes with it.
  local record_source_text = setmetatable({}, { __mode = "k" })
  local record_source_kind = setmetatable({}, { __mode = "k" })

  local function is_missing_file_error(err)
    local message = tostring(err or "")
    return message:find("No such file", 1, true) ~= nil
      or message:find("no such file", 1, true) ~= nil
  end

  local function read_record_file(path, expected_kind, previous)
    local limits = protocol and protocol.limits
    if not limits then return nil, diagnostic("probe_unavailable", "protocol limits unavailable"), "unavailable" end
    local maximum = is_lifecycle_snapshot_kind(expected_kind) and limits.lifecycle_max_json_bytes or limits.max_json_bytes
    local content, read_err, read_status = read_all(path, maximum)
    if not content then
      if read_status == "invalid" then return nil, invalid("record exceeds its bound"), "invalid" end
      if is_missing_file_error(read_err) then
        return nil, nil, "missing"
      end
      return nil, diagnostic("probe_unavailable", "record could not be read", {
        path = path, detail = tostring(read_err or ""),
      }), "unavailable"
    end
    if previous and record_source_text[previous] == content
        and record_source_kind[previous] == expected_kind then
      return previous, nil, "valid"
    end
    local record, parse_diagnostic = parse_v2_record_json(content, expected_kind)
    if not record then return nil, parse_diagnostic, "invalid" end
    record_source_text[record] = content
    record_source_kind[record] = expected_kind
    return record, nil, "valid"
  end

  local function record_matches(record, expected)
    if expected.address and not same_address(record.address, expected.address) then return false end
    for _, field in ipairs({ "realm_id", "incarnation_id", "launch_id", "binding_id" }) do
      if expected[field] and record[field] ~= expected[field] then return false end
    end
    return true
  end

  local function identity_diagnostic(kind, path)
    return invalid(kind .. " record interior identity does not match its path", { path = path })
  end

  local function read_expected_record(path, kind, expected, required, previous)
    local record, read_diagnostic, status = read_record_file(path, kind, previous)
    if status == "missing" and not required then return nil, nil, status end
    if not record then
      return nil,
        read_diagnostic or invalid("required " .. kind .. " record is missing", { path = path }),
        status
    end
    if expected and not record_matches(record, expected) then
      return nil, identity_diagnostic(kind, path), "invalid"
    end
    return record, nil, status
  end

  local function read_expected_record_cached(path, kind, expected, required, cached)
    local record, read_diagnostic, status = read_expected_record(path, kind, expected, required, cached)
    if record or status ~= "unavailable" or not cached then
      return record, read_diagnostic, status
    end
    local parsed = parse_v2_record(cached, kind)
    if parsed and (not expected or record_matches(parsed, expected)) then
      return parsed, read_diagnostic, "cached"
    end
    return nil, read_diagnostic, status
  end

  local function path_stem(path)
    return path:match("([^/]+)%.json$")
  end

  local function glob_paths(pattern, opts)
    local custom_glob = opts and opts.glob or nil
    local glob = custom_glob or wezterm.glob
    local tree, relative, root = mounted_tree(pattern)
    if tree then
      -- A mounted tree lists the one pattern the reader asks for: every .json
      -- file of a directory.
      local directory = relative:match("^(.*)/%*%.json$")
      glob = function()
        local names = directory and tree.list(directory)
        if not names then return nil end
        local paths = {}
        for index, name in ipairs(names) do paths[index] = root .. "/" .. directory .. "/" .. name end
        return paths
      end
    elseif not custom_glob and type(wezterm.read_dir) == "function" then
      local directory = pattern:match("^(.*)/%*%.json$")
      if directory then
        local ok, entries = pcall(wezterm.read_dir, directory)
        if ok and type(entries) == "table" then
          local paths = {}
          for _, entry in ipairs(entries) do
            if type(entry) == "string" and entry:match("%.json$") then
              paths[#paths + 1] = entry
            end
          end
          table.sort(paths)
          return paths
        end
        if is_missing_file_error(entries) then
          return {}
        end
        return nil, diagnostic("probe_unavailable", "record enumeration failed", {
          pattern = pattern,
        })
      end
    end
    if type(glob) ~= "function" then
      return nil, diagnostic("probe_unavailable", "record enumeration is unavailable", {
        pattern = pattern,
      })
    end
    local ok, paths = pcall(glob, pattern)
    if not ok or type(paths) ~= "table" then
      return nil, diagnostic("probe_unavailable", "record enumeration failed", {
        pattern = pattern,
      })
    end
    table.sort(paths)
    return paths
  end

  local function read_record_collection(
      pattern, kind, expected, cached_by_path, key_field, opts)
    local records = {}
    local diagnostics = {}
    local paths, glob_diagnostic = glob_paths(pattern, opts)
    if not paths then
      diagnostics[#diagnostics + 1] = glob_diagnostic
      for path, cached in pairs(cached_by_path or {}) do
        local parsed = parse_v2_record(cached, kind)
        if parsed and record_matches(parsed, expected)
            and (not key_field or path_stem(path) == parsed[key_field]) then
          records[path] = parsed
        end
      end
      return records, diagnostics
    end

    -- A record listed and then gone before its read leaves the collection
    -- unknown, so it is a failed read like any other.
    for _, path in ipairs(paths) do
      local record, record_diagnostic = read_expected_record_cached(
        path, kind, expected, true, cached_by_path and cached_by_path[path])
      if record and key_field and path_stem(path) ~= record[key_field] then
        record, record_diagnostic = nil, identity_diagnostic(kind, path)
      end
      if record then records[path] = record end
      if record_diagnostic then diagnostics[#diagnostics + 1] = record_diagnostic end
    end
    return records, diagnostics
  end

  local function collect_diagnostic(diagnostics, value)
    if value then diagnostics[#diagnostics + 1] = value end
  end

  local function health_from_diagnostics(diagnostics)
    for _, item in ipairs(diagnostics) do
      if item.code == "future_schema" then return "future_schema" end
    end
    return #diagnostics > 0 and "invalid" or "valid"
  end

  local function diagnostics_have_unavailable_io(diagnostics)
    for _, item in ipairs(diagnostics) do
      if item.code == "probe_unavailable" and item.context
          and (item.context.path or item.context.pattern) then
        return true
      end
    end
    return false
  end

  local function deep_copy(value, seen)
    if type(value) ~= "table" then return value end
    seen = seen or {}
    if seen[value] then return seen[value] end
    local copied = {}
    container_kinds[copied] = container_kinds[value]
    seen[value] = copied
    for key, item in pairs(value) do copied[deep_copy(key, seen)] = deep_copy(item, seen) end
    return copied
  end

  -- Equal tables, key for key, recursively; other values by ==.
  local function deep_equal(a, b)
    if type(a) ~= "table" or type(b) ~= "table" then return a == b end
    for key, value in pairs(a) do if not deep_equal(value, b[key]) then return false end end
    for key in pairs(b) do if a[key] == nil then return false end end
    return true
  end

  local function now_ms()
    return os.time() * 1000
  end

  local function frame_for_now(poll_now_ms, frame_count)
    if frame_count <= 0 then return 0 end
    return math.floor(poll_now_ms / 1000) % frame_count
  end

  return {
    classify_lifecycle_tool = classify_lifecycle_tool,
    has_control_character = has_control_character,
    is_array = is_array,
    user_review_owner_key = user_review_owner_key,
    is_hex64 = is_hex64,
    is_safe_text = is_safe_text,
    same_address = same_address,
    decode_json = decode_json,
    protocol = protocol,
    protocol_load_error = protocol_load_error,
    diagnostic = diagnostic,
    invalid = invalid,
    sha256 = sha256,
    parse_wire_value = parse_wire_value,
    parse_wire_json = parse_wire_json,
    parse_v2_record = parse_v2_record,
    parse_v2_record_json = parse_v2_record_json,
    compare_ns20 = compare_ns20,
    unix_ns_parts = unix_ns_parts,
    format_unix_ns20 = format_unix_ns20,
    wezterm_now_unix_ns20 = wezterm_now_unix_ns20,
    seconds_until_after = seconds_until_after,
    age_exceeds_ms = age_exceeds_ms,
    address_cache_key = address_cache_key,
    v2_pane_root = v2_pane_root,
    binding_root = binding_root,
    is_uuid = is_uuid,
    mount = mount,
    read_record_file = read_record_file,
    identity_diagnostic = identity_diagnostic,
    read_expected_record = read_expected_record,
    read_expected_record_cached = read_expected_record_cached,
    read_record_collection = read_record_collection,
    collect_diagnostic = collect_diagnostic,
    health_from_diagnostics = health_from_diagnostics,
    diagnostics_have_unavailable_io = diagnostics_have_unavailable_io,
    list_contains = list_contains,
    deep_copy = deep_copy,
    deep_equal = deep_equal,
    now_ms = now_ms,
    frame_for_now = frame_for_now,
  }
end
