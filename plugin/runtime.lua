return function()
  local attention_cache = {}
  local cache_key_by_marker_id = {}
  local marker_id_by_local = {}
  -- GUI-local panes on a domain named in remote_domains, whose keys name
  -- panes of another machine.
  local remote_by_local = {}
  local seen_marker_ids_by_window = {}
  local callback_views_by_window = {}
  --- The coroutine that is telling on_view_change what changed, else false.
  local delivering_views = false
  local function this_coroutine()
    return coroutine.running() or "main"
  end

  --- The key a pane the GUI draws is cached under, from its GUI-local number:
  --- the one the last poll found for it, or nil when that poll found none (a
  --- mux-client pane that has not published its $WEZTERM_PANE) or none has
  --- walked the pane yet.
  local function drawn_pane_key(local_id)
    return marker_id_by_local[local_id] or nil
  end

  --- The key the drawn tab order names a pane by: its drawn key, unless the
  --- pane is on another machine, whose panes this machine's file never names.
  local function published_pane_key(local_id)
    if remote_by_local[local_id] then return nil end
    return drawn_pane_key(local_id)
  end

  local function bind(context)
    local M = context.M
    local defaults = context.defaults
    local wezterm = context.wezterm
    local protocol_api = context.protocol_api
    local protocol = protocol_api.protocol
    local diagnostic = protocol_api.diagnostic
    local v2_pane_root = protocol_api.v2_pane_root
    local read_expected_record = protocol_api.read_expected_record
    local now_ms = protocol_api.now_ms
    local frame_for_now = protocol_api.frame_for_now
    local format_unix_ns20 = protocol_api.format_unix_ns20
    local wezterm_now_unix_ns20 = protocol_api.wezterm_now_unix_ns20
    local seconds_until_after = protocol_api.seconds_until_after
    local report_error_once = context.overlays.report_error_once
    local report_warning_once = context.overlays.report_warning_once
    local withdraw_closed_tab_orders = context.overlays.withdraw_closed_tab_orders
    local reader = context.reader
    local remote = context.remote
    local resolve_pane_read = reader.resolve_pane_read
    local read_attention_view = reader.read_attention_view
    local pane_method = reader.pane_method
    local sample_settled_title = context.titles.sample_settled_title
    local settled_title_state = context.titles.settled_title_state

    local function rebuild_scalar_projection()
      for id in pairs(cache_key_by_marker_id) do cache_key_by_marker_id[id] = nil end
      for _, observations in pairs(seen_marker_ids_by_window) do
        for key, observation in pairs(observations) do
          local id = observation.marker_id
          local previous = cache_key_by_marker_id[id]
          if previous == nil then cache_key_by_marker_id[id] = key
          elseif previous ~= key then cache_key_by_marker_id[id] = false end
        end
      end
    end

    local function observed_in_other_window(key, window_key)
      for other_window, observations in pairs(seen_marker_ids_by_window) do
        if other_window ~= window_key and observations[key] then return true end
      end
      return false
    end

    -- Several polls can be under way at once: listing a pane's review flags,
    -- each question or key action to a window, a child process and an
    -- on_view_change callback that waits all give WezTerm's event loop a turn.
    -- So what a poll found before one of those may be older than what is cached
    -- after it.

    --- What the latest full read of each window left, or has found so far, by
    --- window id: when it began, the state directory, and by cache key the
    --- identity of each claimed pane; by GUI pane id those of panes on other
    --- machines, and the domains they are fetched through. `walking` is when it
    --- came to the pane it is reading, until it has gone through them all. `owed`
    --- holds the options of a poll that came too early to read everything, or
    --- could not tell on_view_change what it read.
    local readings = {}

    --- How long a full read may take over one pane before the window is read
    --- anew. One that waits for a folder that never answers would otherwise be
    --- its last.
    local walk_abandon_ms = 60000

    --- The panes on other machines that any window's latest full read found: one
    --- fetch serves every window that shows its domain. Those of `own` come last,
    --- because the last to name a pane says which launch is fetched, and another
    --- window's reading can be older.
    local function remote_reads(own)
      local reads = {}
      for _, reading in pairs(readings) do
        if reading ~= own then
          for _, read in pairs(reading.remote_reads) do reads[#reads + 1] = read end
        end
      end
      for _, read in pairs(own.remote_reads) do reads[#reads + 1] = read end
      return reads
    end

    --- Reads of one pane are numbered as they start, and a view is cached
    --- unless a read that started later has ended first.
    local reads_started, cached_read = 0, {}
    local function start_read()
      reads_started = reads_started + 1
      return reads_started
    end

    local function cache_view(key, view, number)
      if number < (cached_read[key] or 0) then return end
      cached_read[key] = number
      attention_cache[key] = view
    end

    --- Forget what a pane that is gone showed, unless another window still
    --- shows it. A read of it that is under way does not bring it back.
    local function retire_view(key, window_key)
      if not observed_in_other_window(key, window_key) then cache_view(key, nil, start_read()) end
    end

    --- Did another pane answer to `key` as well when it was last read? Then the
    --- key is not gone with this one, and the next full read decides.
    local function shared_key(key, local_id)
      for other, other_key in pairs(marker_id_by_local) do
        if other ~= local_id and other_key == key then return true end
      end
      return false
    end

    local function observe_pane(window, pane, read)
      if read.kind ~= "claimed" and not (read.kind == "unclaimed" and read.address) then return end
      local window_key = tostring(window:window_id())
      local local_id = tostring(pane_method(pane, "pane_id"))
      local observations = seen_marker_ids_by_window[window_key] or {}
      for key, previous in pairs(observations) do
        if key ~= read.cache_key and type(previous) == "table" and previous.local_id == local_id
            and not shared_key(key, local_id) then
          observations[key] = nil
          retire_view(key, window_key)
        end
      end
      observations[read.cache_key] = {
        kind = read.kind, marker_id = read.marker_id,
        domain = pane_method(pane, "get_domain_name") or "?",
        local_id = local_id, reading = readings[window_key],
      }
      marker_id_by_local[local_id] = read.cache_key
      seen_marker_ids_by_window[window_key] = observations
      rebuild_scalar_projection()
    end

    -- Every field of a cached pane view that can reach the screen or a
    -- consumer. A `redraw` field that changes makes the tab bar draw again; a
    -- `public` field is part of what get_attention_view and on_view_change hand
    -- out. Both read this one list, so a field added here says in one place
    -- whether the bar repaints for it and whether consumers receive it. An
    -- `animated` field changes every second while a spinner turns, so
    -- on_view_change leaves it out: a message for each turn would report
    -- nothing about the pane.
    local function as_count(value) return value or 0 end
    local function as_flag(value) return value == true end
    local view_fields = {
      { name = "type", redraw = true, public = true },
      { name = "frame", redraw = true, public = true, animated = true },
      { name = "activity_type", redraw = true, public = true },
      { name = "label", redraw = true, public = true },
      { name = "turn_end_held", redraw = true, public = true, normal = as_flag },
      { name = "turn_end_quiet", redraw = true, public = true, normal = as_flag },
      { name = "thinking_quiet", redraw = true, public = true, normal = as_flag },
      { name = "event_id", redraw = true, public = true },
      { name = "source", redraw = true, public = true },
      { name = "provider", redraw = true, public = true },
      { name = "subagents", redraw = true, public = true, normal = as_count },
      { name = "subagents_uncertain", redraw = true, public = true, normal = as_flag },
      { name = "review", redraw = true, public = true, normal = as_flag },
      { name = "muted", redraw = true, public = true, normal = as_flag },
      { name = "binding_phase", redraw = true, public = true },
      { name = "pane_presence", redraw = true, public = true },
      { name = "reader_confidence", redraw = true, public = true },
      { name = "binding_health", redraw = true, public = true },
      -- The titles the bar draws around the indicator; not facts about the pane.
      { name = "base_title", redraw = true },
      { name = "settled_title", redraw = true },
      -- Which pane, launch and binding the view describes, and the lifecycle
      -- facts behind it; the bar draws none of them.
      { name = "binding_id", public = true },
      { name = "provider_session_id", public = true },
      { name = "transcript_path", public = true },
      { name = "config_dir", public = true },
      { name = "address", public = true, nested = true },
      { name = "launch_id", public = true },
      { name = "marker_id", public = true },
      { name = "lifecycle", public = true, nested = true },
    }

    local function field_value(view, field)
      local value = view[field.name]
      if field.normal then return field.normal(value) end
      return value
    end

    --- `still` leaves out the fields a spinner changes.
    local function same_cached_attention(a, b, still)
      if not a or not b then return a == b end
      for _, field in ipairs(view_fields) do
        if field.redraw and not (still and field.animated)
            and field_value(a, field) ~= field_value(b, field) then return false end
      end
      return true
    end

    --- Return the panes of the tab holding `target` in a captured tab list. The
    --- poll answers membership from its own inventory; this serves the review
    --- key binding, which has no inventory of its own.
    local function tab_panes_containing_read(tabs, target)
      if not target then return nil end
      for _, tab in ipairs(tabs) do
        -- A captured tab list outlives the tabs in it, so panes() can raise. A
        -- tab that cannot be read cannot be shown to hold this pane, and if it
        -- did hold it that pane is gone, so skipping it answers the question
        -- rather than merely surviving it.
        local panes_ok, panes = pcall(tab.panes, tab)
        if not panes_ok or type(panes) ~= "table" then panes = {} end
        for _, pane in ipairs(panes) do
          local read = resolve_pane_read(pane)
          if read.kind == target.kind and read.cache_key == target.cache_key then
            return panes
          end
        end
      end
      return nil
    end

    -- ── Focus and redraw ────────────────────────────────────────────────────────

    local redraw_disabled = {}

    local function redraw_window_key(window)
      return tostring(window:window_id())
    end

    --- The window's focus as WezTerm answers it now: whether the window has the
    --- keyboard, and then its current pane. Nil when it does not answer, as when
    --- it has closed.
    local function front_pane(window)
      local ok, focused = pcall(window.is_focused, window)
      if not ok then return nil end
      if not focused then return false end
      local pane_ok, pane = pcall(window.active_pane, window)
      if not pane_ok then return nil end
      return true, pane
    end

    --- Ask WezTerm to rebuild every tab title without changing tab selection or
    --- user-owned title and status values.
    ---
    --- When the window exposes a dedicated `redraw_tab_bar()` method, prefer it:
    --- it coalesces a post-status tab-bar rebuild without firing `update-status`
    --- again or emitting terminal focus events. Otherwise fall back to
    --- `ActivateTabRelative(0)`, which re-activates the already-active tab so
    --- stock WezTerm recomputes tab titles without touching status strings or
    --- titles.
    ---
    --- The window is asked for its focus right before the action: a key action
    --- against a background window can emit terminal focus events, so that check
    --- is correctness, not economy. redraw_tab_bar sends none. `pane` only
    --- carries the action.
    --- A host that renders tab titles itself (renderer = "manual", drawing on its
    --- own update-status tick) already repaints without being asked, so
    --- request_redraw = false turns this off and saves the tab-activation pass the
    --- action costs.
    local function request_tab_bar_redraw(window, pane)
      if M._active_request_redraw == false then return false end

      local window_key = redraw_window_key(window)
      if redraw_disabled[window_key] then return false end

      local ok, err
      local ok_fn, redraw_fn = pcall(function() return window.redraw_tab_bar end)
      if ok_fn and type(redraw_fn) == "function" then
        ok, err = pcall(redraw_fn, window)
      else
        if not pane then return false end
        local answered, focused = pcall(window.is_focused, window)
        if not answered or not focused then return false end
        ok, err = pcall(
          window.perform_action, window, wezterm.action.ActivateTabRelative(0), pane)
        -- The pane can have closed since the caller found it, which says
        -- nothing about the window.
        if not ok and not pane_method(pane, "get_domain_name") then return false end
      end

      if not ok then
        redraw_disabled[window_key] = true
        wezterm.log_error("wezterm-attention: tab bar redraw failed: " .. tostring(err))
        return false
      end
      return true
    end

    local ttl_wakeup_by_window = {}
    local publish_schedule_by_realm = {}
    local publish_domains_by_window = {}
    local publish_backoff_seconds = { 2, 5, 10, 30 }
    local tab_source_state = { retry_index = 1, retry_at = 0 }
    local domain_source_by_socket = {}
    local observed_unix_sockets = {}

    local function reset_tab_source()
      tab_source_state = { retry_index = 1, retry_at = 0 }
      domain_source_by_socket = {}
      observed_unix_sockets = {}
    end

    --- The wait before retry number `index`; the last wait repeats.
    local function backoff_delay(index)
      return publish_backoff_seconds[math.min(index, #publish_backoff_seconds)]
    end

    --- After a failure that can pass, when what `state` tracks is tried
    --- again: later each time.
    local function retry_later(state)
      state.retry_at = now_ms() + backoff_delay(state.retry_index) * 1000
      state.retry_index = state.retry_index + 1
    end

    --- The socket of this GUI's own mux: the one the tab source was asked
    --- about, else the one in this GUI's environment. Nil unless it is an
    --- absolute path.
    local function own_socket()
      local socket = tab_source_state.socket or os.getenv("WEZTERM_UNIX_SOCKET")
      if type(socket) == "string" and socket:sub(1, 1) == "/" then return socket end
      return nil
    end

    local function parse_tab_source_response(stdout)
      if not protocol or type(stdout) ~= "string"
          or #stdout > protocol.limits.max_json_bytes then return nil end
      local value = protocol_api.decode_json(stdout)
      if type(value) ~= "table" or value.schema ~= 1 or value.command ~= "tab-source"
          or value.status ~= "ok" or value.complete ~= true then return nil end
      local source = value.result
      if type(source) ~= "table" or type(source.socket_path) ~= "string"
          or source.socket_path:sub(1, 1) ~= "/" or source.socket_path:find("%z")
          or not protocol_api.is_hex64(source.realm_id) or not protocol_api.is_hex64(source.incarnation_id)
          or protocol_api.sha256(source.socket_path) ~= source.realm_id then return nil end
      for key in pairs(source) do
        if key ~= "socket_path" and key ~= "realm_id" and key ~= "incarnation_id" then return nil end
      end
      return source
    end

    --- Can this GUI ask the attention command who it is? Without the writer
    --- the shim can only fail, and the backoff would run it every thirty
    --- seconds for as long as the GUI lives. Without the manifest no answer
    --- can be read.
    local function can_acquire_tab_source(socket)
      return type(socket) == "string" and socket:sub(1, 1) == "/"
        and protocol ~= nil
        and M._active_integration_root ~= nil and M._active_writer_installed == true
        and type(wezterm.run_child_process) == "function"
    end

    --- Has the first run failed, and then the retry after each backoff wait?
    --- Retries go on every thirty seconds, but a window held past this point
    --- would stay out of `attention tabs` for as long as no answer comes.
    local function retries_used_up(state)
      return state.retry_index > #publish_backoff_seconds + 1
    end

    --- What a tab order is published under now: "ready" with the source,
    --- "unavailable" when no answer can come or none came through the whole
    --- backoff, and "pending" while one still can. A failed run schedules
    --- its retry, so until the backoff is used up it is still "pending".
    local function tab_source_status()
      local state = tab_source_state
      if state.source then return "ready", state.source end
      if retries_used_up(state) or not can_acquire_tab_source(own_socket()) then
        return "unavailable"
      end
      return "pending"
    end

    local realm_by_socket = {}

    --- What this GUI knows of its own mux, the one its local panes run in:
    --- the tab-source status, then the realm and incarnation the answer named.
    --- Before an answer the realm is the hash of this GUI's socket path as its
    --- environment spells it, which is the writer's realm whenever that path
    --- is already canonical; the incarnation is not known. Nil realm when this
    --- GUI has no socket to go by.
    local function own_mux_identity()
      local status, source = tab_source_status()
      if source then return status, source.realm_id, source.incarnation_id end
      local socket = own_socket()
      if not socket or not protocol then return status end
      local realm = realm_by_socket[socket]
      if not realm then
        realm = protocol_api.sha256(socket)
        realm_by_socket[socket] = realm
      end
      return status, realm
    end

    local function run_tab_source(socket, state, get_current, report_errors)
      if state.source or state.pending or now_ms() < state.retry_at then return state.source end
      local token = {}
      state.pending = token
      local ok, success, stdout = pcall(wezterm.run_child_process,
        { M._active_integration_root .. "/bin/attention", "tab-source", "--socket", socket })
      if get_current() ~= state or state.pending ~= token then return nil end
      state.pending = nil
      local source = ok and success and parse_tab_source_response(stdout) or nil
      if source then
        state.source = source
      else
        retry_later(state)
        if report_errors then
          report_error_once("tab-source:" .. socket,
            "cannot identify the tab publisher's GUI socket yet; unpublished tab orders wait for a retry")
          if retries_used_up(state) then
            report_error_once("tab-source-used-up:" .. socket,
              "no tab-source answer through the whole backoff; publishing tab orders without source identity")
          end
        end
      end
      return state.source
    end

    local function acquire_tab_source(socket)
      if not can_acquire_tab_source(socket) then return end
      if tab_source_state.socket ~= socket then
        tab_source_state = { socket = socket, retry_index = 1, retry_at = 0 }
      end
      run_tab_source(socket, tab_source_state, function() return tab_source_state end, true)
    end

    local function acquire_domain_source(socket)
      if not can_acquire_tab_source(socket) then return nil end
      if socket == own_socket() then
        acquire_tab_source(socket)
        local _, source = tab_source_status()
        return source
      end
      local state = domain_source_by_socket[socket]
      if not state then
        state = { retry_index = 1, retry_at = 0 }
        domain_source_by_socket[socket] = state
      end
      return run_tab_source(socket, state, function() return domain_source_by_socket[socket] end, false)
    end

    --- The verified realm and incarnation of a local or local-unix domain,
    --- or nil when unknown (or when the domain is remote / proxied). With
    --- `allow_spawn` false or omitted this is a pure table lookup.
    local function domain_mux_identity(domain, allow_spawn)
      if type(domain) ~= "string" or remote.entry(domain) ~= nil then return nil end
      local socket = reader.is_local_domain(domain) and own_socket() or reader.unix_domain_socket(domain)
      local source
      if reader.is_local_domain(domain) or (socket and socket == own_socket()) then
        local _, current = tab_source_status()
        if not current and allow_spawn then
          acquire_tab_source(socket)
          _, current = tab_source_status()
        end
        source = current
      elseif socket then
        local state = domain_source_by_socket[socket]
        source = state and state.source or (allow_spawn and acquire_domain_source(socket) or nil)
      end
      if source then return source.realm_id, source.incarnation_id end
      return nil
    end

    --- Acquire cached mux identities for any attached local unix domains whose
    --- panes were seen unclaimed during poll (or the active pane's domain).
    --- Runs from its own update-status callback, so that no poll waits for a
    --- child process while it goes through the panes.
    local function settle_domain_sources(pane)
      local sockets = {}
      for socket in pairs(observed_unix_sockets) do sockets[socket] = true end
      local domain = pane and pane_method(pane, "get_domain_name") or nil
      if type(domain) == "string" and remote.entry(domain) == nil then
        local socket = reader.unix_domain_socket(domain)
        if socket then sockets[socket] = true end
      end
      for socket in pairs(sockets) do
        local state = domain_source_by_socket[socket]
        if not (state and state.source) then acquire_domain_source(socket) end
      end
    end

    --- The command line that runs `attention` from the integration `root`
    --- with `arguments`, against the state directory `dir`. The directory is
    --- handed over rather than left to the child's environment, which is
    --- this GUI's and may name no root or another one. WezTerm's own
    --- directory goes first on PATH, for the `wezterm cli` a publication runs.
    local function attention_argv(root, dir, arguments)
      local argv = { "env", "WEZTERM_ATTENTION_DIR=" .. dir }
      local executable_dir = wezterm.executable_dir
      if type(executable_dir) == "string" and executable_dir ~= "" then
        local inherited_path = os.getenv("PATH")
        argv[#argv + 1] = "PATH=" .. executable_dir
          .. (inherited_path and inherited_path ~= "" and (":" .. inherited_path) or "")
      end
      argv[#argv + 1] = root .. "/bin/attention"
      for _, argument in ipairs(arguments) do argv[#argv + 1] = argument end
      return argv
    end

    --- A live hint about what this GUI already sees. Missing windows, tabs and
    --- identities leave panes out of the hint, so the writer still publishes them.
    local function publication_exclusions(socket, root)
      if type(wezterm.run_child_process) ~= "function" or not wezterm.mux
          or type(wezterm.mux.all_windows) ~= "function" then return nil end
      local ok, success, stdout = pcall(wezterm.run_child_process,
        { root .. "/bin/attention", "tab-source", "--socket", socket })
      local source = ok and success and parse_tab_source_response(stdout) or nil
      if not source then return nil end
      local listed, windows = pcall(wezterm.mux.all_windows)
      if not listed or type(windows) ~= "table" then return nil end
      local counts, seen = {}, {}
      for _, window in ipairs(windows) do
        local tabs_ok, tabs = pcall(window.tabs, window)
        for _, tab in ipairs(tabs_ok and type(tabs) == "table" and tabs or {}) do
          local panes_ok, panes = pcall(tab.panes, tab)
          for _, pane in ipairs(panes_ok and type(panes) == "table" and panes or {}) do
            local local_id = pane_method(pane, "pane_id")
            local pane_domain = pane_method(pane, "get_domain_name")
            if local_id ~= nil and not seen[local_id]
                and reader.unix_domain_socket(pane_domain) == socket then
              seen[local_id] = true
              local read = resolve_pane_read(pane)
              if read.kind == "unclaimed" or (read.kind == "claimed"
                  and read.address.realm_id == source.realm_id
                  and read.address.incarnation_id == source.incarnation_id) then
                counts[read.marker_id] = (counts[read.marker_id] or 0) + 1
              end
            end
          end
        end
      end
      local ids = {}
      for id, count in pairs(counts) do
        if count == 1 then ids[#ids + 1] = id end
      end
      table.sort(ids)
      if #ids == 0 then return nil end
      return ids, source.incarnation_id
    end

    local function spawn_republish(domain, socket, root, selective)
      if type(wezterm.background_child_process) ~= "function" then
        report_error_once("publish-spawn:" .. socket,
          "cannot republish mux identity: background_child_process is unavailable")
        return false
      end
      local argv
      if socket == remote.mount_root(domain) then
        -- The domain's mux is on another machine: publish there, where its
        -- socket is, every pane of it.
        argv = remote.publish_argv(domain)
      else
        local arguments = { "hooks", "publish", "--socket", socket, "--quiet" }
        if selective then
          local ids, incarnation = publication_exclusions(socket, root)
          if ids then
            arguments[#arguments + 1] = "--incarnation-id"
            arguments[#arguments + 1] = incarnation
            for _, id in ipairs(ids) do
              arguments[#arguments + 1] = "--except-pane"
              arguments[#arguments + 1] = id
            end
          end
        end
        argv = attention_argv(root, M._active_dir, arguments)
      end
      local ok, started = pcall(wezterm.background_child_process, argv)
      if not ok or started == false then
        report_error_once("publish-spawn:" .. socket,
          "failed to start mux identity publication for " .. domain)
        return false
      end
      return true
    end

    --- The words after `attention` that run `attention plugin <action>` for
    --- the pane `read` names. The plugin is not a process in the pane, so the
    --- pane's address and the launch it published go on the command line.
    local function plugin_words(action, read, extra)
      local words = {
        "plugin", action,
        "--realm-id", read.address.realm_id,
        "--incarnation-id", read.address.incarnation_id,
        "--pane-id", read.address.pane_id,
      }
      if read.launch_id ~= nil then
        words[#words + 1] = "--launch-id"
        words[#words + 1] = read.launch_id
      end
      for _, word in ipairs(extra or {}) do words[#words + 1] = word end
      return words
    end

    --- What an `attention plugin` command answered, from what a protected
    --- run_child_process returned: the result of an "ok" answer; else nil,
    --- why, the kind of failure, and whether it can pass. A lock wait that
    --- ran out can pass, and so can a command that could not start or gave
    --- no answer; kind "exited_silent" is one that exited with no answer.
    --- Any other diagnostic is a refusal, which stands until what the
    --- command reads changes.
    local function plugin_answer(ok, success, stdout)
      local response = ok and type(stdout) == "string" and protocol
        and #stdout <= protocol.limits.max_json_bytes and protocol_api.decode_json(stdout) or nil
      if type(response) ~= "table" then response = nil end
      if ok and success and response and response.status == "ok"
          and type(response.result) == "table" then
        return response.result
      end
      local item = response and type(response.diagnostics) == "table" and response.diagnostics[1]
      if type(item) == "table" and type(item.code) == "string" then
        return nil, item.code .. ": " .. tostring(item.message), item.code,
          item.code == "probe_unavailable"
      elseif not ok then
        return nil, "it could not be started: " .. tostring(success), "spawn", true
      elseif not success then
        return nil, "it gave no answer", "exited_silent", true
      end
      return nil, "it gave no answer", "silent", true
    end

    --- Run `attention plugin <action>` for the pane `read` names, and return
    --- the result of its answer. The command takes the locks every writer of
    --- these records takes; this process writes none of them itself. Nil when
    --- it did not answer "ok", and then whether the failure can pass, as
    --- plugin_answer says.
    local function run_plugin_write(action, read, dir, extra)
      -- A pane on another machine has only its acknowledgement written, and
      -- there, from acknowledge_remote_pane's callback: its ssh takes
      -- seconds, and no key press or poll may wait on one. The keys refuse
      -- such a pane before they get here.
      if read.remote_domain then return nil end
      local root = M._active_integration_root
      -- A failure is logged once per pane, action and kind of failure: a
      -- different failure on a later run says something the first did not.
      local failure, kind, passing = nil, nil, false
      if not root or M._active_writer_installed ~= true then
        failure, kind = "the attention command is not installed", "not_installed"
      elseif type(wezterm.run_child_process) ~= "function" then
        failure, kind = "wezterm.run_child_process is unavailable", "no_spawn"
      else
        local result
        result, failure, kind, passing = plugin_answer(pcall(wezterm.run_child_process,
          attention_argv(root, dir, plugin_words(action, read, extra))))
        if result then
          M._writer_outdated = false
          return result
        end
        if kind == "exited_silent" then
          -- A command built before the plugin's own subcommand existed exits
          -- with its usage text and prints nothing here.
          failure = "it gave no answer; the attention command in " .. root
            .. " may predate this plugin, so run scripts/install-cli.sh there"
          -- A log line alone goes unread while focus, Alt+B and Alt+M stop
          -- working, so the focused tab says so until a command answers.
          M._writer_outdated = true
        end
      end
      report_error_once("plugin-" .. action .. ":" .. read.cache_key .. ":" .. kind,
        "attention plugin " .. action .. " failed for pane " .. read.marker_id .. ": " .. failure)
      return nil, passing
    end

    --- Does the pane carry the review its user set with the review key? Read
    --- from disk, never the cache, which can lag a flag another window's key
    --- press just wrote.
    local function user_review_present(read, dir)
      local owner_key = protocol_api.user_review_owner_key
      local record = read_expected_record(
        v2_pane_root(dir, read.address) .. "/reviews/" .. owner_key .. ".json",
        "review", { address = read.address }, true)
      return record ~= nil and record.owner_key == owner_key
    end

    --- Does the user's mute stand on the pane? Read from disk, as the review
    --- is, for the same reason.
    local function user_mute_present(read, dir)
      return read_expected_record(v2_pane_root(dir, read.address) .. "/mute.json",
        "mute", { address = read.address }, true) ~= nil
    end

    --- Read one pane again after a write outside the poll, so the tab shows
    --- it now rather than on the next tick.
    local function refresh_cached_pane(read, dir, now_unix_ns)
      local number = start_read()
      cache_view(read.cache_key, read_attention_view(read, now_unix_ns or wezterm_now_unix_ns20(), {
        dir = dir, previous_view = attention_cache[read.cache_key],
      }), number)
    end

    --- The acknowledgement of each pane's latest activity event, by cache
    --- key: the event, and, after a run whose failure can pass, when to try
    --- again. A poll starts no second run for an event that is running, was
    --- answered or was refused, and retries a failure that can pass only
    --- after its backoff wait. An answer stands even when this reader still
    --- shows the event: asking again on every tick would change nothing. A
    --- newer event is tried afresh.
    local acknowledging = {}

    --- Acknowledgements scheduled for another machine and not yet run, by
    --- number, so the callback WezTerm keeps registered holds only that.
    local remote_acknowledgements = {}
    local remote_acknowledgement_count = 0

    --- Run acknowledgement number `token` on the machine that holds its
    --- pane's records, through the domain's command, and keep its answer as
    --- acknowledge_focused_pane keeps a local one. The tab stops showing the
    --- activity when the next fetch reads the acknowledgement there.
    local function finish_remote_acknowledgement(token)
      local request = remote_acknowledgements[token]
      remote_acknowledgements[token] = nil
      if not request then return end
      local read, state = request.read, request.state
      local domain = read.remote_domain
      -- The pane moved on to a newer activity, which the command would not
      -- let this one's acknowledgement cover; or the domain left the config.
      if acknowledging[read.cache_key] ~= state or not remote.entry(domain) then return end
      local result, failure, kind, passing = plugin_answer(pcall(wezterm.run_child_process,
        remote.attention_argv(domain, plugin_words("acknowledge", read,
          { "--activity-event-id", state.event_id }))))
      -- A run given up on while it hung answers for nothing: a newer run
      -- took its place.
      if state.token ~= token then return end
      state.retry_at = nil
      if result then return end
      if kind == "exited_silent" then
        failure = "it gave no answer; the domain's command could not reach that machine, or the"
          .. " attention command there may predate this plugin"
      end
      report_error_once("plugin-acknowledge:" .. read.cache_key .. ":" .. kind,
        "attention plugin acknowledge failed for pane " .. read.marker_id
          .. " on the machine behind domain " .. domain .. ": " .. failure)
      if passing then retry_later(state) end
    end

    local function publish_call_after(opts)
      return (opts and opts.call_after) or (wezterm.time and wezterm.time.call_after)
    end

    --- Acknowledge the activity `state` names for a pane on another machine,
    --- in a call_after callback of its own, so no poll waits on the ssh.
    local function acknowledge_remote_pane(read, state, call_after)
      if type(call_after) ~= "function" or type(wezterm.run_child_process) ~= "function" then
        report_error_once("remote-acknowledge-unavailable", "cannot acknowledge a pane on another"
          .. " machine: wezterm.time.call_after or wezterm.run_child_process is unavailable")
        return
      end
      remote_acknowledgement_count = remote_acknowledgement_count + 1
      local token = remote_acknowledgement_count
      remote_acknowledgements[token] = { read = read, state = state }
      -- Until it answers, a run is pending; one still running after the
      -- time a fetch is given is given up on, and the next poll starts
      -- another: an ssh on a dead link can hang.
      state.token, state.retry_at = token, now_ms() + remote.abandon_ms
      call_after(0, function() finish_remote_acknowledgement(token) end)
    end

    --- What this look may acknowledge for the pane the user is looking at: the
    --- pane's identity, and the event id of the activity. Only an activity the
    --- pane's records held when this look read them, or later: acknowledging
    --- records that it was shown, and a view kept from an earlier fetch cannot
    --- say that. Nil when there is nothing to acknowledge, and when a run for
    --- the event is under way, was answered or refused, or is not to be tried
    --- again yet.
    local function due_acknowledgement(evidence, pane)
      local read = resolve_pane_read(pane)
      -- No `observed` test: only panes this poll enumerated are ever put in
      -- here, so membership is the freshness check. A flag that cannot be false
      -- reads like a guard and guards nothing.
      local seen = read.cache_key and evidence.panes[read.cache_key]
      local acknowledge_set = M._active_acknowledge_set or { stop = true, notify = true }
      -- Only what the tab shows is seen: when the review flag outranks the
      -- activity, the tab shows the flag, and the activity stays for later.
      if not seen or not seen.event_id or seen.turn_end_held
          or not (seen.shown and acknowledge_set[seen.shown]) then return nil end
      local state = acknowledging[read.cache_key]
      if state and state.event_id == seen.event_id
          and not (state.retry_at and now_ms() >= state.retry_at) then return nil end
      return read, seen.event_id
    end

    --- Acknowledge activity `event_id`, which due_acknowledgement named for the
    --- active pane of the focused window. Both conditions matter: an activity
    --- acknowledged while its window is in the background is a notification
    --- the user never saw. The command writes the acknowledgement only while
    --- that activity is still the one the pane shows, so the check against a
    --- newer publication is made under the writers' locks rather than by
    --- reading again here. For a pane on another machine it runs there, as
    --- acknowledge_remote_pane says.
    local function acknowledge_focused_pane(read, event_id, look)
      local state = acknowledging[read.cache_key]
      if not state or state.event_id ~= event_id then
        state = { event_id = event_id, retry_index = 1 }
        acknowledging[read.cache_key] = state
      end
      state.retry_at = nil
      if read.remote_domain then
        acknowledge_remote_pane(read, state, publish_call_after(look.opts))
        return
      end
      local result, passing = run_plugin_write("acknowledge", read, look.dir,
        { "--activity-event-id", event_id })
      if not result then
        if passing then retry_later(state) end
      elseif attention_cache[read.cache_key] then
        -- As of now: the command took its time, and the agent may have written
        -- since. A pane that went away meanwhile stays forgotten.
        refresh_cached_pane(read, look.dir, look.resample_utc() or look.now_unix_ns)
      end
    end

    local schedule_publish_retry

    local function retain_publish_schedule(schedule)
      for _, observation in pairs(schedule.window_observations) do
        if observation.unpublished then
          schedule.unpublished = true
          return true
        end
      end
      schedule.unpublished = false
      schedule.token = schedule.token + 1
      publish_schedule_by_realm[schedule.socket] = nil
      return false
    end

    --- May this window conclude that a storage identity it used to see is gone?
    --- Forgetting it blanks what a still-open pane shows, so every way of not
    --- knowing answers no: the pane is still here, or nobody looked where it
    --- was, or the domain it lived on went unwatched, or something on that
    --- domain has not yet said which identity it carries.
    local function decide_absence(evidence, gone_key, gone, live_local_ids)
        local pane = evidence.panes[gone_key]
        if pane then return "present" end
        -- Checked before the gap, because this is something established rather
        -- than something failed to establish: this poll read that same physical
        -- pane answering to a different key. Uncertainty elsewhere is no reason
        -- to forget it, and forgetting it leaves the old key looking absent on
        -- some later tick, after the pane has taken a new local id.
        local replacement = gone.local_id and evidence.identified_by_local[gone.local_id]
        if replacement and replacement ~= gone_key then return "superseded" end
        -- A tab whose contents nobody could bound could be holding this.
        if evidence.gap then return "unknown" end
        local domain = evidence.domains[gone.domain]
        if not domain or not domain.observed then return "unknown" end
        if domain.unresolved then return "unknown" end
        -- The pane is alive and answering to a different storage key now. Its
        -- files belong to it and must stay; this key is simply no longer the one
        -- it goes by, so the key retires without them.
        -- Alive but not identified anywhere: its presence is not proof of which
        -- key replaced this one, so this stays undecided rather than retiring.
        --
        -- Reached when a pane answers with its id and nothing else. pane_id is
        -- held by the handle, while get_domain_name and get_user_vars resolve
        -- through the mux and can fail together, and a pane whose domain could
        -- not be read is filed under "?" -- so it marks that bucket unresolved
        -- and says nothing about the domain the retained entry was recorded on.
        -- Every earlier return is bypassed and this one is what refuses.
        if gone.local_id and live_local_ids[gone.local_id] then return "unknown" end
        return "absent"
    end

    --- What may be reported about a domain's publication work? A count and a
    --- resolution belong to a domain every pane of which answered. Anything less
    --- renews the observation -- so a retry is not dropped for going a round
    --- unseen -- without letting the panes that did answer stand for the rest.
    local function decide_publication(domain_item, gap)
        if not domain_item then return nil end
        if not domain_item.observed then return nil end
        if gap then return { action = "renew", unpublished = domain_item.unpublished == true } end
        -- Coverage, not identity resolution: a domain every tab of which
        -- answered can be concluded about even when one of its panes has yet to
        -- publish, because that pane is the reason the schedule exists.
        local complete = domain_item.observed and not domain_item.indeterminate
        if complete then
          return { action = "conclude", count = domain_item.count,
            unpublished = domain_item.unpublished == true }
        end
        if domain_item.unpublished == true then
          -- Positively unpublished is the one conclusion a partial look can
          -- support: a pane that answered said so.
          return { action = "renew", unpublished = true }
        end
        return { action = "renew" }
    end

    local function retire_publish_observation(domain, window_key)
      for _, schedule in pairs(publish_schedule_by_realm) do
        if schedule.domain == domain and schedule.window_observations[window_key] then
          schedule.window_observations[window_key] = nil
          retain_publish_schedule(schedule)
        end
      end
      local socket = reader.unix_domain_socket(domain)
      if socket and domain_source_by_socket[socket] then
        local still_observed = false
        for other_window, domains in pairs(publish_domains_by_window) do
          if other_window ~= window_key and domains[domain] then
            still_observed = true
            break
          end
        end
        if not still_observed then
          domain_source_by_socket[socket] = nil
          observed_unix_sockets[socket] = nil
        end
      end
    end

    --- The ids of `windows`, GUI or mux, as a set of decimal strings. A window
    --- whose id cannot be read is left out.
    local function window_keys(windows)
      local keys = {}
      for _, window in ipairs(windows) do
        local ok, id = pcall(window.window_id, window)
        if ok and id ~= nil then keys[tostring(id)] = true end
      end
      return keys
    end

    local function gui_window_keys(opts)
      local inventory = opts and opts.gui_windows
      if inventory == nil and wezterm.gui then inventory = wezterm.gui.gui_windows end
      if type(inventory) == "function" then
        local ok, windows = pcall(inventory)
        if not ok then return nil end
        inventory = windows
      end
      if type(inventory) ~= "table" then return nil end
      return window_keys(inventory)
    end

    --- Mux windows that exist, by id as a decimal string, whether or not a GUI
    --- window shows them. Nil when the mux cannot be listed.
    local function mux_window_keys()
      local mux = wezterm.mux
      if not mux or type(mux.all_windows) ~= "function" then return nil end
      local ok, windows = pcall(mux.all_windows)
      if not ok or type(windows) ~= "table" then return nil end
      return window_keys(windows)
    end

    --- Windows that are still open. A workspace switch makes the GUI window
    --- show another workspace's mux window, so the one it showed leaves
    --- gui_windows() while it still exists, with its tabs, to be shown again.
    --- Only a window gone from both has closed. Without the mux listing it is
    --- the GUI inventory alone, so a window another workspace shows counts as
    --- closed. `live` is the GUI inventory the caller took; it is not changed.
    local function open_window_keys(live)
      if not live then return nil end
      local open = {}
      for key in pairs(live) do open[key] = true end
      for key in pairs(mux_window_keys() or {}) do open[key] = true end
      return open
    end

    local function prune_closed_publish_windows(current_window_key, opts, dir)
      local live = gui_window_keys(opts)
      if not live then return end
      -- The callback's window is authoritative even if WezTerm's inventory is
      -- between insertion and publication for a newly created GUI window.
      live[current_window_key] = true
      local open = open_window_keys(live)
      withdraw_closed_tab_orders(dir, open)
      for window_key in pairs(seen_marker_ids_by_window) do
        if not open[window_key] then seen_marker_ids_by_window[window_key] = nil end
      end
      -- A hidden window's panes are read at once when it is shown again.
      for window_key in pairs(readings) do
        if not live[window_key] then readings[window_key] = nil end
      end
      -- Publication work is about what a poll can see: a hidden window is not
      -- polled, so it cannot renew or conclude an observation.
      for window_key in pairs(publish_domains_by_window) do
        if not live[window_key] then publish_domains_by_window[window_key] = nil end
      end
      for _, schedule in pairs(publish_schedule_by_realm) do
        local changed = false
        for window_key in pairs(schedule.window_observations) do
          if not live[window_key] then
            schedule.window_observations[window_key] = nil
            changed = true
          end
        end
        if changed then retain_publish_schedule(schedule) end
      end
    end

    schedule_publish_retry = function(schedule, opts)
      local call_after = publish_call_after(opts)
      if type(call_after) ~= "function" then
        report_error_once("publish-retry:" .. schedule.socket,
          "cannot retry mux identity publication: call_after is unavailable")
        return false
      end
      local delay = backoff_delay(schedule.retry_index)
      schedule.token = schedule.token + 1
      local token = schedule.token
      call_after(delay, function()
        local current = publish_schedule_by_realm[schedule.socket]
        if current ~= schedule or current.token ~= token or not current.unpublished then return end
        local live = gui_window_keys(opts)
        for window_key, observation in pairs(current.window_observations) do
          -- When inventory fails, only a new full read can renew this observation.
          -- Retiring stale retry evidence does not declare the pane absent.
          if (live and not live[window_key]) or (not live and not observation.fresh) then
            current.window_observations[window_key] = nil
            local domains = publish_domains_by_window[window_key]
            if domains then
              domains[current.domain] = nil
              if next(domains) == nil then publish_domains_by_window[window_key] = nil end
            end
          else
            observation.fresh = false
          end
        end
        if not retain_publish_schedule(current) then return end
        spawn_republish(current.domain, current.socket, current.root)
        current.retry_index = current.retry_index + 1
        schedule_publish_retry(current, opts)
      end)
      return true
    end

    --- `partial` means part of this domain was not enumerated this tick. The
    --- observation is still renewed, because the retry above drops one that goes
    --- a round without being seen, but nothing is concluded from numbers drawn
    --- from the tabs that happened to answer.
    local function update_publish_schedule(
        domain, window_key, pane_count, unpublished, opts, partial)
      -- A domain named in remote_domains publishes on its own machine, which
      -- needs no writer on this one; its schedule is keyed by where its
      -- records are read from.
      local remote_publication = remote.entry(domain) ~= nil
      local socket = remote_publication and remote.mount_root(domain) or reader.unix_domain_socket(domain)
      local root = M._active_integration_root
      if not socket and unpublished then
        report_warning_once("unpublished-domain:" .. domain, "panes on domain " .. domain
          .. " have not published their identity, and there is no socket on this machine to "
          .. "republish it through; they show no attention until something in the pane "
          .. "publishes it, as the shell integration does at each prompt. If the domain's mux "
          .. "runs on another machine, name it in remote_domains")
      end
      if not socket then return false end
      if not remote_publication and (not root or not M._active_writer_installed) then return false end
      local schedule = publish_schedule_by_realm[socket]
      if not schedule then
        -- A partial look cannot start one either: its count is the count of the
        -- panes that answered, and stabilisation is measured on that count.
        if partial or not unpublished then return false end
        publish_schedule_by_realm[socket] = {
          socket = socket,
          domain = domain,
          root = root,
          window_observations = {
            [window_key] = {
              pane_count = pane_count, stable_polls = 1, unpublished = true, fresh = true,
            },
          },
          retry_index = 1,
          token = 0,
          unpublished = true,
          started = false,
          publication_attempted = false,
        }
        return false
      end
      schedule.unpublished = true
      schedule.domain = domain
      schedule.root = root
      local observation = schedule.window_observations[window_key]
      if partial then
        if observation then
          observation.fresh = true
          -- A pane that answered said it is unpublished. That is the one thing a
          -- partial look establishes, and dropping it lets another window's
          -- resolution retire a schedule this one still needs.
          if unpublished then observation.unpublished = true end
        elseif unpublished then
          -- This window has said nothing here before, and what it says now is
          -- that work is outstanding. Record the requirement with no count: a
          -- partial look cannot supply one, and stabilisation must wait for a
          -- tick that can.
          schedule.window_observations[window_key] =
            { pane_count = nil, stable_polls = 0, unpublished = true, fresh = true }
        end
        return false
      end
      if not observation then
        schedule.window_observations[window_key] = {
          pane_count = pane_count, stable_polls = 1, unpublished = unpublished, fresh = true,
        }
        return false
      end
      local was_unpublished = observation.unpublished
      observation.fresh = true
      observation.unpublished = unpublished
      if not unpublished then
        retain_publish_schedule(schedule)
        return false
      end
      if not was_unpublished then
        observation.pane_count = pane_count
        observation.stable_polls = 1
        return false
      end
      if observation.pane_count ~= pane_count then
        observation.pane_count = pane_count
        observation.stable_polls = 1
        schedule.retry_index = 1
        schedule.started = false
        schedule.token = schedule.token + 1
        return false
      end
      if schedule.started then return false end
      observation.stable_polls = observation.stable_polls + 1
      if observation.stable_polls < 2 then return false end
      schedule.started = true
      for _, item in pairs(schedule.window_observations) do item.fresh = false end
      -- Copied terminal output can name another pane even in a fresh read.
      -- If identities stay missing, publish fully until this schedule retires;
      -- restabilizing a changed pane count must not renew the exclusion hint.
      local selective = not schedule.publication_attempted
      schedule.publication_attempted = true
      spawn_republish(domain, socket, root, selective)
      schedule_publish_retry(schedule, opts)
      return true
    end

    --- What a later poll the plugin starts itself takes over from the options
    --- of the poll that led to it.
    local function later_options(opts)
      return {
        active_pane = opts and opts.active_pane,
        dir = opts and opts.dir,
        glob = opts and opts.glob,
      }
    end

    --- Schedule a future poll just after the earliest TTL boundary of the panes
    --- the window's full read found. The callback changes no cache entry itself;
    --- it only causes records and UTC to be read again. A later poll with the
    --- same boundary does not stack another timer.
    local function schedule_ttl_wakeup(window, look)
      local window_key, opts = redraw_window_key(window), look.opts
      local now_unix_ns = (look.sample_utc_once())
      local boundary
      for key in pairs(look.reading.reads) do
        local view = attention_cache[key]
        local expiry = view and view.next_wakeup_unix_ns
        -- One that has passed is of a view kept until its machine is read
        -- again, which no later time brings about.
        if expiry and now_unix_ns and expiry >= now_unix_ns
            and (not boundary or expiry < boundary) then boundary = expiry end
      end
      if not boundary then
        ttl_wakeup_by_window[window_key] = nil
        return
      end
      local current = ttl_wakeup_by_window[window_key]
      if current and current.boundary == boundary then return end

      local call_after = publish_call_after(opts)
      if type(call_after) ~= "function" then
        report_error_once("ttl-wakeup:" .. window_key,
          "cannot schedule the next v2 TTL read: wezterm.time.call_after is unavailable")
        return
      end

      local delay = seconds_until_after(now_unix_ns, boundary)
      if not delay then return end
      local token = (current and current.token or 0) + 1
      ttl_wakeup_by_window[window_key] = { boundary = boundary, token = token }
      call_after(delay, function()
        local scheduled = ttl_wakeup_by_window[window_key]
        if not scheduled or scheduled.token ~= token then return end
        ttl_wakeup_by_window[window_key] = nil
        M.poll(window, later_options(opts))
      end)
    end

    -- ── When a window's panes are read ──────────────────────────────────────────
    -- WezTerm sends update-status for every title, progress report and modifier
    -- key, as well as on its timer (update_title in
    -- wezterm-gui/src/termwindow/mod.rs, WezTerm source 4fbd6b8e9), and reading
    -- every pane's records takes tens of milliseconds of the GUI thread once
    -- there are a hundred. So a window's panes are all read once per
    -- status_update_interval, and an event in between reads only what cannot
    -- wait: the pane the user is looking at and an activity that expired.

    --- The user's status_update_interval, in milliseconds. A config may set it
    --- after apply_to_config, so it is asked for when a poll needs it. 1000 is
    --- WezTerm's default (config/src/config.rs, WezTerm source 4fbd6b8e9).
    local function status_interval_ms()
      -- config_builder() returns userdata in WezTerm 20230320 and 20230326.
      local ok, interval = pcall(function() return M._active_config.status_update_interval end)
      return ok and type(interval) == "number" and interval or 1000
    end

    --- Milliseconds, where the clock has them: now_ms counts whole seconds.
    local function clock_ms()
      local now_unix_ns = wezterm_now_unix_ns20()
      return now_unix_ns and tonumber(now_unix_ns:sub(1, 14)) or now_ms()
    end

    --- How long until the window's panes are all to be read again; 0 when they
    --- are due, as when the clock was set back.
    local function ms_until_due(reading)
      local elapsed = clock_ms() - reading.at
      if elapsed < 0 then return 0 end
      return math.max(status_interval_ms() - elapsed, 0)
    end

    --- Poll each GUI window whose panes are due, and return how long until the
    --- next one is. With auto_poll = false only a poll that came too early is
    --- made good, since the config chose when polling happens.
    local function poll_due_windows()
      local windows = wezterm.gui.gui_windows()
      for _, window in ipairs(windows) do
        local reading = readings[redraw_window_key(window)]
        if (M._active_auto_poll or (reading and reading.owed))
            and (not reading or ms_until_due(reading) == 0) then
          local ok, err = pcall(M.poll, window, reading and reading.owed)
          if not ok then report_error_once("timed-poll", "a timed poll failed: " .. tostring(err)) end
        end
      end
      -- Asked once they have all ended: a poll takes time, and the windows
      -- before it are that much nearer their next.
      local wait = status_interval_ms()
      for _, window in ipairs(windows) do
        local reading = readings[redraw_window_key(window)]
        local left = reading and ms_until_due(reading) or 0
        if left > 0 then wait = math.min(wait, left) end
      end
      return wait
    end

    --- Keep every GUI window's panes read on time. WezTerm's own timer cannot be
    --- relied on: it fires once, and only a tab bar update or a status text set
    --- from Lua arms it again (schedule_next_status_update, same source), so a
    --- config that sets no status text gets no more events once its panes are
    --- quiet. One callback sleeps between reads, because WezTerm keeps every
    --- function given to call_after until the next config reload.
    ---
    --- A reload leaves this running in the old config. It ends when the new one
    --- starts its own. In case the new one does not load the plugin, each
    --- callback also ends after a minute, or after one interval when that is
    --- longer, and the next has taken over by then if the config is still in
    --- use. The next is asked for first: WezTerm drops it when the config has
    --- been replaced meanwhile (ScheduledEvent in lua-api-crates/time-funcs,
    --- same source), but asked for from a config already replaced it would run
    --- a callback of the new one, found by number (wrap_callback in
    --- config/src/lua.rs).
    local function run_poll_timer()
      local id = (wezterm.GLOBAL.wezterm_attention_poll_timer or 0) + 1
      wezterm.GLOBAL.wezterm_attention_poll_timer = id
      -- An interval of 0 asks for a read at every event, and for no timer
      -- after the read a config load begins with.
      local timed = status_interval_ms() > 0
      if timed then wezterm.time.call_after(60, run_poll_timer) end
      local slept = 0
      repeat
        local wait = math.ceil(poll_due_windows())
        if not timed then return end
        wezterm.sleep_ms(wait)
        slept = slept + wait
      until slept >= 60000 or wezterm.GLOBAL.wezterm_attention_poll_timer ~= id
    end

    --- Start the timer when the config loads. WezTerm evaluates the config
    --- again once its GUI can run callbacks, and runs what that load asked for
    --- (GuiFrontEnd::try_new in wezterm-gui/src/frontend.rs and
    --- config_was_reloaded in time-funcs, same source and 20230320-124340-559cb7b0).
    --- There is no timer in the mux server, which has no windows.
    local function start_poll_timer()
      if not wezterm.gui or type(wezterm.gui.gui_windows) ~= "function"
          or type(wezterm.sleep_ms) ~= "function"
          or not wezterm.time or type(wezterm.time.call_after) ~= "function" then return end
      wezterm.time.call_after(0, run_poll_timer)
    end

    -- ── Public API ──────────────────────────────────────────────────────────────

    --- Read the cached attention state for a marker id (see M.pane_marker_id).
    --- Returns (type, frame) or nil. `type` is the effective one: `review`
    --- when the pane's review flag outranks its activity, else the activity's
    --- own type, and nil when neither is in effect, as when the activity was
    --- acknowledged or only the pane's subagents are running.
    --- A scalar observed at more than one full address returns nil. Use
    --- get_attention_view(pane), which also carries the pane's other public
    --- facts, to disambiguate.
    function M.get_attention(marker_id)
      local mapped = cache_key_by_marker_id[tostring(marker_id)]
      local cached = mapped and attention_cache[mapped] or nil
      if cached then return cached.type, cached.frame end
      return nil
    end

    --- A copy of the public fields of a cached view; `delivered` leaves out
    --- the animated ones, for a view on_view_change hands out.
    local function copy_public_view(cached, delivered)
      local view = {}
      for _, field in ipairs(view_fields) do
        if field.public and not (delivered and field.animated) then
          local value = field_value(cached, field)
          if field.nested and value ~= nil then value = protocol_api.deep_copy(value) end
          view[field.name] = value
        end
      end
      return view
    end

    --- Return a copy of the public fields of the pane's cached view, or nil
    --- when the pane has no cache entry or the entry belongs to another
    --- launch. This performs no filesystem or process work.
    function M.get_attention_view(pane)
      local read = resolve_pane_read(pane)
      local cached = read.cache_key and attention_cache[read.cache_key] or nil
      if not cached then return nil end
      if cached.launch_id ~= read.launch_id then return nil end
      return copy_public_view(cached)
    end


    --- Once per distinct error, so a consumer's bug is visible with its own
    --- words and a failure on every poll is still one line. The count of
    --- distinct errors is bounded too: text that changes on every call would
    --- otherwise be a line per poll.
    local view_change_failures, distinct_view_change_failures = {}, 0
    local function report_view_change_failure(failure)
      local text = tostring(failure):sub(1, 512)
      if view_change_failures[text] then return end
      view_change_failures[text] = true
      distinct_view_change_failures = distinct_view_change_failures + 1
      if distinct_view_change_failures > 16 then
        report_error_once("on-view-change-error-cap",
          "on_view_change keeps failing with new errors; further ones are not logged")
        return
      end
      report_error_once("on-view-change-error:" .. text,
        "on_view_change failed: " .. text .. "; future polls remain enabled")
    end

    local function same_scope_target(a, b)
      if a == b then return true end
      if type(a) ~= "table" or type(b) ~= "table" then return false end
      return a.kind == b.kind and a.binding_id == b.binding_id
    end

    local function same_delivered_view(old, cached, read, target)
      if not old or not old.scope or not old.view then return false end
      if old.scope.launch_id ~= read.launch_id then return false end
      if not protocol_api.same_address(old.scope.address, read.address) then return false end
      if not same_scope_target(old.scope.target, target) then return false end
      for _, field in ipairs(view_fields) do
        if field.public and not field.animated then
          local value = field_value(cached, field)
          if field.name == "address" then
            if not protocol_api.same_address(value, old.view.address) then return false end
          elseif field.name == "lifecycle" then
            if value ~= old.source_lifecycle then return false end
          elseif field.nested then
            if not protocol_api.deep_equal(old.view[field.name], value) then return false end
          elseif value ~= old.view[field.name] then
            return false
          end
        end
      end
      return true
    end

    --- `unsettled` says a tab in this window could not be read. A scope nobody
    --- could look at has not been lost, and reporting it so would have a consumer
    --- discard state it still needs -- a dismissal, a policy -- and rebuild it as
    --- new when the pane comes back. `looked_at`, when given, is the set of cache
    --- keys the poll read, and then nothing is concluded about any other pane or
    --- window.
    ---
    --- Baselines are per window, and each window delivers from its own poll. A
    --- pane moved between windows is therefore scope_lost in one and initial in
    --- the other, in whichever order the two windows happen to poll; nothing
    --- orders messages across windows.
    ---
    --- A callback that waits lets other polls run. They deliver nothing and leave
    --- the baselines alone, so the next poll after it tells what differs by then;
    --- the window is owed one, in case no event comes.
    --- Queueing their messages for this one would keep it, and the update-status
    --- event it may answer, from ending while changes come faster than the
    --- callback takes them.
    local function deliver_window_views(window, entries, opts, unsettled, looked_at)
      local callback = M._on_view_change
      if not callback then return end
      local window_key = redraw_window_key(window)
      if delivering_views then
        local reading = readings[window_key]
        if reading then reading.owed = reading.owed or later_options(opts) end
        return
      end
      local previous = callback_views_by_window[window_key] or {}
      local next_views, messages, losses = {}, {}, {}
      local function lost(state, id)
        losses[#losses + 1] = { kind = "scope_lost", window_id = id, previous_scope = protocol_api.deep_copy(state.scope) }
      end
      for key, read in pairs(entries) do
        local cached = attention_cache[key]
        local old = previous[key]
        if cached and cached.launch_id == read.launch_id then
          local target = cached._records and cached._records.selection_target
          if not target and old and old.scope.launch_id == read.launch_id then
            target = old.scope.target
          end
          if target then
            if same_delivered_view(old, cached, read, target) then
              next_views[key] = old
            else
              local scope = {
                address = protocol_api.deep_copy(read.address),
                launch_id = read.launch_id,
                target = protocol_api.deep_copy(target),
              }
              local view = copy_public_view(cached, true)
              local replaced = old and not protocol_api.deep_equal(old.scope, scope)
              if replaced then lost(old, window:window_id()) end
              if not old or replaced or not protocol_api.deep_equal(old.view, view) then
                messages[#messages + 1] = { kind = (not old or replaced) and "initial" or "updated",
                  window_id = window:window_id(), scope = protocol_api.deep_copy(scope), view = protocol_api.deep_copy(view) }
              end
              next_views[key] = {
                scope = scope,
                view = view,
                source_lifecycle = cached.lifecycle,
              }
            end
          end
        end
      end
      for key, state in pairs(previous) do
        if not next_views[key] then
          if unsettled or (looked_at and not looked_at[key]) then next_views[key] = state
          else lost(state, window:window_id()) end
        end
      end
      callback_views_by_window[window_key] = next_views
      local live = not looked_at and open_window_keys(gui_window_keys(opts))
      if live then
        live[window_key] = true
        for other, states in pairs(callback_views_by_window) do
          if not live[other] then
            for _, state in pairs(states) do lost(state, tonumber(other) or other) end
            callback_views_by_window[other] = nil
          end
        end
      end
      delivering_views = this_coroutine()
      for _, batch in ipairs({ losses, messages }) do
        for _, message in ipairs(batch) do
          local ok, failure = pcall(callback, message)
          if not ok then report_view_change_failure(failure) end
        end
      end
      delivering_views = false
    end

    --- One look at a window: the evidence it gathers, the clock and UTC it
    --- goes by, and the panes it read. `reading` is the window's full read: the
    --- one this look makes, or the latest one.
    local function new_look(window_key, reading, opts)
      -- What this tick established, and how. The decisions below need different
      -- strengths of the same fact -- a pane this tick read is enough to dismiss
      -- its notification, where one it merely used to know of is not -- so
      -- provenance travels with the fact instead of living in a separate table
      -- each consumer combines for itself.
      -- `gap` means a listed tab could not be read and nothing is known about
      -- what it held -- it has never been read successfully, so there is no
      -- remembered membership to bound it with. Its scope is the whole window,
      -- which is why it blocks every negative conclusion rather than one domain's.
      -- `identified_by_local` maps a GUI-local pane to the storage key it was
      -- read under this tick, so a key it used to answer to can be recognised as
      -- replaced rather than as missing.
      local seen = seen_marker_ids_by_window[window_key] or {}
      seen_marker_ids_by_window[window_key] = seen
      local look = {
        evidence = { panes = {}, domains = {}, gap = false, identified_by_local = {} },
        reading = reading,
        dir = reading.dir,
        opts = opts,
        now = (opts and opts.now_ms) or now_ms(),
        settled = {},          -- the cache keys this look says something about, as a set
        before = {},           -- cache key → the view cached before it
        reads = {},            -- cache key → the identity of each claimed pane read
        -- cache key → identity and domain of each pane observed in this window
        seen = seen,
        live_local_ids = {},   -- GUI pane lifetime is independent of its storage key.
        poll_cache = {},
      }

      --- Has a later full read of the window begun? Then it is the one to say
      --- what the window holds and what is gone from it, since it sees more.
      function look.overtaken()
        local latest = readings[window_key]
        return latest ~= nil and latest ~= reading
      end

      --- Say something about `key`, whose cached view is about to change. Two
      --- panes can share a key, and then the first of them says it.
      function look.settle(key)
        if look.settled[key] then return end
        look.settled[key], look.before[key] = true, attention_cache[key]
      end

      --- The time now, for a read that saw a write time ahead of this poll's
      --- sample. Nil when the caller fixed the poll's time.
      function look.resample_utc()
        if opts and type(opts.utc_now) == "function" then
          local ok, value = pcall(opts.utc_now)
          return ok and format_unix_ns20(value) or nil
        elseif opts and opts.now_unix_ns then
          return nil
        end
        return (wezterm_now_unix_ns20())
      end

      local utc_sampled, utc_error = false, nil
      function look.sample_utc_once()
        if utc_sampled then return look.now_unix_ns, utc_error end
        utc_sampled = true
        if opts and type(opts.utc_now) == "function" then
          local ok, value, code = pcall(opts.utc_now)
          if ok then
            look.now_unix_ns = format_unix_ns20(value)
            if not look.now_unix_ns then utc_error = code or "probe_unavailable" end
          else
            utc_error = "probe_unavailable"
          end
        elseif opts and opts.now_unix_ns then
          look.now_unix_ns = format_unix_ns20(opts.now_unix_ns)
          if not look.now_unix_ns then utc_error = "probe_unavailable" end
        else
          look.now_unix_ns, utc_error = wezterm_now_unix_ns20()
        end
        return look.now_unix_ns, utc_error
      end

      return look
    end

    --- The spinner frame of a thinking view, from the wall clock: a hook writes
    --- none. True when it moved.
    local function animate(view, now)
      if view.type ~= "thinking" or view.turn_end_held
          or (view.frame ~= nil and not view._frame_from_clock) then return false end
      local frames = (M._active_indicators or defaults.indicators).thinking_frames
        or defaults.indicators.thinking_frames
      local frame = frame_for_now(now, #frames)
      local moved = view.frame ~= frame
      view.frame, view._frame_from_clock = frame, true
      return moved
    end

    local function report_view_diagnostics(key, view)
      for _, item in ipairs(view.diagnostics or {}) do
        report_error_once("v2:" .. key .. ":" .. item.code .. ":" .. item.message,
          item.code .. ": " .. item.message)
      end
    end

    --- Read the records of the claimed pane `read` names into the cache.
    --- Returns the view cached then, which a read that started later may have
    --- left, and whether this one only kept what an earlier fetch showed.
    local function read_claimed_pane(look, read)
      local key = read.cache_key
      local number = start_read()
      look.settle(key)
      look.reads[key], look.reading.reads[key] = read, read
      local now_unix_ns = look.sample_utc_once()
      local read_opts = {
        dir = look.dir,
        glob = look.opts and look.opts.glob,
        previous_view = attention_cache[key],
        resample_utc = look.resample_utc,
        now_ms = look.now,
        poll_cache = look.poll_cache,
      }
      local view, carried
      if read.remote_domain then
        -- Read from what the last fetch from the domain's machine
        -- printed: a launch no fetch has read yet keeps what it showed,
        -- and records too old to trust show nothing.
        local coverage = remote.coverage(read.remote_domain, read)
        if coverage == "covered" then
          read_opts.dir = remote.mount_root(read.remote_domain)
          view = read_attention_view(read, now_unix_ns, read_opts)
        elseif coverage == "pending" then
          view, carried = attention_cache[key], true
        end
      else
        view = read_attention_view(read, now_unix_ns, read_opts)
      end
      cache_view(key, view, number)
      view = attention_cache[key]
      if view then
        animate(view, look.now)
        report_view_diagnostics(key, view)
      end
      return view, carried
    end

    --- Find out who the pane says it is, unless `read` already says so, read its
    --- records into the cache, and note in `look` what that established. Returns
    --- its cache key and identity.
    local function look_at_pane(look, p, read)
      local evidence, reading = look.evidence, look.reading
      local domain = pane_method(p, "get_domain_name") or "?"
      local on_remote = remote.entry(domain) ~= nil
      if on_remote then reading.fetched_domains[domain] = true end
      -- Domain evidence, created on first mention. `observed` means a pane was
      -- enumerated on it now. `unresolved` means a pane on it has no usable
      -- identity, so nothing can be concluded about which identities are gone.
      -- `indeterminate` is narrower than `unresolved`: a pane's identity could
      -- not be read at all, so its publication status is unknown too. A pane
      -- that is merely unpublished is not indeterminate -- it is the work the
      -- schedule exists for.
      -- `count` and `unpublished` describe only the panes that answered.
      local domain_item = evidence.domains[domain]
      if not domain_item then
        domain_item = { observed = false, unresolved = false, indeterminate = false, count = 0 }
        evidence.domains[domain] = domain_item
      end
      domain_item.observed = true
      -- Recorded here rather than beside the cache key below, so a pane with
      -- no identity to key still tells its tab which domain it was on.
      domain_item.count = domain_item.count + 1
      local local_id = tostring(pane_method(p, "pane_id"))
      look.live_local_ids[local_id] = true
      remote_by_local[local_id] = on_remote
      read = read or resolve_pane_read(p)
      local key = read.cache_key
      marker_id_by_local[local_id] = key or false
      reading.remote_reads[local_id] = read.remote_domain and read.launch_id and read or nil

      if read.kind == "claimed" or read.kind == "unclaimed" then
        look.seen[key] = { domain = domain, kind = read.kind, marker_id = read.marker_id,
          local_id = local_id, reading = reading }
        evidence.panes[key] = { kind = read.kind, domain = domain,
          marker_id = read.marker_id, local_id = local_id }
        evidence.identified_by_local[local_id] = key
      end
      if read.kind == "invalid" and not read.deferred then
        local item = read.diagnostic or diagnostic("record_invalid", "pane identity is invalid")
        report_error_once("v2-identity:" .. local_id .. ":" .. item.code,
          item.code .. ": " .. item.message)
      elseif read.kind == "invalid" and read.remote_domain then
        -- Not checked yet: the first fetch reads it under the mux it names.
        remote.want(read.remote_domain, read)
      elseif read.kind == "claimed" then
        local _, utc_error = look.sample_utc_once()
        if utc_error then
          report_error_once("v2-clock:" .. local_id,
            utc_error .. ": WezTerm UTC is unavailable; TTL-bearing v2 state is omitted")
        end
        local view, carried = read_claimed_pane(look, read)
        if view then
          -- A view kept from an earlier fetch was not read by this
          -- poll, so it names no event to acknowledge.
          if not carried then evidence.panes[key].event_id = view.event_id end
          -- The activity the tab shows for this pane, if it shows one: a
          -- review flag that outranks it hides it.
          evidence.panes[key].shown = view.type == view.activity_type and view.activity_type or nil
          evidence.panes[key].turn_end_held = view.turn_end_held
        end
      elseif read.kind == "unclaimed" then
        -- Published, with no launch claim. If this pane is on a local unix
        -- domain whose identity is not cached yet, note its socket for
        -- settle_domain_sources rather than waiting for the command here.
        if not read.address and not on_remote then
          local socket = reader.unix_domain_socket(domain)
          if socket then observed_unix_sockets[socket] = true end
        end
        local number = start_read()
        look.settle(key)
        reading.reads[key] = nil
        local view
        if read.address and not on_remote then
          view = read_attention_view(read, nil, { dir = look.dir, previous_view = attention_cache[key] })
          if view then report_view_diagnostics(key, view) end
        end
        cache_view(key, view, number)
      elseif read.kind == "unpublished" then
        -- Positively unpublished: work to schedule, and a reason nothing on
        -- this domain can be declared absent.
        domain_item.unpublished = true
        domain_item.unresolved = true
      end
      -- An identity that failed to parse is no more resolved than one that
      -- has not arrived, and is equally capable of being the pane whose
      -- records are about to be swept. It is not evidence of publication
      -- work either way, so it sets no unpublished flag.
      if read.kind == "invalid" then
        domain_item.unresolved = true
        -- Unlike an unpublished pane, this one says nothing about whether the
        -- domain's publication work is done: the read failed, so "none of
        -- these is unpublished" is not something this tick can claim.
        domain_item.indeterminate = true
      end
      return key, read
    end

    --- What a look at a window ends with: acknowledge what the user is looking
    --- at, deliver the views, and ask for a redraw when something shown changed.
    --- `looked_at` is the set of cache keys a poll between full reads settled,
    --- and nil after a full read. `changed` says that something shown has
    --- changed beside the views. Such a poll gives the window's focus and
    --- current pane as it found them.
    local function finish_look(window, look, looked_at, changed, focused, active_pane)
      local read, event_id
      -- Asked for right before it is used, because the user may have gone
      -- elsewhere while the records were read, and must not have an activity
      -- acknowledged that they have not seen.
      if not looked_at or (active_pane and due_acknowledgement(look.evidence, active_pane)) then
        focused, active_pane = front_pane(window)
        if focused == nil then return end
        if active_pane then read, event_id = due_acknowledgement(look.evidence, active_pane) end
      end
      if read then acknowledge_focused_pane(read, event_id, look) end

      if not look.overtaken() and (not looked_at or next(looked_at)) then
        deliver_window_views(window, looked_at and look.reads or look.reading.reads,
          look.opts, look.evidence.gap, looked_at)
      end

      for key in pairs(look.settled) do
        if changed then break end
        changed = not same_cached_attention(look.before[key], attention_cache[key], not focused)
      end
      -- The event pane can transport a redraw when no current pane is available,
      -- but it never authorizes acknowledgement.
      if changed then
        request_tab_bar_redraw(window, active_pane or (look.opts and look.opts.active_pane))
      end
    end

    --- A poll that comes before the window's panes are all due, or while they
    --- are being read. It reads the pane the user is looking at, so that is
    --- acknowledged and shown at once, and each pane whose activity has expired,
    --- which its wakeup is for. A spinner needs only the clock. Everything else
    --- stands until the next full read.
    local function poll_between_reads(window, window_key, opts)
      local focused, active_pane = front_pane(window)
      -- Asked for only now: a full read can have begun meanwhile.
      local reading = readings[window_key]
      if focused == nil or not reading then return end
      local look = new_look(window_key, reading, opts)
      -- A pane the mux does not know, as an overlay's, is none of the window's.
      if active_pane and pane_method(active_pane, "get_domain_name") then
        -- Another identity takes the pane over before its records are read, so
        -- nothing sees the pane under both.
        local local_id = tostring(pane_method(active_pane, "pane_id"))
        local earlier = marker_id_by_local[local_id]
        local read = resolve_pane_read(active_pane)
        if read.cache_key ~= earlier then
          if earlier and not shared_key(earlier, local_id) then
            look.settle(earlier)
            reading.reads[earlier] = nil
          end
          observe_pane(window, active_pane, read)
        end
        look_at_pane(look, active_pane, read)
      end

      -- Listed before any is read: a full read under way adds to the table.
      local moved, expired = false, {}
      for key, read in pairs(reading.reads) do
        local view = not look.settled[key] and attention_cache[key]
        if view then
          local expiry = view.next_wakeup_unix_ns
          local now_unix_ns = expiry and look.sample_utc_once()
          if now_unix_ns and expiry <= now_unix_ns then
            expired[#expired + 1] = read
          elseif animate(view, look.now) then
            moved = true
          end
        end
      end
      for _, read in ipairs(expired) do
        -- Not one that was found gone while the one before it was read.
        if attention_cache[read.cache_key] then read_claimed_pane(look, read) end
      end
      -- A full read under way knows only some of the panes, and sees to both
      -- of these when it has gone through them all.
      if readings[window_key] == reading and not reading.walking then
        if next(look.settled) then schedule_ttl_wakeup(window, look) end
        if next(reading.fetched_domains) then
          remote.request(reading.fetched_domains, publish_call_after(opts), remote_reads(reading))
        end
      end
      finish_look(window, look, look.settled, focused and moved, focused, active_pane)
    end

    --- Read the window's pane records, update the cache, acknowledge what the
    --- user is looking at, and ask WezTerm to redraw the tab bar if what it
    --- shows has changed. Call this from your own update-status handler if you
    --- set auto_poll = false; pass the handler's pane as opts.active_pane.
    ---
    --- Every pane is read once per status_update_interval, however often this
    --- is called; a call in between, or while they are being read, is
    --- poll_between_reads. `opts.fresh = true` reads every pane now, for a
    --- caller about to read the views. So does a call for a window no GUI window
    --- shows, because WezTerm sends no update-status for one, and a call that
    --- names another state directory.
    ---
    --- Only refreshes entries for panes in the current window. Cross-window cache
    --- entries are left alone — pruning them here would cause cache thrash when
    --- multiple windows fire update-status (each window would wipe the other's
    --- entries every tick, producing visible tab-indicator blinking). A closed
    --- pane's entry is retired by the observed-then-gone check below.
    ---
    --- Acknowledging runs `attention plugin acknowledge`, once for each new
    --- activity the user looks at.
    ---
    --- The redraw exists because caching alone is not enough: WezTerm calls
    --- format-tab-title when something it knows about changes, and a record
    --- appearing on disk is not one of those things. Without the request below, a
    --- background pane's new state sat in the cache, unrendered, until the user
    --- happened to switch tabs — which is exactly when they no longer needed to be
    --- told.
    function M.poll(window, opts)
      if delivering_views == this_coroutine() then return end
      local dir = (opts and opts.dir) or M._active_dir or defaults.dir
      local mux_win = window:mux_window()
      if not mux_win then return end
      local window_key = redraw_window_key(window)

      local last = readings[window_key]
      if last and last.dir == dir and not (opts and opts.fresh == true)
          and (last.walking and clock_ms() - last.walking < walk_abandon_ms or ms_until_due(last) > 0) then
        local shown = gui_window_keys(opts)
        if not shown or shown[window_key] then
          last.owed = later_options(opts)
          poll_between_reads(window, window_key, opts)
          return
        end
      end

      reader.refresh_domain_facts()
      prune_closed_publish_windows(window_key, opts, dir)

      -- A tab that closes between this listing and its panes() call below is
      -- still in the list and already out of the mux, so panes() raises. That is
      -- a race with the user, not a fault.
      local tabs_ok, mux_tabs = pcall(mux_win.tabs, mux_win)
      if not tabs_ok or type(mux_tabs) ~= "table" then return end
      local reading = {
        at = clock_ms(), dir = dir, reads = {}, remote_reads = {}, fetched_domains = {},
      }
      reading.walking = reading.at
      readings[window_key] = reading
      local look = new_look(window_key, reading, opts)
      local evidence, seen = look.evidence, look.seen
      local title_enabled = M._active_settled_title_fallback ~= false
      local before_titles = {}

      local function walk()
        for _, tab in ipairs(mux_tabs) do
          -- tab_id is the id this handle was built from, so it answers without
          -- consulting the mux and cannot raise the way panes() can.
          local id_ok, tab_id = pcall(tab.tab_id, tab)
          tab_id = id_ok and tab_id or nil
          local panes_ok, tab_panes = pcall(tab.panes, tab)
          if not panes_ok or type(tab_panes) ~= "table" then
            -- The tab went away between the listing and here. Keep the remaining
            -- tabs -- aborting would cost every later tab its refresh -- and treat
            -- the panes it held as unknown rather than as closed. They stay
            -- protected only while this tab is still listed, so once WezTerm drops
            -- it they are swept normally.
            tab_panes = {}
            -- What a tab held when it last answered is a lower bound on what it
            -- holds now, not an upper one -- a pane can be moved into a tab after
            -- its last successful read, and would appear in no memory of it. So
            -- there is nothing to remember that would narrow this: the tab is a
            -- gap, and the gap is what every decision consults.
            evidence.gap = true
          end
          for _, p in ipairs(tab_panes) do
            reading.walking = clock_ms()
            local key, read = look_at_pane(look, p)
            -- Sampled by full reads alone, so that a burst of events cannot
            -- settle a title.
            if key and title_enabled then
              local prior_title = settled_title_state[key]
              before_titles[key] = prior_title and prior_title.settled or nil
              local cached = attention_cache[key]
              sample_settled_title(
                key, read.launch_id, pane_method(p, "get_title"), cached and cached.provider or nil)
            end
          end
        end
      end
      -- Until the walk has ended no other full read starts by itself, so one
      -- that raises must not leave it looking under way.
      local walked, failure = pcall(walk)
      reading.walking = nil
      -- One that took longer than the interval counts from its end. The next
      -- would otherwise be due at once and overtake it before it has said what
      -- it found, and so would each one after that.
      if ms_until_due(reading) == 0 then reading.at = clock_ms() end
      if not walked then error(failure, 0) end

      if next(reading.fetched_domains) then
        remote.request(reading.fetched_domains, publish_call_after(opts), remote_reads(reading))
      end
      local title_changed = false
      if title_enabled then
        for key in pairs(look.settled) do
          local title_state = settled_title_state[key]
          if before_titles[key] ~= (title_state and title_state.settled or nil) then title_changed = true end
        end
      end

      if look.overtaken() then
        finish_look(window, look, nil, title_changed)
        return
      end

      -- From here to finish_look nothing gives another poll a turn, so what is
      -- gone is decided and forgotten in one piece.

      -- Retiring says this window left the domain. An unreadable tab has not said
      -- that, so a domain it remembers counts as still here.
      local possible_domains = {}
      for domain, item in pairs(evidence.domains) do
        if item.observed then possible_domains[domain] = true end
      end
      local previous_domains = publish_domains_by_window[window_key]
      if previous_domains then
        for domain in pairs(previous_domains) do
          -- A tab nobody could read might be the one holding this domain.
          if not possible_domains[domain] and not evidence.gap then
            retire_publish_observation(domain, window_key)
          end
        end
      end
      -- A domain with no evidence this tick is normally gone. During a gap it is
      -- merely unsettled, and dropping it here would lose the obligation: the
      -- tick that can finally exclude it would have nothing left to retire.
      if evidence.gap and previous_domains then
        for domain in pairs(previous_domains) do possible_domains[domain] = true end
      end
      publish_domains_by_window[window_key] = possible_domains

      -- WezTerm emits no pane-destroyed event, so a closed pane is detected by
      -- absence: a key this window reported at the previous full read and does not
      -- report now belonged to a pane that is gone, or to a pane that answers
      -- to another key now. Its cache entry is retired unless another window
      -- still shows it. Its records are the writer's, and stay.
      --
      -- A pane this window could not read, or a domain that detached while its
      -- panes run on in the server, is not known to be gone: decide_absence
      -- says so, and the key is remembered for a later tick to decide.
      -- One observed since this read began, by a poll that came meanwhile or
      -- by a key, says it is still here.
      for gone_key, gone in pairs(seen) do
        if gone.reading ~= reading then
          local verdict = decide_absence(evidence, gone_key, gone, look.live_local_ids)
          if verdict ~= "unknown" and verdict ~= "present" then
            look.settle(gone_key)
            seen[gone_key] = nil
            retire_view(gone_key, window_key)
          end
        end
      end
      -- A scalar cannot select one of several realms. Build this projection
      -- from all observed windows, rather than letting poll/overlay order win.
      rebuild_scalar_projection()

      schedule_ttl_wakeup(window, look)
      finish_look(window, look, nil, title_changed)

      -- Last, because finding out which panes to leave out waits for a child
      -- process. Every domain this window still has any evidence for, so a
      -- retry is never dropped merely because the tab holding its pane went
      -- quiet. What each one is allowed to say is decide_publication's answer,
      -- not this loop's.
      for domain in pairs(possible_domains) do
        if look.overtaken() then return end
        local decision = decide_publication(evidence.domains[domain], evidence.gap)
        -- Carried over only because the window is unsettled: renew it so the
        -- retry is not dropped for staleness, and conclude nothing.
        if not decision and evidence.gap then decision = { action = "renew" } end
        if decision then
          update_publish_schedule(
            domain, window_key,
            decision.count or 0,
            decision.unpublished == true,
            opts,
            decision.action ~= "conclude")
        end
      end
    end

    return {
      tab_source = function() return tab_source_state.source end,
      tab_source_status = tab_source_status,
      own_mux_identity = own_mux_identity,
      domain_mux_identity = domain_mux_identity,
      settle_domain_sources = settle_domain_sources,
      reset_tab_source = reset_tab_source,
      acquire_tab_source = acquire_tab_source,
      parse_tab_source_response = parse_tab_source_response,
      same_cached_attention = same_cached_attention,
      observe_pane = observe_pane,
      tab_panes_containing_read = tab_panes_containing_read,
      run_plugin_write = run_plugin_write,
      user_review_present = user_review_present,
      user_mute_present = user_mute_present,
      refresh_cached_pane = refresh_cached_pane,
      request_tab_bar_redraw = request_tab_bar_redraw,
      start_poll_timer = start_poll_timer,
    }
  end

  return {
    attention_cache = attention_cache,
    drawn_pane_key = drawn_pane_key,
    published_pane_key = published_pane_key,
    bind = bind,
  }
end
