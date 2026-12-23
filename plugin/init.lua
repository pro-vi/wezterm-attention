local _, module_loader_path = ...
local wezterm = require("wezterm")

local M = {}

-- ── Defaults ────────────────────────────────────────────────────────────────

local home = wezterm.home_dir or os.getenv("HOME") or os.getenv("USERPROFILE") or "/tmp"

local on_windows = package.config:sub(1, 1) == "\\"

local function is_absolute_path(path)
  return path:sub(1, 1) == "/" or path:match("^%a:[\\/]") ~= nil or path:sub(1, 2) == "\\\\"
end

local defaults = {
  -- `dir`, the state directory the records are read from, is set from the
  -- state root below.

  -- Render mode: "tab" | "manual"
  --   tab:    plugin owns format-tab-title (default)
  --   manual: plugin registers no tab handler; use wrap_title_formatter() or API
  renderer = "tab",

  -- Tab background tint per attention type (subtle, dark)
  colors = {
    thinking = "#1c1730",
    -- thinking in a turn a quiet check proved an application's
    thinking_quiet = "#0f2a3f",
    stop     = "#12271c",
    quiet    = "#122033",
    notify   = "#240f16",
    review   = "#1a1a0c",
  },

  -- Tab text indicators. All but quiet are Font Awesome and Material Design
  -- glyphs from the Nerd Font symbols WezTerm bundles, so a stock install draws
  -- them (each is in the font WezTerm 20230320-124340-559cb7b0 bundles).
  indicators = {
    -- a robot that blinks: its outline, then filled
    thinking_frames = { "\u{f167a} ", "\u{f06a9} " },
    stop   = "\u{f00c} ",   -- a check
    held   = "\u{f186} ",   -- a crescent moon
    quiet  = "↪ ",
    notify = "\u{f06a} ",   -- an exclamation mark in a circle
    review = "\u{f02e} ",   -- a bookmark
    -- a bell with a slash: a muted tab shows it in front of whatever else it shows
    muted  = "\u{f1f6} ",
  },

  -- Higher index = higher priority when multiple panes have attention
  priority = { "thinking", "review", "stop", "notify" },

  -- These types are acknowledged when their pane becomes active
  acknowledge_types = { "stop", "notify" },

  -- Keybind to toggle the user's review flag on the active tab (false to disable)
  review_key = { key = "b", mods = "ALT" },

  -- Keybind to mute and unmute the active tab (false to disable)
  mute_key = { key = "m", mods = "ALT" },

  -- Ask WezTerm to rebuild the tab bar when a pane's attention changes.
  -- Set false when the host already repaints titles on its own tick.
  request_redraw = true,

  -- Optional provider suffix. Off preserves the shipped title shape.
  show_provider = false,

  -- Base-title sources: the tab's own title, then directory, then a pane
  -- title that held for two reads of the window's panes, and the pane title
  -- as it is right now only when none of those has anything to say.
  show_directory = true,
  settled_title_fallback = true,
}

-- ── Modules ─────────────────────────────────────────────────────────────────

local plugin_source = type(module_loader_path) == "string" and module_loader_path or nil
local debug_library = rawget(_G, "debug")
if not plugin_source and debug_library and type(debug_library.getinfo) == "function" then
  plugin_source = debug_library.getinfo(1, "S").source
  if plugin_source:sub(1, 1) == "@" then plugin_source = plugin_source:sub(2) end
end
local plugin_root = plugin_source and plugin_source:match("^(.*)/plugin/init%.lua$") or nil
if plugin_root and plugin_root:sub(1, 1) ~= "/" then
  local working_directory = os.getenv("PWD")
  if working_directory and working_directory:sub(1, 1) == "/" then
    plugin_root = (working_directory .. "/" .. plugin_root):gsub("/%./", "/"):gsub("/%.$", "")
  end
end
if not plugin_root then
  -- Every other module is loaded from beside this file, so without its path
  -- nothing below can work. Say how to give it one.
  error("wezterm-attention: cannot tell which directory the plugin was loaded from. Load it with "
    .. 'wezterm.plugin.require("https://github.com/pro-vi/wezterm-attention"), or from a clone with '
    .. 'loadfile(clone .. "/plugin/init.lua")("wezterm-attention", clone .. "/plugin/init.lua"). '
    .. "dofile passes no module path, and WezTerm's Lua has no debug library to find one.", 0)
end

--- The factory plugin/<name>.lua returns. The modules are factories loaded
--- from this file's own checkout rather than tables loaded with `require`,
--- so each load of the plugin, as a config reload is, gets modules with state
--- of their own.
local function load_plugin_module(name)
  local chunk, load_error = loadfile(plugin_root .. "/plugin/" .. name .. ".lua")
  if not chunk then error("wezterm-attention: cannot load " .. name .. ": " .. tostring(load_error), 0) end
  return chunk()
