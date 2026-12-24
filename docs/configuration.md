# Configuration

What `apply_to_config` accepts, how the plugin builds a tab's title, and the functions it exports to your own Lua code.

## Options

All options are optional — defaults work out of the box. An unknown option, a value of the wrong type, and a `priority` or `auto_clear` that is not a list of attention types are each named once in the WezTerm log, and the default is used instead. An unknown name inside `colors` or `indicators` is named and ignored. A `title_formatter` given with `renderer = "manual"`, which draws no titles, is named and not used, and a second `apply_to_config` call is named and changes nothing:

```lua
attention.apply_to_config(config, {
  -- Render mode: "tab" | "manual". Any other value logs and means "tab".
  renderer = "tab",

  -- The state directory. The default is the first that applies:
  -- $WEZTERM_ATTENTION_DIR when set, non-empty and absolute; else
  -- $XDG_STATE_HOME/wezterm-attention when XDG_STATE_HOME is set, non-empty and
  -- absolute; else ~/.local/state/wezterm-attention. The attention command and
  -- the Pi extension resolve it the same way.
  dir = nil,

  -- Where the attention command was built, when it is not the checkout
  -- WezTerm loaded the plugin from. See Install.
  integration_root = nil,

  -- Domains whose mux runs on another machine, by domain name, and how to
  -- read that machine's records. See "Panes on another machine" in
  -- docs/mux-setup.md.
  remote_domains = nil,  -- { [domain] = { command = { ... }, socket = "...", dir = nil, attention = nil } }

  -- Custom base title (tab mode only; plugin adds indicators + colors around it)
  title_formatter = nil,  -- function(tab, ctx) -> string of plain text

  -- Base-title sources; see Custom tab titles.
  show_directory = true,
  settled_title_fallback = true,

  -- Append " · <Provider>" (for example " · Claude") when the tab's indicator
  -- comes from a pane with a provider binding.
  show_provider = false,

  -- Called after each poll with what changed in a window's pane views.
  -- See docs/consumer-guide.md, "GUI view callback".
  on_view_change = nil,  -- function(change)

  -- Tab background tints per attention type
  colors = {
    thinking = "#1c1730",  -- violet tint
    thinking_quiet = "#0f2a3f",  -- a second blue: thinking in a turn a quiet check proved an application's
    stop     = "#12271c",  -- mint tint
    quiet    = "#122033",  -- blue tint
    notify   = "#240f16",  -- rose tint
    review   = "#1a1a0c",  -- gold tint
  },

  -- Tab text indicators: all but quiet are from the Nerd Font symbols WezTerm bundles
  indicators = {
    thinking_frames = { "\u{f167a} ", "\u{f06a9} " },  -- a robot that blinks
    stop   = "\u{f00c} ",   -- a check
    held   = "\u{f186} ",   -- a crescent moon
    quiet  = "↪ ",
    notify = "\u{f06a} ",   -- an exclamation mark in a circle
    review = "\u{f02e} ",   -- a bookmark
    muted  = "\u{f1f6} ",   -- a bell with a slash
  },

  -- Priority order (last = highest)
  priority = { "thinking", "review", "stop", "notify" },

  -- Visually acknowledge these types when focusing their pane
  auto_clear = { "stop", "notify" },

  -- Review toggle keybind (false to disable). Added to config.keys, so assign
  -- config.keys before calling apply_to_config.
  review_key = { key = "b", mods = "ALT" },

  -- Mute toggle keybind (false to disable), added the same way.
  mute_key = { key = "m", mods = "ALT" },

  -- Register the plugin's own update-status poller. See
  -- "Existing update-status handler?" below.
  auto_poll = true,

  -- Ask WezTerm to rebuild the tab bar when a pane's attention changes.
  -- Set false only if your own code already repaints titles every tick
  -- (renderer = "manual" with a title drawn from your update-status handler).
  -- The plugin then never performs ActivateTabRelative(0), saving that
  -- tab-activation pass; nothing else about polling or acknowledgement changes.
  request_redraw = true,

})
```

