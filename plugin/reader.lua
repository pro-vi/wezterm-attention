return function(context)
  local M = context.M
  local defaults = context.defaults
  local wezterm = context.wezterm
  local protocol_api = context.protocol_api
  local protocol = protocol_api.protocol
  local protocol_load_error = protocol_api.protocol_load_error
  local parse_wire_json = protocol_api.parse_wire_json
  local address_cache_key = protocol_api.address_cache_key
  local same_address = protocol_api.same_address
  local user_review_owner_key = protocol_api.user_review_owner_key
  local diagnostic = protocol_api.diagnostic
  local invalid = protocol_api.invalid
  local diagnostics_have_unavailable_io = protocol_api.diagnostics_have_unavailable_io
  local health_from_diagnostics = protocol_api.health_from_diagnostics
  local collect_diagnostic = protocol_api.collect_diagnostic
  local v2_pane_root = protocol_api.v2_pane_root
  local binding_root = protocol_api.binding_root
  local read_expected_record_cached = protocol_api.read_expected_record_cached
  local read_record_collection = protocol_api.read_record_collection
  local identity_diagnostic = protocol_api.identity_diagnostic
  local age_exceeds_ms = protocol_api.age_exceeds_ms
  local list_contains = protocol_api.list_contains
  local deep_copy = protocol_api.deep_copy
  local deep_equal = protocol_api.deep_equal

  local role_fields = {
    request = "request_observation_ids", result = "result_observation_ids",
    publication = "publication_observation_ids", selection = "selection_observation_ids",
    denial = "denial_observation_ids",
  }
  local relation_kinds = {
    result_observation_ids = "tool_result_observed",
    selection_observation_ids = "elicitation_action_selected",
    denial_observation_ids = "automatic_denial_observed",
  }

  local function request_evidence(observations, provider)
    local groups, ordered = {}, {}
    for _, item in ipairs(observations) do
      local kind = item.kind
      local question_mode = item.question_mode
      local request_kind, role, namespace, native_id
      local c = item.correlation or {}
      if (kind == "tool_preflight" or kind == "tool_result") and item.tool_class ~= "generic" then
        request_kind = item.tool_class
        role = kind == "tool_preflight" and "request" or (item.question_mode == "nonblocking" and "publication" or "result")
        namespace, native_id = "tool", c.tool_call_id
      elseif kind == "approval_requested" or kind == "automatic_denial" then
        request_kind, role = "approval", kind == "approval_requested" and "request" or "denial"
        if kind == "automatic_denial" then
          local class, mode = protocol_api.classify_lifecycle_tool(provider, item.tool_name)
          if class ~= "generic" then request_kind, question_mode = class, mode end
        end
        namespace, native_id = "tool", c.tool_call_id
      elseif kind == "elicitation_requested" or kind == "elicitation_action_selected" then
        request_kind, role = "elicitation", kind == "elicitation_requested" and "request" or "selection"
        namespace, native_id = "elicitation", c.elicitation_id
      elseif kind == "notice" then
        request_kind, role = "notice", "request"
      end
      if request_kind then
        if not native_id then namespace = "observation_id" end
        local pieces = {}
        for _, value in ipairs({ request_kind, item.actor.kind, item.actor.agent_id or "", namespace or "", native_id or item.observation_id, c.turn_id or "", c.mcp_server_name or "", item.tool_name or "", question_mode or "" }) do
          pieces[#pieces + 1] = #value .. ":" .. value
        end
        local key = table.concat(pieces)
        local group = groups[key]
        if not group then
          group = { kind = request_kind, actor = deep_copy(item.actor), correlation = deep_copy(item.correlation), tool_name = item.tool_name,
            request_observation_ids = {}, result_observation_ids = {}, selection_observation_ids = {}, denial_observation_ids = {}, relations = {} }
          if request_kind == "question" then
            group.question_mode = question_mode; group.publication_observation_ids = {}; group.answer_observation_ids = {}
          end
          groups[key] = group; ordered[#ordered + 1] = group
        end
        local ids = group[role_fields[role]]
        ids[#ids + 1] = item.observation_id
      end
    end
    for _, group in ipairs(ordered) do
      if #group.request_observation_ids > 0 then
        for field, kind in pairs(relation_kinds) do
          for _, id in ipairs(group[field]) do group.relations[#group.relations + 1] = { kind = kind, observation_id = id } end
        end
        table.sort(group.relations, function(a,b) return a.kind .. a.observation_id < b.kind .. b.observation_id end)
      end
    end
    return ordered
  end

  local latest_written = setmetatable({}, { __mode = "k" })

  --- The latest write time of any observation in a snapshot, remembered per
  --- snapshot table.
  local function latest_written_unix_ns(snapshot)
    local latest = latest_written[snapshot]
    if latest then return latest end
    latest = ""
    for _, pool in pairs(snapshot.pools) do
      for _, observation in ipairs(pool.observations) do
        if observation.written_at_unix_ns > latest then latest = observation.written_at_unix_ns end
      end
    end
    latest_written[snapshot] = latest
    return latest
  end

  local lifecycle_availability = { valid = "available", missing = "absent", cached = "cached", unavailable = "unavailable", invalid = "invalid" }

  local function source_availability(status, problem)
    if problem and problem.code == "future_schema" then return "unsupported" end
    return lifecycle_availability[status] or "absent"
  end

  --- Observation order, as pools sort: the monotonic stamp, then the id.
  local function observed_before(a, b)
    return a.observed_mono_ns .. a.observation_id < b.observed_mono_ns .. b.observation_id
  end

  --- The lifecycle facet from the lead's snapshot and the children's beside
  --- it, as Rust's lifecycle_from_reads and LifecycleView::assemble build it.
  --- The lead's file is read first and decides: while it is unavailable,
  --- invalid or unsupported, the facet says so and shows no children's
  --- evidence. Otherwise a children's file that cannot be used is reported
  --- and left out. Without a lead's file, the children's decides. A file this
  --- plugin could not read again is used as the copy it read last (`cached`),
  --- which Rust, reading once, never has. A facet that shows evidence takes
  --- `latest_prompt` and question answers from the lead's prompt record, or
  --- reports that record when it cannot be used.
  local function lifecycle_facet(snapshot, status, problem, now_unix_ns, children, children_status, children_problem, prompts, prompts_problem)
    local lead_availability = source_availability(status, problem)
    local children_availability = source_availability(children_status or "missing", children_problem)
    local facet = { availability = lead_availability, observations = {}, requests = {}, retention_floors = {}, diagnostics = {} }
    local lead_snapshot, children_snapshot = snapshot, nil
    if problem then facet.diagnostics[1] = problem end
    if lead_availability == "available" or lead_availability == "cached" or lead_availability == "absent" then
      if children_problem then facet.diagnostics[#facet.diagnostics + 1] = children_problem end
      children_snapshot = children
      if lead_availability == "absent" then facet.availability = children_availability end
    end
    if not lead_snapshot and not children_snapshot then return facet end
    if prompts_problem then facet.diagnostics[#facet.diagnostics + 1] = prompts_problem end
    facet.snapshot_id = lead_snapshot and lead_snapshot.snapshot_id or nil
    for _, source in ipairs({ { "lead", lead_snapshot }, { "child", children_snapshot } }) do
      local name_prefix, current = source[1], source[2]
      if current then
        for _, name in ipairs({ "requests", "general" }) do
          local pool = current.pools[name]
          local floor = pool.retention_floor_mono_ns
          if floor then facet.retention_floors[name_prefix .. "_" .. name] = floor end
          for _, item in ipairs(pool.observations) do
            -- A child's observation in lifecycle.json is left out: only a
            -- writer from before children had their own file put one there.
            if name_prefix == "child" or item.actor.kind == "lead" then
              local copy = deep_copy(item)
              copy.pool = (name_prefix == "child" and "child_" or "") .. name
              facet.observations[#facet.observations + 1] = copy
            end
          end
        end
      end
    end
    for _, item in ipairs(facet.observations) do
      if now_unix_ns and now_unix_ns < item.written_at_unix_ns and #facet.diagnostics < 8 then
        facet.diagnostics[#facet.diagnostics + 1] = diagnostic("clock_skew", "lifecycle write time is ahead of UTC")
      end
    end
    table.sort(facet.observations, observed_before)
    facet.requests = request_evidence(facet.observations, (lead_snapshot or children_snapshot).provider)
    -- The later of prompts.json's latest prompt and the newest lead prompt the
    -- pools still hold, as Rust's LifecycleView::with_prompts takes it.
    local latest = prompts and prompts.latest or nil
    for index = #facet.observations, 1, -1 do
      local item = facet.observations[index]
      if item.kind == "prompt_submitted" and item.actor.kind == "lead" then
        if not latest or observed_before(latest, item) then latest = item end
        break
      end
    end
    if latest then
      facet.latest_prompt = { observation_id = latest.observation_id, observed_mono_ns = latest.observed_mono_ns,
        written_at_unix_ns = latest.written_at_unix_ns }
    end
    -- A question's answers, matched by call id whatever turn they came in.
    if prompts then
      for _, group in ipairs(facet.requests) do
        local call = group.correlation and group.correlation.tool_call_id
        if call and group.answer_observation_ids then
          local seen = {}
          for _, answer in ipairs(prompts.answers) do
            if answer.tool_call_id == call and not seen[answer.observation_id] then
              seen[answer.observation_id] = true
              group.answer_observation_ids[#group.answer_observation_ids + 1] = answer.observation_id
            end
          end
          table.sort(group.answer_observation_ids)
        end
      end
    end
    return facet
  end

  -- ── Pane identity ───────────────────────────────────────────────────────────
  -- A writer names a pane by the id it reads from its own $WEZTERM_PANE. A GUI
  -- attached to a mux server over a unix domain gives its client panes fresh
  -- local ids, so pane:pane_id() there names a different pane than the writer
  -- did. The fix is a published identity: the attention command emits the
  -- pane's WEZTERM_PANE and, once a launch has claimed it, WEZTERM_ATTENTION
  -- user vars via OSC 1337 SetUserVar, and pane:get_user_vars() returns them
  -- for local and mux-client panes alike.

  local function canonical_pane_id(value)
    if type(value) ~= "string" then return nil end
    local max_digits = protocol and protocol.limits.pane_id_max_digits or 20
    if #value > max_digits or not value:match("^%d+$") then return nil end
    if #value > 1 and value:sub(1, 1) == "0" then return nil end
    return value
  end

  local function pane_call(pane, name)
    local fn = pane and pane[name]
    if type(fn) ~= "function" then return false, nil end
    local ok, result = pcall(fn, pane)
    if not ok then return false, nil end
    return true, result
  end

  local function pane_method(pane, name)
    local ok, result = pane_call(pane, name)
    if not ok then return nil end
    return result
  end

  -- ── Domains ─────────────────────────────────────────────────────────────────
  -- WezTerm runs the "local" domain, every exec domain, every WSL domain and
  -- every serial port as a LocalDomain: this GUI's own mux numbers the pane, and
  -- a process inside reads that same number from $WEZTERM_PANE. There,
  -- pane_id() is the truth. Every other domain is a client of some other mux,
  -- whose panes this GUI renumbered, so only what the pane published says which
  -- pane it is.
  --
  -- The domain lists are read from the config table when first needed after it
  -- was handed to apply_to_config, not while apply_to_config runs: a config
  -- that sets unix_domains or exec_domains after calling it is the same config.

  local function trimmed_directory(path)
    return (path:gsub("(.)/+$", "%1"))
  end

  --- Where WezTerm puts a unix domain's socket when the domain names none:
  --- RUNTIME_DIR/sock, RUNTIME_DIR being $XDG_RUNTIME_DIR/wezterm where the
  --- platform has a runtime directory (not macOS or Windows) and
  --- ~/.local/share/wezterm otherwise. Nil on Windows, where no attention
  --- writer runs.
  local function default_unix_socket()
    local triple = type(wezterm.target_triple) == "string" and wezterm.target_triple or ""
    if triple:find("windows", 1, true) then return nil end
    if not triple:find("darwin", 1, true) then
      local runtime = os.getenv("XDG_RUNTIME_DIR")
      if runtime and runtime:sub(1, 1) == "/" then
        return trimmed_directory(runtime) .. "/wezterm/sock"
      end
    end
    local home = context.home_dir
    if type(home) ~= "string" or home:sub(1, 1) ~= "/" then return nil end
    return trimmed_directory(home) .. "/.local/share/wezterm/sock"
  end

  local function names_of(list, into)
    if type(list) ~= "table" then return end
    for _, domain in ipairs(list) do
      if type(domain) == "table" and type(domain.name) == "string" then
        into[domain.name] = domain
      end
    end
  end

  local domain_facts
  local function current_domain_facts()
    if domain_facts then return domain_facts end
    local facts = { locals = { ["local"] = true }, wsl_defaults = false, sockets = {} }
    local config = M._active_config
    local ok = type(config) ~= "table" or pcall(function()
      local named = {}
      names_of(config.exec_domains, named)
      names_of(config.serial_ports, named)
      -- Without a wsl_domains list WezTerm makes one "WSL:<distro>" domain per
      -- installed distribution; with one, the list is all there is.
      if type(config.wsl_domains) == "table" then
        names_of(config.wsl_domains, named)
      else
        facts.wsl_defaults = true
      end
      for name in pairs(named) do facts.locals[name] = true end
      -- An unset unix_domains is WezTerm's one implicit domain, "unix".
      local unix_domains = config.unix_domains
      if unix_domains == nil then unix_domains = { { name = "unix" } } end
      local listed = {}
      names_of(unix_domains, listed)
      for name, domain in pairs(listed) do
        -- A proxied domain reaches its mux through a command, often on another
        -- host; the socket on this machine, if any, is a different mux.
        if domain.proxy_command == nil then
          if domain.socket_path == nil then
            facts.sockets[name] = default_unix_socket()
          elseif type(domain.socket_path) == "string" and domain.socket_path:sub(1, 1) == "/" then
            facts.sockets[name] = domain.socket_path
          end
        end
      end
    end)
    if not ok then facts = { locals = { ["local"] = true }, wsl_defaults = false, sockets = {} } end
    domain_facts = facts
    return facts
  end

  --- Forget what was read from the config, so the next question reads it again.
  local function refresh_domain_facts()
    domain_facts = nil
  end

  local function is_local_domain(name)
    if type(name) ~= "string" then return false end
    local facts = current_domain_facts()
    return facts.locals[name] == true or (facts.wsl_defaults and name:sub(1, 4) == "WSL:")
  end

  --- The socket of the mux behind a unix domain, or nil when there is none on
  --- this machine to publish through.
  local function unix_domain_socket(name)
    return current_domain_facts().sockets[name]
  end

  --- Does `address` name this GUI's own mux? A local pane runs in it, so an
  --- identity naming any other is output the pane printed, not its own:
  --- "own", "other", or "unknown" while this GUI is still asking who it is
  --- and its socket's realm does not settle it. "own" as well when this GUI
  --- has nothing to check against.
  local function own_mux_verdict(address)
    local status, realm_id, incarnation_id = context.own_mux_identity()
    if not realm_id then return "own" end
    if address.realm_id == realm_id
        and (incarnation_id == nil or address.incarnation_id == incarnation_id) then
      return "own"
    end
    if status == "pending" then return "unknown" end
    return "other"
  end

  local function unclaimed_read(id, domain)
    if domain ~= nil and context.remote and type(context.remote.entry) == "function"
        and context.remote.entry(domain) ~= nil then
      return { kind = "unclaimed", marker_id = id, cache_key = id, remote_domain = domain }
    end
    local realm_id, incarnation_id
    if domain ~= nil and type(context.domain_mux_identity) == "function" then
      realm_id, incarnation_id = context.domain_mux_identity(domain)
    end
    if realm_id and incarnation_id then
      local address = { realm_id = realm_id, incarnation_id = incarnation_id, pane_id = id }
      return {
        kind = "unclaimed",
        address = address,
        marker_id = id,
        cache_key = address_cache_key(address),
      }
    end
    return { kind = "unclaimed", marker_id = id, cache_key = id }
  end

  local function resolve_pane_read(pane)
    if not pane then
      return { kind = "invalid", diagnostic = invalid("pane is unavailable") }
    end
    local vars_ok, vars = pane_call(pane, "get_user_vars")
    if not vars_ok then
      return {
        kind = "invalid",
        diagnostic = diagnostic("probe_unavailable", "pane user variables are unavailable"),
      }
    end
    local domain = pane_method(pane, "get_domain_name")
    -- User vars are set by whatever the pane prints, and a local pane can print
    -- another pane's identity: a catted file, the prompt of a shell on another
    -- host. In a local domain the id is known, so a var naming a different pane
    -- is not this pane's.
    local local_id = is_local_domain(domain)
      and canonical_pane_id(tostring(pane_method(pane, "pane_id"))) or nil
    if type(vars) == "table" and vars.WEZTERM_ATTENTION ~= nil then
      local wire, wire_diagnostic = parse_wire_json(vars.WEZTERM_ATTENTION)
      if not wire then return { kind = "invalid", diagnostic = wire_diagnostic } end
      if local_id and wire.address.pane_id ~= local_id then
        return { kind = "invalid", diagnostic = invalid(
          "WEZTERM_ATTENTION names pane " .. wire.address.pane_id .. ", not this local pane",
          { pane_id = local_id }) }
      end
      local verdict = local_id and own_mux_verdict(wire.address)
      if verdict == "other" then
        return { kind = "invalid", diagnostic = invalid(
          "WEZTERM_ATTENTION names a pane of another mux, not this GUI's local pane",
          { pane_id = local_id }) }
      elseif verdict == "unknown" then
        -- Not wrong yet, only not known: nothing to log, and nothing read.
        return { kind = "invalid", deferred = true, diagnostic = diagnostic("probe_unavailable",
          "this GUI's own mux identity is not known yet, so the pane's cannot be checked",
          { pane_id = local_id }) }
      end
      -- A domain whose records are read from its own machine: the identity
      -- must name the mux running there, as that machine last said.
      local remote_verdict = context.remote.verdict(domain, wire.address)
      if remote_verdict == "other" then
        return { kind = "invalid", diagnostic = invalid(
          "WEZTERM_ATTENTION names a pane of another mux than the one behind domain " .. domain) }
      elseif remote_verdict == "unknown" then
        -- What the pane names goes with it, for the first fetch to read.
        return { kind = "invalid", deferred = true, remote_domain = domain,
          address = wire.address, launch_id = wire.launch_id,
          diagnostic = diagnostic("probe_unavailable", "the mux behind domain " .. domain
            .. " has not said which it is yet, so the pane's identity cannot be checked") }
      end
      return {
        kind = "claimed",
        address = wire.address,
        launch_id = wire.launch_id,
        marker_id = wire.address.pane_id,
        cache_key = address_cache_key(wire.address),
        -- The domain whose machine holds the records, for a pane read from there.
        remote_domain = remote_verdict and domain or nil,
      }
    end

    -- Known, and with nothing to read: no launch has claimed the pane.
    if local_id then return unclaimed_read(local_id, domain) end
    local published = type(vars) == "table" and canonical_pane_id(vars.WEZTERM_PANE) or nil
    if published then return unclaimed_read(published, domain) end
    return { kind = "unpublished", domain = domain or "?" }
  end

  local function same_target(left, right)
    if not left or not right or left.kind ~= right.kind then return false end
    if left.kind == "binding" then return left.binding_id == right.binding_id end
    return left.kind == "launch"
  end

  local function effective_attention_type(activity_type, review)
    if not review then return activity_type end
    local priority = M._active_priority_map or { thinking = 1, review = 2, stop = 3, notify = 4 }
    if not activity_type or (priority.review or 0) > (priority[activity_type] or 0) then
      return "review"
    end
    return activity_type
  end

  local function empty_view(read, diagnostics, records)
    local unavailable = diagnostics_have_unavailable_io(diagnostics)
    records = records or {}
    return {
      address = read.address,
      launch_id = read.launch_id,
      marker_id = read.marker_id,
      cache_key = read.cache_key,
      binding_id = records.pointer and records.pointer.binding_id or nil,
      type = nil,
      activity_type = nil,
      frame = nil,
      source = nil,
      subagents = 0,
      subagents_uncertain = false,
      review = false,
      muted = false,
      binding_phase = nil,
      pane_presence = unavailable and "unavailable" or "present",
      reader_confidence = "unconfirmed",
      binding_health = health_from_diagnostics(diagnostics),
      diagnostics = diagnostics,
      _records = records,
    }
  end

  --- Whether an end record ends this binding record, the rule the writer
  --- applies. An end ends the binding event it names in `binding_event_id`,
  --- whatever the clocks say: the monotonic clock restarts at boot, so an end
  --- written after a reboot carries a smaller stamp than a binding recorded
  --- before it. An end observed at or after the binding ends it too. Any
  --- other end belongs to an earlier binding of the same id, which a resume
  --- replaced.
  local function ends_binding(binding_end, binding)
    return (binding_end.binding_event_id ~= nil
        and binding_end.binding_event_id == binding.event_id)
      or binding_end.observed_mono_ns >= binding.observed_mono_ns
  end

  -- The coverages whose count is not known, which the tab shows as "+?".
  local uncertain_coverage = { invalid = true, unsupported = true, unavailable = true }

  --- The running sub-agents of a binding with record `binding`, from its
  --- child presence set `set` as the record reader returned it (`status` and
  --- `problem`), and its end record `binding_end` whether or not that end
  --- still ends it, with that read's `end_status` and `end_problem`. Returns
  --- { coverage, count, waiting, uncertain, diagnostics }.
  ---
  --- The writer alone decides which children are in the set, and a reader
  --- only counts them. The one counting rule a reader applies is the binding's end:
  --- nothing is counted while the end ends the binding, or while the set has
  --- not applied it. Every write applies the end first, so a set that has not
  --- was written before the end, and what it holds belongs to the lifetime
  --- the end closed. An end that cannot be read, with no earlier read of it
  --- to fall back on, leaves the count unknown. A set or an end read before,
  --- handed back when the file cannot be read now, is counted the same way.
  local function children_facet(set, status, problem, binding, binding_end, end_status, end_problem)
    local facet = { coverage = "known", count = 0, waiting = 0, uncertain = false, diagnostics = {} }
    local supported = list_contains(protocol.enums.subagent_providers, binding.provider)
    if problem then facet.diagnostics[1] = problem end
    if supported and set and set.provider ~= binding.provider then
      set, status = nil, "invalid"
      facet.diagnostics[#facet.diagnostics + 1] = invalid("child presence provider differs from its binding")
    end
    -- An ended binding has no running children whoever its provider is.
    if binding_end and ends_binding(binding_end, binding) then
      facet.coverage = "ended"
      return facet
    end
    if not supported then
      facet.coverage = "none"
      return facet
    end
    local failed_status, failed_problem = status, problem
    if not binding_end and (end_status == "unavailable" or end_status == "invalid") then
      failed_status, failed_problem = end_status, end_problem
    end
    if failed_status == "unavailable" then
      facet.coverage = "unavailable"
    elseif failed_status == "invalid" then
      facet.coverage = failed_problem and failed_problem.code == "future_schema" and "unsupported" or "invalid"
    end
    facet.uncertain = uncertain_coverage[facet.coverage] == true
    if not set or facet.uncertain then return facet end
    if binding_end and not (set.lifetime_end and set.lifetime_end.event_id == binding_end.event_id) then
      return facet
    end
    for _, child in ipairs(set.live) do
      facet.count = facet.count + 1
      if child.status == "waiting" then facet.waiting = facet.waiting + 1 end
    end
    return facet
  end

  local function read_poll_cached(poll_cache, path, kind, expected, required, previous)
    local entry = poll_cache and poll_cache[path]
    if entry then return entry.record, entry.diagnostic end
    local record, diag, status = read_expected_record_cached(
      path, kind, expected, required, previous)
    if poll_cache and status ~= "unavailable" then
      poll_cache[path] = { record = record, diagnostic = diag }
    end
    return record, diag
  end

  local function read_view_at(read, now_unix_ns, opts)
    if read.kind == "unclaimed" then
      if not protocol or not read.address then return nil end
      local diagnostics = {}
      local dir = (opts and opts.dir) or M._active_dir or defaults.dir
      local address = read.address
      local previous = opts and opts.previous_view or nil
      local previous_review = nil
      if previous and previous.launch_id == nil and same_address(previous.address, address) then
        previous_review = previous._records and previous._records.user_review or nil
      end
      local record, review_diagnostic = read_expected_record_cached(
        v2_pane_root(dir, address) .. "/reviews/" .. user_review_owner_key .. ".json",
        "review", { address = address }, false, previous_review)
      collect_diagnostic(diagnostics, review_diagnostic)
      if not record or record.owner_key ~= user_review_owner_key then
        if #diagnostics > 0 then return empty_view(read, diagnostics, { reviews = {} }) end
        return nil
      end
      return {
        address = address,
        launch_id = nil,
        marker_id = read.marker_id,
        cache_key = read.cache_key,
        type = "review",
        activity_type = nil,
        frame = nil,
        label = nil,
        source = nil,
        provider = nil,
        subagents = 0,
        subagents_uncertain = false,
        review = true,
        muted = false,
        binding_phase = nil,
        pane_presence = "present",
        reader_confidence = "confirmed",
        binding_health = health_from_diagnostics(diagnostics),
        diagnostics = diagnostics,
        _records = { reviews = { [user_review_owner_key] = record }, user_review = record },
      }
    end
    local diagnostics = {}
    local previous = opts and opts.previous_view or nil
    local previous_records = {}
    if previous and previous.launch_id == read.launch_id
        and same_address(previous.address, read.address) then
      previous_records = previous._records or {}
    end
    local records = { reviews = {} }
    if not protocol then
      collect_diagnostic(diagnostics, diagnostic(
        "probe_unavailable", "v2 protocol manifest is unavailable",
        { detail = tostring(protocol_load_error) }))
      return empty_view(read, diagnostics, records)
    end

    local dir = (opts and opts.dir) or M._active_dir or defaults.dir
    local address = read.address
    local pane_root = v2_pane_root(dir, address)
    local realm_path = dir .. "/v2/realms/" .. address.realm_id .. "/realm.json"
    local incarnation_path = dir .. "/v2/realms/" .. address.realm_id
      .. "/incarnations/" .. address.incarnation_id .. "/incarnation.json"
    local claim_path = pane_root .. "/claim.json"

    local poll_cache = opts and opts.poll_cache or nil
    local function read_rec(slot, path, kind, expected, required, prev, use_poll_cache)
      local record, diag, status
      if use_poll_cache then
        record, diag = read_poll_cached(poll_cache, path, kind, expected, required, prev)
      else
        record, diag, status = read_expected_record_cached(path, kind, expected, required, prev)
      end
      records[slot] = record
      collect_diagnostic(diagnostics, diag)
      return record, diag, status
    end

    local realm = read_rec("realm", realm_path, "realm", { realm_id = address.realm_id },
      true, previous_records.realm, true)
    local incarnation = read_rec("incarnation", incarnation_path, "incarnation", {
      realm_id = address.realm_id, incarnation_id = address.incarnation_id,
    }, true, previous_records.incarnation, true)
    local claim = read_rec("claim", claim_path, "claim", {
      address = address, launch_id = read.launch_id,
    }, true, previous_records.claim)
    if not realm or not incarnation or not claim then
      return empty_view(read, diagnostics, records)
    end

    local launch_root = pane_root .. "/launches/" .. read.launch_id
    local launch_identity = { address = address, launch_id = read.launch_id }
    local pointer, pointer_diagnostic = read_rec("pointer", launch_root .. "/current-binding.json",
      "current_binding", launch_identity, false, previous_records.pointer)
    if pointer_diagnostic and not pointer then return empty_view(read, diagnostics, records) end

    local binding, activity_clear, binding_end, end_problem, end_status
    local activity_fence_valid = true
    local current_target = { kind = "launch" }
    local records_root = launch_root
    local previous_binding_records = {}
    if not pointer_diagnostic then
      records.selection_target = pointer and { kind = "binding", binding_id = pointer.binding_id } or { kind = "launch" }
    end
    if pointer and previous_records.pointer
        and previous_records.pointer.binding_id == pointer.binding_id then
      previous_binding_records = previous_records
    end
    local binding_identity
    if pointer then
      current_target = { kind = "binding", binding_id = pointer.binding_id }
      binding_identity = { address = address, launch_id = read.launch_id, binding_id = pointer.binding_id }
      records_root = binding_root(dir, address, read.launch_id, pointer.binding_id)
      binding = read_rec("binding", records_root .. "/binding.json", "binding",
        binding_identity, true, previous_binding_records.binding)
      if not binding then return empty_view(read, diagnostics, records) end

      binding_end, end_problem, end_status = read_rec("binding_end", records_root .. "/end.json",
        "binding_end", binding_identity, false, previous_binding_records.binding_end)
      local activity_clear_diagnostic
      activity_clear, activity_clear_diagnostic = read_rec("activity_clear",
        records_root .. "/activity-clear.json", "activity_clear",
        binding_identity, false, previous_binding_records.activity_clear)
      if activity_clear_diagnostic and not activity_clear then activity_fence_valid = false end
    end

    local previous_selected_records = pointer and previous_binding_records or previous_records
    local activity = read_rec("activity", records_root .. "/activity.json", "activity",
      launch_identity, false, previous_selected_records.activity)
    if activity and not same_target(activity.target, current_target) then
      collect_diagnostic(diagnostics, identity_diagnostic("activity", records_root .. "/activity.json"))
      activity = nil
      records.activity = nil
    end
    if not activity_fence_valid then
      activity = nil
    elseif activity and activity_clear
        and activity.observed_mono_ns <= activity_clear.observed_mono_ns then
      activity = nil
    end

    local acknowledgement = read_rec("acknowledgement", records_root .. "/ack.json",
      "acknowledgement", launch_identity, false, previous_selected_records.acknowledgement)

    -- A stop the user has not seen stays under the later activity the writer
    -- kept it beneath. The pane shows it while that activity does not outrank
    -- a stop and the user has acknowledged neither.
    local unseen_stop = activity and activity.unseen_stop
    if unseen_stop and activity_clear and unseen_stop.observed_mono_ns <= activity_clear.observed_mono_ns then
      unseen_stop = nil
    end
    if unseen_stop and not (acknowledgement and same_target(acknowledgement.target, activity.target)
        and (acknowledgement.activity_event_id == activity.event_id
          or acknowledgement.activity_event_id == unseen_stop.event_id)) then
      local priority = M._active_priority_map or { thinking = 1, review = 2, stop = 3, notify = 4 }
      if (priority[activity.type] or 0) <= (priority.stop or 0) then
        activity = {
          kind = activity.kind, schema = activity.schema, address = activity.address,
          launch_id = activity.launch_id, target = activity.target, type = "stop",
          event_id = unseen_stop.event_id, source = unseen_stop.source,
          observed_mono_ns = unseen_stop.observed_mono_ns,
          written_at_unix_ns = unseen_stop.written_at_unix_ns,
          frame = unseen_stop.frame, label = unseen_stop.label,
        }
      end
    end

    local activity_expiry_unix_ns
    if activity and activity.ttl_ms then
      local expired, age_error, boundary =
        age_exceeds_ms(now_unix_ns, activity.written_at_unix_ns, activity.ttl_ms)
      if age_error then
        collect_diagnostic(diagnostics, diagnostic(
          age_error, "activity wall age is not trustworthy", { event_id = activity.event_id }))
        activity = nil
      elseif expired then
        activity = nil
      elseif boundary then
        activity_expiry_unix_ns = boundary
      end
    end

    if activity and acknowledgement then
      if not same_target(acknowledgement.target, activity.target) then
        collect_diagnostic(diagnostics, identity_diagnostic(
          "acknowledgement", records_root .. "/ack.json"))
      elseif acknowledgement.activity_event_id == activity.event_id then
        activity = nil
      end
    end

    local review = false
    local reviews, review_diagnostics = read_record_collection(
      pane_root .. "/reviews/*.json", "review", { address = address },
      previous_records.reviews, "owner_key", opts)
    records.reviews = reviews
    for _, item in ipairs(review_diagnostics) do collect_diagnostic(diagnostics, item) end
    for _ in pairs(reviews) do
      review = true
      break
    end

    -- The user's mute is a fact beside the pane's attention, not a change to
    -- it: the tab bar decides what a muted pane shows.
    local mute = read_rec("mute", pane_root .. "/mute.json", "mute",
      { address = address }, false, previous_records.mute)

    -- Children are counted from the one set the writer keeps per binding, read
    -- and reused like every other record. A provider that runs no sub-agents
    -- has no set to read.
    local children = { count = 0, waiting = 0, uncertain = false }
    if binding then
      local set, set_problem, set_status
      if list_contains(protocol.enums.subagent_providers, binding.provider) then
        set, set_problem, set_status = read_expected_record_cached(
          records_root .. "/children.json", "child_presence_set",
          binding_identity, false, previous_binding_records.children)
      end
      records.children = set
      children = children_facet(set, set_status, set_problem, binding, binding_end, end_status, end_problem)
      for _, item in ipairs(children.diagnostics) do collect_diagnostic(diagnostics, item) end
    end

    local unavailable = diagnostics_have_unavailable_io(diagnostics)
    local activity_type = activity and activity.type or nil
    -- A child waiting on a permission prompt cannot go on without the user, so
    -- its prompt shows over the lead's turn end, held or not, while it waits.
    -- Otherwise a hold means the lead wakes itself when its own work ends.
    local turn_end_held, shown_type = false, activity_type
    if activity_type == "stop" and children.waiting > 0 then
      shown_type = "notify"
    elseif activity and activity.hold_notes then
      for _, note in pairs(activity.hold_notes) do
        if note.hold then turn_end_held, shown_type = true, "thinking" end
      end
    end
    local quiet_note = false
    for _, note in pairs(activity and activity.hold_notes or {}) do
      if note.quiet then quiet_note = true end
    end
    -- An Agy lead can pause without ending its turn while a background command
    -- or sub-agent still runs. Hide only the working mark when no sub-agent is
    -- reliably running; keep waiting children as notify and active or uncertain
    -- counts as working.
    if activity_type == "thinking" and activity.source == "agy" and binding
        and binding.provider == "agy" and activity.label == "paused"
        and not turn_end_held then
      if children.waiting > 0 then
        shown_type = "notify"
      elseif children.count == 0 and not children.uncertain and not unavailable then
        shown_type = nil
      end
    end
    local turn_end_quiet = shown_type == "stop" and quiet_note
    if turn_end_quiet and review then
      shown_type, turn_end_quiet = "review", false
    end
    local effective_type = effective_attention_type(shown_type, review)
    -- A lead's turn that a quiet check proved an application's when it
    -- started, while the pane shows its thinking. A held turn end shows
    -- thinking too, but is a stop.
    local thinking_quiet = effective_type == "thinking" and activity_type == "thinking" and quiet_note
    -- The lead's lifecycle snapshot, the one its children write beside it
    -- when the provider runs sub-agents, and the lead's prompt record.
    local snapshot, snapshot_problem, snapshot_status
    local children_snapshot, children_problem, children_status
    local prompts, prompts_problem, prompts_status
    if binding then
      local identity = { address = address, launch_id = read.launch_id, binding_id = pointer.binding_id }
      snapshot, snapshot_problem, snapshot_status = read_expected_record_cached(
        records_root .. "/lifecycle.json", "lifecycle_snapshot", identity, false, previous_binding_records.lifecycle)
      prompts, prompts_problem, prompts_status = read_expected_record_cached(
        records_root .. "/prompts.json", "lead_prompts", identity, false, previous_binding_records.prompts)
      if snapshot and snapshot.provider ~= binding.provider then
        snapshot, snapshot_problem, snapshot_status = nil, invalid("lifecycle provider differs from its binding"), "invalid"
      end
      if list_contains(protocol.enums.subagent_providers, binding.provider) then
        children_snapshot, children_problem, children_status = read_expected_record_cached(
          records_root .. "/children-lifecycle.json", "child_lifecycle_snapshot", identity, false,
          previous_binding_records.children_lifecycle)
        if children_snapshot and children_snapshot.provider ~= binding.provider then
          children_snapshot, children_problem, children_status = nil, invalid("lifecycle provider differs from its binding"), "invalid"
        end
      end
    end
    records.lifecycle = snapshot
    records.children_lifecycle = children_snapshot
    records.prompts = prompts
    -- The record reader hands back the previous snapshot table when a file's
    -- bytes have not changed, and then the facet built last poll is still the
    -- facet: copying and grouping every observation again would give the same
    -- tables. It is reused only while each file is the table it was, or is
    -- still absent, and at least one is there. Only the clock can change it
    -- then, through the clock-skew diagnostics, so it is reused only while
    -- neither poll saw any.
    local function as_before(current, status, before)
      if status == "missing" then return before == nil end
      return status == "valid" and current == before
    end
    local function written_after_now(current)
      return current and now_unix_ns and now_unix_ns < latest_written_unix_ns(current)
    end
    local badge_acknowledgement
    local raw_activity = records.activity
    if acknowledgement and raw_activity and same_target(acknowledgement.target, current_target)
      and same_target(raw_activity.target, current_target)
      and acknowledgement.activity_event_id == raw_activity.event_id then
      badge_acknowledgement = {
        activity_event_id = acknowledgement.activity_event_id,
        event_id = acknowledgement.event_id,
        target = deep_copy(acknowledgement.target),
        written_at_unix_ns = acknowledgement.written_at_unix_ns,
      }
    end
    local lifecycle
    local previous_lifecycle = previous and previous.lifecycle
    if (snapshot or children_snapshot) and previous_lifecycle
        and as_before(snapshot, snapshot_status, previous_binding_records.lifecycle)
        and as_before(children_snapshot, children_status or "missing", previous_binding_records.children_lifecycle)
        and as_before(prompts, prompts_status or "missing", previous_binding_records.prompts)
        and previous_lifecycle.availability == "available"
        and #previous_lifecycle.diagnostics == 0
        and not written_after_now(snapshot) and not written_after_now(children_snapshot) then
      lifecycle = previous_lifecycle
      -- Another view may hold the same facet, from a read that overlapped this
      -- one, so it is copied rather than changed.
      if not deep_equal(lifecycle.badge_acknowledgement, badge_acknowledgement) then
        lifecycle = {}
        for name, value in pairs(previous_lifecycle) do lifecycle[name] = value end
        lifecycle.badge_acknowledgement = badge_acknowledgement
      end
    else
      lifecycle = lifecycle_facet(snapshot, snapshot_status, snapshot_problem, now_unix_ns,
        children_snapshot, children_status, children_problem, prompts, prompts_problem)
      lifecycle.badge_acknowledgement = badge_acknowledgement
    end

    return {
      address = address,
      launch_id = read.launch_id,
      marker_id = read.marker_id,
      cache_key = read.cache_key,
      binding_id = pointer and pointer.binding_id or nil,
      provider = binding and binding.provider or nil,
      provider_session_id = binding and binding.provider_session_id or nil,
      transcript_path = binding and binding.transcript_path or nil,
      -- The profile folder the binding's agent ran under, "" when it ran
      -- under none; a session file can sit in another profile's folder.
      config_dir = binding and (binding.config_dir or "") or nil,
      event_id = activity and activity.event_id or nil,
      lifecycle = lifecycle,
      type = effective_type,
      activity_type = activity_type,
      turn_end_held = turn_end_held,
      turn_end_quiet = turn_end_quiet,
      thinking_quiet = thinking_quiet,
      frame = effective_type == activity_type and activity and activity.frame or nil,
      -- The label of the activity the pane shows, so it goes with its frame:
      -- a review, a hold or a waiting child's notify that shows another
      -- state leaves it out.
      label = effective_type == activity_type and activity and activity.label or nil,
      source = activity and activity.source or nil,
      subagents = children.count,
      subagents_uncertain = children.uncertain,
      review = review,
      muted = mute ~= nil,
      binding_phase = binding_end and binding and ends_binding(binding_end, binding)
        and "ended" or (binding and "active" or nil),
      pane_presence = unavailable and "unavailable" or "present",
      reader_confidence = unavailable and "unconfirmed" or "confirmed",
      binding_health = health_from_diagnostics(diagnostics),
      diagnostics = diagnostics,
      next_wakeup_unix_ns = activity and activity_expiry_unix_ns or nil,
      _records = records,
    }
  end

  local function saw_clock_skew(view)
    for _, list in ipairs({ view.diagnostics, view.lifecycle and view.lifecycle.diagnostics }) do
      for _, item in ipairs(list or {}) do
        if item.code == "clock_skew" then return true end
      end
    end
    return false
  end

  --- Read a pane's view as of `now_unix_ns`. A poll samples UTC once and then
  --- reads its panes, so a record written after the sample and before its
  --- read carries a write time ahead of the sample, which reads as a clock
  --- that is ahead. `opts.resample_utc`, when given, is asked once for the time
  --- now; a later time means the record was simply newer than the sample, and
  --- the pane is read again as of that time.
  local function read_attention_view(read, now_unix_ns, opts)
    local view = read_view_at(read, now_unix_ns, opts)
    if not view then return nil end
    local resample = opts and opts.resample_utc
    if not resample or not now_unix_ns or not saw_clock_skew(view) then return view end
    local later = resample()
    if type(later) ~= "string" or later <= now_unix_ns then return view end
    local again = {}
    for key, value in pairs(opts) do again[key] = value end
    again.resample_utc = nil
    return read_view_at(read, later, again)
  end

  --- The pane id writers name this pane by, or nil when the pane has
  --- published nothing and its local id cannot be trusted to name it.
  function M.pane_marker_id(pane)
    local read = resolve_pane_read(pane)
    if read.kind == "unclaimed" or read.kind == "claimed" then return read.marker_id end
    return nil
  end

  return {
    lifecycle_facet = lifecycle_facet,
    ends_binding = ends_binding,
    children_facet = children_facet,
    is_local_domain = is_local_domain,
    unix_domain_socket = unix_domain_socket,
    refresh_domain_facts = refresh_domain_facts,
    pane_method = pane_method,
    resolve_pane_read = resolve_pane_read,
    read_attention_view = read_attention_view,
  }
end