end
local protocol_path = plugin_root .. "/protocol/v2.json"

local protocol_api = load_plugin_module("protocol")({ wezterm = wezterm, protocol_path = protocol_path })
local overlays = load_plugin_module("overlays")({ wezterm = wezterm, now_ms = protocol_api.now_ms })
local runtime_state = load_plugin_module("runtime")()
local remote = load_plugin_module("remote")({
  wezterm = wezterm, protocol_api = protocol_api,
  report_error_once = overlays.report_error_once, report_warning_once = overlays.report_warning_once,
})
-- The runtime reads panes through the reader, and the reader asks the runtime
-- which mux this GUI is, so that one question is looked up when it is asked.
local runtime
local reader = load_plugin_module("reader")({
  M = M,
  wezterm = wezterm,
  defaults = defaults,
  home_dir = home,
  protocol_api = protocol_api,
  remote = remote,
  own_mux_identity = function() return runtime.own_mux_identity() end,
  domain_mux_identity = function(domain) return runtime.domain_mux_identity(domain, false) end,
})
local titles = load_plugin_module("titles")({
  M = M, protocol_api = protocol_api, overlays = overlays, runtime_state = runtime_state,
})
local format = load_plugin_module("format")({
  M = M, wezterm = wezterm, defaults = defaults, runtime_state = runtime_state, titles = titles,
})
runtime = runtime_state.bind({
  M = M,
  wezterm = wezterm,
  defaults = defaults,
  protocol_api = protocol_api,
  overlays = overlays,
  reader = reader,
  remote = remote,
  titles = titles,
})
local report_error_once = overlays.report_error_once
local report_warning_once = overlays.report_warning_once

-- ── State root ──────────────────────────────────────────────────────────────

--- The writer's bound on a root path, `path_max_bytes` in protocol/v2.json.
--- A root is resolved even when that manifest cannot be read, so the bound is
--- spelled here as well.
local path_max_bytes = 4096

--- A root the writer would take as well: at most its path bound in bytes,
--- UTF-8, since the writer reads its environment as text, and no control
--- character, C0, DEL or C1.
local function safe_root_text(path)
  return #path <= path_max_bytes and titles.well_formed_utf8(path) == path
    and not protocol_api.has_control_character(path)
end

--- Why a root the writer would refuse is refused, for the log, which must
--- not repeat the bytes that made it so.
local unsafe_root_problem = "longer than " .. path_max_bytes
  .. " bytes, not UTF-8, or holds a control character"

--- The state root, resolved in the order the attention CLI and the Pi
--- extension use, so a producer, the writer and this reader agree on one
--- directory: WEZTERM_ATTENTION_DIR, then $XDG_STATE_HOME/wezterm-attention,
--- then ~/.local/state/wezterm-attention. An empty value counts as unset, and a
--- relative XDG_STATE_HOME is ignored as the XDG spec says, as is one the
--- writer would refuse. A WEZTERM_ATTENTION_DIR that is relative or that the
--- writer would refuse, and an absolute XDG_STATE_HOME that is not UTF-8, are
--- errors to the CLI; here they are ignored, and the second return says so for the
--- log.
local function resolve_state_root()
  local note
  local explicit = os.getenv("WEZTERM_ATTENTION_DIR")
  if explicit and explicit ~= "" then
    -- Checked first so that the log never repeats a control character.
    if not safe_root_text(explicit) then
      note = "WEZTERM_ATTENTION_DIR is " .. unsafe_root_problem .. ", so it is ignored"
    elseif not is_absolute_path(explicit) then
      note = "WEZTERM_ATTENTION_DIR is not an absolute path, so it is ignored: " .. explicit
    else
      return explicit
    end
  end
  local state_home = os.getenv("XDG_STATE_HOME")
  if state_home and state_home ~= "" then
    if titles.well_formed_utf8(state_home) ~= state_home then
      note = (note and note .. "; " or "") .. "XDG_STATE_HOME is not UTF-8, so it is ignored"
    elseif is_absolute_path(state_home) and safe_root_text(state_home) then
      return (state_home:gsub("(.)/+$", "%1")) .. "/wezterm-attention", note
    end
  end
  return home .. "/.local/state/wezterm-attention", note
end

local default_dir_note
defaults.dir, default_dir_note = resolve_state_root()

local function formatter_tab_key(tab)
  return tostring(tab.tab_id or tab.tab_index or tab)
end