## Render modes

There are two render modes:

| Mode | Who owns `format-tab-title` | Per-tab colors | Use when |
|------|---------------------------|----------------|----------|
| `tab` (default) | Plugin | Yes | You want it to just work |
| `manual` | You | Yes | You have a custom tab formatter |

```lua
-- Default: plugin owns everything
attention.apply_to_config(config)

-- Manual: you own format-tab-title, plugin provides helpers
attention.apply_to_config(config, { renderer = "manual" })
wezterm.on("format-tab-title", attention.wrap_title_formatter(function(tab, ctx)
  return ctx.default_title  -- your custom logic here
end))
```

## Custom tab titles

The plugin draws each tab as ` <number>: <indicator><gauge><base title> `, with ` · <provider>` before the closing space when `show_provider = true`. `<gauge>` is WezTerm's progress gauge, empty unless the tab's active pane reports a percentage or an error (see [the tab bar](tab-bar.md#states)); `wrap_title_formatter` draws it too, so a formatter need not draw its own. When the `attention` command is missing or old, both draw the [`⚠` warning](troubleshooting.md) on the focused tab, between the indicator and the gauge. The number is left out when `config.show_tab_index_in_tab_bar = false`.

The default base title is the first of these that is not empty:

1. The tab's own title, as set by `tab:set_title()` or `wezterm cli set-tab-title`.
2. The last component of the pane's current directory. `show_directory = false` skips it.
3. The pane's title, once two reads of the window's panes, normally one `status_update_interval` apart, found it unchanged. `settled_title_fallback = false` skips it, and the poll then samples no titles at all.
4. The pane's title as it is now.

Text from the first two sources, and the title from the last, has escape sequences and control characters removed and is cut to 256 bytes on a character boundary; a title with a control character in it is never used as the settled title.

In `tab` mode, pass a `title_formatter` to replace the base title without losing indicators:

```lua
attention.apply_to_config(config, {
  title_formatter = function(tab, ctx)
    -- ctx.default_title: the base title from the rule above
    -- ctx.tab_title, ctx.directory, ctx.settled_title: its sources, nil when empty
    -- ctx.attention: { indicator, type, color, subagents, subagents_uncertain,
    --   source, label, provider, review, muted, binding_health,
    --   turn_end_held, turn_end_quiet, thinking_quiet }
    local pane = tab.active_pane
    return pane.title  -- just the pane title, no directory
  end,
})
```

`ctx.attention[1]`, `[2]` and `[3]` are the indicator, type and color, for formatters written against the positional form.

The tab's `type`, `color`, `source`, `label`, `provider`, `binding_health`, `turn_end_held`, `turn_end_quiet` and `thinking_quiet` are those of the pane whose type ranks highest in `priority`, where a muted pane ranks only by its `notify` or your review flag, and a pane whose turn a quiet check proved, finished or working, ranks below every other. `subagents` is the sum of every pane's count, less those of muted panes that show no `notify`, and `subagents_uncertain`, `review` and `muted` are true when they are true for any pane of the tab.

## Existing update-status handler?

Keep it as it is. By default, the plugin registers its own `update-status` handlers, and yours (for a git status bar, say) runs beside them: WezTerm calls every handler registered for `update-status`, in the order they were registered.

One case keeps those events from the plugin. A handler that returns `false` or raises an error stops every handler registered after it, so one registered before `apply_to_config` that does either leaves the plugin only a timer of its own. That reads the panes once per `status_update_interval`, but a pane you go to is acknowledged only at the next read, and, with the `attention` command installed, the [drawn tab order](building-on-attention.md#the-drawn-tab-order) is not published. Register it after that call. Both were checked on WezTerm 20260905-195314-b99b1ca2, and the first is in its documentation for [`wezterm.on`](https://wezterm.org/config/lua/wezterm/on.html).

To decide yourself when polling happens, switch the plugin's poller off and call `attention.poll` from your handler:

```lua
attention.apply_to_config(config, { auto_poll = false })

wezterm.on('update-status', function(window, pane)
  attention.poll(window, { active_pane = pane })  -- redraw transport when no current pane is available
  -- ... your git status bar, battery, etc.
end)
```

### How often `attention.poll` reads

Call `attention.poll` on every event. For each window it reads every pane's records at most once per `status_update_interval`; in between, a call reads only the pane you are in and a pane whose activity just expired. When your last call came too early to read every pane, the plugin does that read when the interval is up.

To have a window's views current now, as before taking a snapshot of them, pass `fresh = true`: the call then reads every pane, however recently they were read. Without it a view can be one interval old. Keep it for a snapshot: when handlers pass it on every event, a read can be overtaken by the next before it ends, and the plugin then tells `on_view_change` nothing and does not notice that a pane closed. A call for a window that no GUI window shows, such as one in another workspace, always reads every pane, because WezTerm sends no events for it.

## Public API

The plugin exposes functions for use in your own WezTerm Lua code:

```lua
local attention = wezterm.plugin.require("https://github.com/pro-vi/wezterm-attention")

-- The id a pane's records are filed under: in one of the GUI's own domains
-- (local, exec, serial, WSL) its pane id; elsewhere the server pane id it
-- published (WEZTERM_ATTENTION, else WEZTERM_PANE); nil when it published neither.
local marker_id = attention.pane_marker_id(pane)

-- Read cached attention state: returns (type, frame) or nil.
-- state is the effective type: "review" when the pane's review flag outranks
-- its activity, else the activity's own type; nil when neither is in effect, as
-- when the activity was acknowledged or only the pane's subagents are running.
-- frame is the activity's frame; the `frame` row of docs/consumer-guide.md says
-- where it comes from. The call returns a single nil when the id is seen at more
-- than one full pane address; get_attention_view tells them apart.
local state, frame = attention.get_attention(marker_id)

-- Read the cached base fields plus independent lifecycle evidence, without
-- I/O: type and frame as above, the activity's source, the subagent count and
-- whether it could be read, the review flag, the provider binding and more; see
-- docs/consumer-guide.md. Nested returned values do not share mutable state with
-- the plugin cache.
local view = attention.get_attention_view(pane)

-- What the tab renderer resolves for a tab with these GUI pane ids (the
-- numbers or strings WezTerm's TabInformation carries), for a config that
-- draws one thing for several tabs, such as a folded group. Besides
-- indicator, type, color and the rest, it carries glyph, the state's own glyph
-- with no spinner frame, mute mark or count ("" for none), and priority, the
-- winning type's priority (-1 for none), so tabs can be counted by state. A
-- pane no poll has walked yet adds nothing. Read-only. A zoomed tab's
-- TabInformation lists only the zoomed pane, but the renderer counts every
-- pane of the tab; to match it, pass pane:pane_id() for each pane
-- MuxTab:panes() returns (as of WezTerm 20260905-195314-b99b1ca2).
local visible = attention.visible_attention({ 3, 4 })

-- Poll manually (for auto_poll = false); see "How often attention.poll reads"
attention.poll(window, { active_pane = pane })

-- Read every pane of the window now, before reading its views
attention.poll(window, { fresh = true })

-- Wrap a title function with attention decoration (for renderer = "manual")
wezterm.on("format-tab-title", attention.wrap_title_formatter(function(tab, ctx)
  -- ctx is the same table title_formatter receives; see Custom tab titles
  return ctx.default_title
end))
```

Which removals need a new major version, and what is private: [Compatibility](consumer-guide.md#compatibility).

## Type annotations

LuaCATS type annotations are available via [wezterm-types](https://github.com/DrKJeff16/wezterm-types) for IDE autocomplete and type checking. See [DrKJeff16/wezterm-types#145](https://github.com/DrKJeff16/wezterm-types/pull/145).