--- The user's base title, repaired the way every text the bar draws is: a
--- formatter often returns a pane's title as the program set it, escape
--- sequences and all, or cuts one by bytes inside a character, which WezTerm
--- then refuses to draw at all. Not cut to a length: that is the bar's to do.
local function call_title_formatter(base_fn, tab, ctx)
  local key = formatter_tab_key(tab)
  local ok, base = pcall(base_fn, tab, ctx)
  if ok and type(base) == "string" then
    base = titles.display_text(base, math.huge)
    format.last_base_title_by_tab[key] = base
    return base
  end
  report_error_once("title-formatter:" .. key,
    "title formatter failed: " .. tostring(ok and "non-string result" or base))
  return format.last_base_title_by_tab[key] or ctx.default_title
end

--- Wrap a user's title function with attention decoration.
--- For renderer = "manual" mode. Returns a function suitable for wezterm.on("format-tab-title", ...).
---
--- Usage:
---   wezterm.on("format-tab-title", attention.wrap_title_formatter(function(tab, ctx)
---     return string.format("%d %s", tab.tab_index + 1, ctx.default_title)
---   end))
function M.wrap_title_formatter(base_fn)
  return function(tab, tabs, panes, config, hover, max_width)
    -- Read-only. WezTerm may call this at any moment, including for a window
    -- the user is not looking at, so acknowledgement belongs in poll() where
    -- focus is known.
    local visible = format.resolve_visible_attention(format.tab_pane_ids(tab))

    local ctx = format.build_formatter_context(tab, visible, {
      tabs = tabs, panes = panes, config = config, hover = hover, max_width = max_width,
    })
    local show_index = not (config and config.show_tab_index_in_tab_bar == false)
    return format.decorate_tab_title(tab, visible, call_title_formatter(base_fn, tab, ctx), show_index,
      nil, format.writer_warning(tab), format.progress_gauge(tab))
  end
end

--- A tab's attention as its renderer resolves it, from the GUI pane ids
--- WezTerm's TabInformation carries (numbers or strings), for a caller that
--- draws one thing for several tabs, such as a folded tab group in the bar.
--- Returns the renderer's projection: indicator, still_indicator, glyph (the
--- state's own glyph, with no spinner frame, mute mark or count; "" for none),
--- priority, type, color and the rest. Read-only; a pane no poll has walked yet
--- contributes nothing. A zoomed tab's TabInformation lists only the zoomed
--- pane, but the renderer counts every pane of the tab; to match it, pass
--- `pane:pane_id()` for each pane `MuxTab:panes()` returns (as of WezTerm
--- 20260905-195314-b99b1ca2).
function M.visible_attention(pane_ids)
  local keys = {}
  for _, id in ipairs(pane_ids or {}) do
    local key = runtime_state.drawn_pane_key(tostring(id))
    if key then keys[#keys + 1] = key end
  end
  return format.resolve_visible_attention(keys)
end

-- ── apply_to_config ─────────────────────────────────────────────────────────

--- Tab orders drawn while this GUI is still asking who it is, by window id. A
--- window keeps the name of its first file for as long as it is open, so a
--- file written now would stay at the unsourced name every GUI shares.
local held_tab_orders = {}

local function publish_drawn_tab_order(dir, window_id, order, dirty)
  local status, source = runtime.tab_source_status()
  if status == "pending" then
    held_tab_orders[window_id] = { dir = dir, order = order, drawn_at = protocol_api.now_ms() }
    return
  end
  held_tab_orders[window_id] = nil
  overlays.publish_tab_order(dir, window_id, order, source, nil, dirty)
end

--- Ask who this GUI is, and publish what the bar drew meanwhile once there
--- is an answer, or once it is known that none will come.
local function settle_tab_source(socket)
  runtime.acquire_tab_source(socket)
  if next(held_tab_orders) == nil then return end
  local status, source = runtime.tab_source_status()
  if status == "pending" then return end
  for window_id, held in pairs(held_tab_orders) do
    held_tab_orders[window_id] = nil
    overlays.publish_tab_order(held.dir, window_id, held.order, source, held.drawn_at)
  end
end

--- The three numbers of an X.Y.Z version, or nil for anything else.
local function version_numbers(version)
  local major, minor, patch = tostring(version):match("^(%d+)%.(%d+)%.(%d+)$")
  return major and { tonumber(major), tonumber(minor), tonumber(patch) }
end

--- Why the command at `writer_path` counts as older than this plugin, or nil
--- when it does not. scripts/install-cli.sh leaves what the command answers to
--- --version in a file beside it, so no process is started to ask. A command
--- without a readable one counts as older: it was installed before the script
--- wrote the file, or by an install that did not finish. The second value says
--- there is no file.
local function writer_older_because(writer_path)
  local own_version = protocol_api.protocol and protocol_api.protocol.writer_version
  local own = version_numbers(own_version)
  if not own then return nil end
  local file = io.open(writer_path .. ".version", "r")
  local answer = file and file:read(256) or ""
  if file then file:close() end
  local version = answer:match("^attention (%S+)")
  local installed = version_numbers(version)
  if not installed then
    return "has no version that can be read in " .. writer_path .. ".version, so it counts as older than "
      .. "this plugin, " .. own_version, file == nil
  end
  for index = 1, 3 do
    if installed[index] > own[index] then return nil end
    if installed[index] < own[index] then
      return "is " .. version .. ", older than this plugin, " .. own_version
    end
  end
  return nil
end

local applied = false

-- What each option may be. `false` stands for the literal false, which some
-- options take to mean "off".
local option_kinds = {
  dir = { "string" }, renderer = { "string" },
  title_formatter = { "function" }, on_view_change = { "function" },
  colors = { "table" }, indicators = { "table" }, priority = { "table" }, auto_clear = { "table" },
  review_key = { "table", false }, mute_key = { "table", false },
  request_redraw = { "boolean" }, auto_poll = { "boolean" }, show_provider = { "boolean" },
  show_directory = { "boolean" }, settled_title_fallback = { "boolean" },
  integration_root = { "string" }, remote_domains = { "table" },
}
-- What to say about a name that is not an option: the option it is spelled
-- as, or why it went.
local option_notes = {
  acknowledge_types = "the option is auto_clear",
  format_tab_title = 'format_tab_title = false is now renderer = "manual", and true was the default',
  stale_after_ms = "it applied only to flat marker files, which are not read",
}

--- The options as given, less any the plugin cannot use: an unknown name, or
--- a value of the wrong kind, is named once in the log and left out, so the
--- default applies instead of a typo silently changing nothing or a wrong
--- kind failing the whole config.
local function usable_options(opts)
  local usable = {}
  for key, value in pairs(opts) do
    local kinds = option_kinds[key]
    if not kinds then
      local note = option_notes[key]
      report_warning_once("option:" .. tostring(key), "unknown option " .. tostring(key)
        .. " is ignored" .. (note and ("; " .. note) or ""))
    else
      local accepted = false
      for _, kind in ipairs(kinds) do
        if (kind == false and value == false) or type(value) == kind then accepted = true end
      end
      if accepted then
        usable[key] = value
      else
        local names = {}
        for index, kind in ipairs(kinds) do names[index] = kind == false and "false" or ("a " .. kind) end
        report_warning_once("option:" .. key, "option " .. key .. " must be " .. table.concat(names, " or ")
          .. ", not " .. type(value) .. "; the default is used")
      end
    end
  end
  if usable.renderer ~= nil and usable.renderer ~= "tab" and usable.renderer ~= "manual" then
    report_warning_once("option:renderer", 'option renderer must be "tab" or "manual", not "'
      .. usable.renderer .. '"; the default "tab" is used')
    usable.renderer = nil
  end
  if usable.title_formatter ~= nil and usable.renderer == "manual" then
    report_warning_once("option:title_formatter", 'option title_formatter is ignored with renderer = '
      .. '"manual", which draws no tab titles; wrap the function with wrap_title_formatter and '
      .. 'register the result for "format-tab-title" instead')
    usable.title_formatter = nil
  end
  -- Exported to every pane, where the attention command refuses a root it
  -- would not write to; the same rule as for WEZTERM_ATTENTION_DIR.
  if usable.dir ~= nil then
    local problem
    -- Checked first so that the log never repeats a control character.
    if not safe_root_text(usable.dir) then
      problem = unsafe_root_problem
    elseif not is_absolute_path(usable.dir) then
      problem = "not an absolute path: " .. usable.dir
    end
    if problem then
      report_warning_once("option:dir", "option dir is " .. problem
        .. ", so the attention command would refuse it; the default is used")
      usable.dir = nil
    end
  end
  -- Values inside the option tables, each checked where it is used: a wrong
  -- one is named and left out, so the default for that one entry applies. A
  -- name the table does not have is named and left out too.
  local function usable_entries(name, value, rules)
    if value == nil then return nil end
    local names = {}
    for key in pairs(rules) do names[#names + 1] = key end
    table.sort(names)
    local kept = {}
    for key, entry in pairs(value) do
      local rule = rules[key]
      if not rule then
        report_warning_once("option:" .. name .. "." .. tostring(key), "unknown option " .. name .. "."
          .. tostring(key) .. " is ignored; the options in " .. name .. " are " .. table.concat(names, ", "))
      elseif not rule.check(entry) then
        report_warning_once("option:" .. name .. "." .. tostring(key), "option " .. name .. "."
          .. tostring(key) .. " must be " .. rule.kind .. ", not " .. type(entry) .. "; the default is used")
      else
        kept[key] = entry
      end
    end
    return kept
  end
  local function is_string(entry) return type(entry) == "string" end
  local text = { kind = "a string", check = is_string }
  usable.indicators = usable_entries("indicators", usable.indicators, {
    held = text, quiet = text,
    thinking_frames = { kind = "a non-empty list of strings", check = function(entry)
      if not protocol_api.is_array(entry) or #entry == 0 then return false end
      for _, frame in ipairs(entry) do if type(frame) ~= "string" then return false end end
      return true
    end },
    stop = text, notify = text, review = text, muted = text,
  })
  usable.colors = usable_entries("colors", usable.colors,
    { thinking = text, thinking_quiet = text, stop = text, quiet = text, notify = text, review = text })
  -- priority and auto_clear are lists of the attention types the default
  -- ranking names. A table with other keys, or a name that is no attention
  -- type, means the option's default: a list with that entry left out would
  -- rank or acknowledge what neither the list nor the default says.
  local type_names = table.concat(defaults.priority, ", ", 1, #defaults.priority - 1)
    .. " or " .. defaults.priority[#defaults.priority]
  local type_list_defaults = { priority = defaults.priority, auto_clear = defaults.acknowledge_types }
  for _, name in ipairs({ "priority", "auto_clear" }) do
    local list = usable[name]
    local problem
    if list ~= nil then
      if not protocol_api.is_array(list) then
        problem = 'must be a list like { "' .. table.concat(type_list_defaults[name], '", "')
          .. '" }, with no other keys'
      else
        for _, entry in ipairs(list) do
          if not protocol_api.list_contains(defaults.priority, entry) then
            problem = "names " .. (type(entry) == "string" and ('"' .. entry .. '"') or ("a " .. type(entry)))
              .. ", which is not " .. type_names
            break
          end
        end
      end
    end
    if problem then
      report_warning_once("option:" .. name, "option " .. name .. " " .. problem .. "; the default is used")
      usable[name] = nil
    end
  end
  for _, name in ipairs({ "review_key", "mute_key" }) do
    local key = usable[name]
    if key and (type(key.key) ~= "string" or (key.mods ~= nil and type(key.mods) ~= "string")) then
      report_warning_once("option:" .. name, "option " .. name .. " must be a table like "
        .. string.format('{ key = "%s", mods = "%s" }', defaults[name].key, defaults[name].mods)
        .. ", with key a string and mods a string or absent; the default is used")
      usable[name] = nil
    end
  end
  return usable
end

function M.apply_to_config(config, opts)
  if applied then
    report_warning_once("apply-to-config", "apply_to_config takes effect once per config load; "
      .. "this second call and its options are ignored")
    return
  end
  applied = true

  opts = usable_options(opts or {})
  M._on_view_change = opts.on_view_change

  -- Merge options with defaults
  local dir = opts.dir or defaults.dir
  if not opts.dir and default_dir_note then report_warning_once("state-root", default_dir_note) end
  local auto_poll = opts.auto_poll ~= false
  M._active_dir = dir
  local integration_root = opts.integration_root or plugin_root
  M._active_writer_installed = false
  M._writer_outdated = false
  -- "missing" or "old" for the focused tab to say, else nil. Only a config load
  -- settles it: an old command answers most calls, and each answer clears
  -- _writer_outdated.
  M._writer_at_load = nil
  if type(integration_root) == "string" and integration_root:sub(1, 1) == "/" then
    M._active_integration_root = integration_root
    config.set_environment_variables = config.set_environment_variables or {}
    -- Every writer resolves the state directory from this first, so the
    -- plugin and they agree on one.
    config.set_environment_variables.WEZTERM_ATTENTION_DIR = dir
    -- A producer that sees the root runs its bin/attention. Exported only once
    -- the writer is built: before that every callback would fail at the
    -- shim's missing-binary guard, and a producer without the root says
    -- instead that the command is not installed.
    local writer_path = integration_root .. "/libexec/attention-rs"
    local writer = io.open(writer_path, "r")
    if writer then
      writer:close()
      M._active_writer_installed = true
      config.set_environment_variables.WEZTERM_ATTENTION_ROOT = integration_root
      local older_because, unversioned = writer_older_because(writer_path)
      if older_because then
        -- A clone of the user's own can be at a release whose installer writes
        -- no version file. Building it again would not clear the tab, so there
        -- only the log says it.
        if integration_root == plugin_root or not unversioned then M._writer_at_load = "old" end
        report_warning_once("integration-writer", "the attention command in " .. integration_root .. " "
          .. older_because .. ". " .. (integration_root == plugin_root and "Run" or "Update that clone, run")
          .. " scripts/install-cli.sh there and reload the config.")
      end
    else
      -- The command does not build on Windows, and a GUI whose agents run on
      -- other machines needs none here: it reads and acknowledges their panes
      -- through the command there.
      if not on_windows and next(opts.remote_domains or {}) == nil then M._writer_at_load = "missing" end
      -- Once per config load. The usual cause is an install-cli.sh run in a
      -- clone of the user's own while wezterm.plugin.require loads another
      -- copy, which leaves every agent writing nothing with nothing to say why.
      report_warning_once("integration-writer", writer_path .. " is missing, so panes get no "
        .. "WEZTERM_ATTENTION_ROOT and agents record nothing. Run scripts/install-cli.sh in "
        .. integration_root .. ", or set integration_root to the clone where it was run, then reload the config.")
    end
  else
    M._active_integration_root = nil
    report_error_once("integration-root", "v2 integration root is unavailable")
  end

  -- Its domain lists are read when a poll first needs them, not now: a config
  -- may set them after this call.
  M._active_config = config
  reader.refresh_domain_facts()
  remote.configure(opts.remote_domains, runtime.parse_tab_source_response)
  local request_redraw = opts.request_redraw
  if request_redraw == nil then request_redraw = defaults.request_redraw end
  M._active_request_redraw = request_redraw ~= false
  M._active_show_provider = opts.show_provider == true
  local show_directory = opts.show_directory
  if show_directory == nil then show_directory = defaults.show_directory end
  M._active_show_directory = show_directory ~= false
  local settled_fallback = opts.settled_title_fallback
  if settled_fallback == nil then settled_fallback = defaults.settled_title_fallback end
  M._active_settled_title_fallback = settled_fallback ~= false
  if not M._active_settled_title_fallback then
    for key in pairs(titles.settled_title_state) do titles.settled_title_state[key] = nil end
  end

  -- Once, at config load. The Alt+B handler used to do this on the GUI thread
  -- on every press; the directory does not change between presses.
  -- `tabs/` holds one file per GUI window, so it is made with the state
  -- directory rather than on the tab formatter's own thread.
  if on_windows then
    -- cmd.exe has no -p: its mkdir makes the missing parents itself, and fails
    -- on a directory that is already there.
    local tabs_dir = (dir .. "/tabs"):gsub("/", "\\")
    os.execute('if not exist "' .. tabs_dir .. '" mkdir "' .. tabs_dir .. '"')
  else
    -- Private from the first moment, not from the writer's first chmod: the
    -- GUI's umask would otherwise leave the root and every file the plugin
    -- writes readable by other users until an agent first claims a pane.
    local quoted_dir = dir:gsub("'", [['\'']])
    os.execute("umask 077; mkdir -p '" .. quoted_dir .. "/tabs' && chmod 700 '"
      .. quoted_dir .. "' '" .. quoted_dir .. "/tabs'")
  end

  local renderer = opts.renderer or defaults.renderer
  runtime.reset_tab_source()

  local title_formatter = opts.title_formatter -- optional user callback

  local colors = {}
  for k, v in pairs(defaults.colors) do colors[k] = v end
  if opts.colors then
    for k, v in pairs(opts.colors) do colors[k] = v end
  end
  M._active_colors = colors

  local indicators = {}
  for k, v in pairs(defaults.indicators) do indicators[k] = v end
  if opts.indicators then
    for k, v in pairs(opts.indicators) do indicators[k] = v end
  end
  M._active_indicators = indicators

  local acknowledge_types = opts.auto_clear or defaults.acknowledge_types
  local priority   = opts.priority   or defaults.priority

  -- Build lookup tables
  local acknowledge_set = {}
  for _, t in ipairs(acknowledge_types) do acknowledge_set[t] = true end
  M._active_acknowledge_set = acknowledge_set

  local priority_map = {}
  for i, t in ipairs(priority) do priority_map[t] = i end
  M._active_priority_map = priority_map

  -- ── Poller: update-status ─────────────────────────────────────────────

  M._active_auto_poll = auto_poll
  runtime.start_poll_timer()
  if auto_poll then
    wezterm.on("update-status", function(window, pane)
      M.poll(window, { active_pane = pane })
    end)
  end

  -- Nothing registers on "pane-destroyed": WezTerm emits no such event.
  -- poll() detects a closed pane by absence instead.

  -- ── Renderer: format-tab-title ────────────────────────────────────────

  -- Whatever the renderer: a local pane's published identity is checked
  -- against this answer as well as the bar publishing under it.
  -- This callback may yield; pane-state polling has already finished in its own callback.
  wezterm.on("update-status", function(_window, pane)
    settle_tab_source(os.getenv("WEZTERM_UNIX_SOCKET"))
    runtime.settle_domain_sources(pane)
  end)

  if renderer == "tab" then
    wezterm.on("format-tab-title", function(tab, tabs, panes, cfg, hover, max_width)
      -- Read-only. WezTerm may call this at any moment, including for a window
      -- the user is not looking at, so acknowledgement belongs in poll() where
      -- focus is known.
      --
      -- Resolve what this tab shows, including an unfocused sibling marker
      -- on the active tab.
      local marker_ids, published_ids = format.tab_pane_keys(tab)
      local visible = format.resolve_visible_attention(marker_ids)
      local show_index = not (cfg and cfg.show_tab_index_in_tab_bar == false)

      -- Build base title (user callback or default)
      local base
      local ctx = format.build_formatter_context(tab, visible, {
        tabs = tabs, panes = panes, config = cfg, hover = hover, max_width = max_width,
      })
      if title_formatter then
        base = call_title_formatter(title_formatter, tab, ctx)
      else
        base = ctx.default_title
      end

      local warning = format.writer_warning(tab)
      local gauge = format.progress_gauge(tab)
      local rendered = format.decorate_tab_title(tab, visible, base, show_index, nil, warning, gauge)

      -- Nothing outside this process can see the order the bar draws, so the
      -- bar publishes it. Only a window whose every tab has been drawn, and
      -- only when the drawn list or its source identity changes: an ordinary
      -- redraw with the same source touches no file. The published copy
      -- leaves out the command's warning, which names no tab, and the progress
      -- gauge, which would rewrite the file at every step of a build. It names
      -- every pane of the tab, including those a zoom hides, and no pane of
      -- another machine.
      local published = rendered
      if visible.still_indicator ~= visible.indicator or warning or gauge then
        published = format.decorate_tab_title(tab, visible, base, show_index, visible.still_indicator)
      end
      local order, window_id, dirty = format.drawn_tab_order(tab, tabs, published, published_ids)
      if order then publish_drawn_tab_order(dir, window_id, order, dirty) end

      return rendered
    end)
  end
  -- renderer == "manual": no format-tab-title registered

  -- ── Tab keybinds: the review flag and the mute ─────────────────────────

  --- The focused pane's read, and the reads of the panes of its tab that a
  --- launch has claimed; nil, after saying why once, when the pane has not
  --- published who it is, so its tab cannot be found. Panes not in any tab
  --- (GUI overlays) stand for themselves.
  local function resolve_for_key(pane, allow_unclaimed)
    local read = reader.resolve_pane_read(pane)
    if allow_unclaimed and read.kind == "unclaimed" and not read.address and not read.remote_domain then
      local domain = reader.pane_method(pane, "get_domain_name")
      if domain ~= nil and runtime.domain_mux_identity(domain, true) then
        read = reader.resolve_pane_read(pane)
      end
    end
    return read
  end

  local function focused_tab_reads(win, pane, what)
    local allow_unclaimed = what == "review"
    local mux_win = win:mux_window()
    local target_read = resolve_for_key(pane, allow_unclaimed)
    -- Its records are on its own machine, and a key press waits for the
    -- command it runs, which there would be an ssh of seconds.
    if target_read.remote_domain then
      report_error_once(what .. "-remote-pane:" .. target_read.remote_domain, "cannot toggle " .. what
        .. ": this pane runs on the machine behind domain " .. target_read.remote_domain
        .. ", which the keys do not write to")
      return nil
    end
    if target_read.kind ~= "claimed" and target_read.kind ~= "unclaimed" then
      report_error_once(what .. "-unpublished-pane",
        "cannot toggle " .. what .. ": this pane has not published who it is")
      return nil
    end
    local panes
    if mux_win then
      -- The same race the poll walks carry: a tab can go between the listing
      -- and the read. Falling back to this pane alone is better than a key
      -- press that does nothing.
      local tabs_ok, mux_tabs = pcall(mux_win.tabs, mux_win)
      if tabs_ok and type(mux_tabs) == "table" then
        panes = runtime.tab_panes_containing_read(mux_tabs, target_read)
      end
    end
    panes = panes or { pane }
    local reads = {}
    for _, observed_pane in ipairs(panes) do
      local read = resolve_for_key(observed_pane, allow_unclaimed)
      runtime.observe_pane(win, observed_pane, read)
      if not read.remote_domain
          and (read.kind == "claimed" or (allow_unclaimed and read.kind == "unclaimed" and read.address ~= nil)) then
        reads[#reads + 1] = read
      end
    end
    return target_read, reads
  end

  --- Show the panes a key just wrote now rather than on the next tick.
  local function show_written(win, pane, written)
    if #written == 0 then return end
    for _, read in ipairs(written) do runtime.refresh_cached_pane(read, dir) end
    runtime.request_tab_bar_redraw(win, pane)
  end

  local review_key = opts.review_key
  if review_key == nil then review_key = defaults.review_key end

  if review_key then
    config.keys = config.keys or {}
    table.insert(config.keys, {
      key  = review_key.key,
      mods = review_key.mods,
      action = wezterm.action_callback(function(win, pane)
        -- The review indicator is tab-level: resolve_visible_attention lights the tab
        -- if ANY of its panes is flagged. So toggle across every pane in the
        -- focused pane's tab — toggling only the focused pane leaves a split
        -- tab stuck showing its review mark (the other pane is still flagged) and unclearable.
        -- The flag toggled is the user's own: another owner's review is that
        -- owner's to withdraw, and a press leaves it.
        local target_read, reads = focused_tab_reads(win, pane, "review")
        if not target_read then return end

        -- Decide on disk truth, never the cache. poll() reads a pane out of
        -- focus once per status_update_interval, so the cache can lag a flag
        -- another window's handler just wrote, and a clear that skipped a
        -- pane would leave the tab lit and unclearable at the next read.
        local flagged = {}
        for _, read in ipairs(reads) do
          if runtime.user_review_present(read, dir) then flagged[#flagged + 1] = read end
        end

        -- Tab already flagged → clear the user's flag from all its panes;
        -- otherwise flag the focused pane, the active pane of its tab and
        -- always a member of `panes`, so flag and clear stay symmetric.
        local written = {}
        if #flagged > 0 then
          for _, read in ipairs(flagged) do
            if runtime.run_plugin_write("clear-review", read, dir) then
              written[#written + 1] = read
            end
          end
        elseif not target_read.address then
          -- Without a verified realm and incarnation, no reader can locate a
          -- review written for this pane. A flagged tab is still cleared above.
          report_error_once("review-unaddressed-pane",
            "cannot toggle review: this pane's mux server identity is unavailable")
        elseif runtime.run_plugin_write("set-review", target_read, dir) then
          written[1] = target_read
        end
        show_written(win, pane, written)
      end),
    })
  end

  local mute_key = opts.mute_key
  if mute_key == nil then mute_key = defaults.mute_key end

  if mute_key then
    config.keys = config.keys or {}
    table.insert(config.keys, {
      key  = mute_key.key,
      mods = mute_key.mods,
      action = wezterm.action_callback(function(win, pane)
        -- A tab with any muted pane is unmuted; any other has every claimed
        -- pane muted. Decided on disk, as the review key is.
        local target_read, reads = focused_tab_reads(win, pane, "mute")
        if not target_read then return end
        if #reads == 0 then
          -- No reader would show a mute written for a pane nothing claimed.
          report_error_once("mute-unclaimed-tab",
            "cannot toggle mute: no pane of this tab has published an agent launch")
          return
        end
        local muted = {}
        for _, read in ipairs(reads) do
          if runtime.user_mute_present(read, dir) then muted[#muted + 1] = read end
        end
        local action, targets = "clear-mute", muted
        if #muted == 0 then action, targets = "set-mute", reads end
        local written = {}
        for _, read in ipairs(targets) do
          if runtime.run_plugin_write(action, read, dir) then written[#written + 1] = read end
        end
        show_written(win, pane, written)
      end),
    })
  end
end

-- Internal seams, exposed for the LuaJIT specs only. Not public API.
M._internal = {
  tab_source = runtime.tab_source,
  reset_tab_source = runtime.reset_tab_source,
  acquire_tab_source = settle_tab_source,
  settle_domain_sources = runtime.settle_domain_sources,
  parse_tab_source_response = runtime.parse_tab_source_response,
  lifecycle_facet = reader.lifecycle_facet,
  children_facet = reader.children_facet,
  ends_binding = reader.ends_binding,
  subagent_count_text = format.subagent_count_text,
  resolve_visible_attention = format.resolve_visible_attention,
  same_cached_attention = runtime.same_cached_attention,
  sample_settled_title = titles.sample_settled_title,
  settled_title_state = titles.settled_title_state,
  protocol_path = protocol_path,
  parse_wire_value = protocol_api.parse_wire_value,
  parse_wire_json = protocol_api.parse_wire_json,
  parse_v2_record = protocol_api.parse_v2_record,
  parse_v2_record_json = protocol_api.parse_v2_record_json,
  -- Read by the fixture interpreter in tests/lua/support, which drives these
  -- production functions from outside rather than living beside them.
  deep_copy = protocol_api.deep_copy,
  compare_ns20 = protocol_api.compare_ns20,
  sha256 = protocol_api.sha256,
  format_unix_ns20 = protocol_api.format_unix_ns20,
  unix_ns_parts = protocol_api.unix_ns_parts,
  age_exceeds_ms = protocol_api.age_exceeds_ms,
  address_cache_key = protocol_api.address_cache_key,
  resolve_pane_read = reader.resolve_pane_read,
  read_attention_view = reader.read_attention_view,
  user_review_present = runtime.user_review_present,
  user_mute_present = runtime.user_mute_present,
  attention_cache = runtime_state.attention_cache,
}

return M
