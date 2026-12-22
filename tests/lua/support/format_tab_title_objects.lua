-- Stand-ins for what WezTerm hands format-tab-title. Its objects raise on a
-- field they do not have, where a plain table gives nil and hides the read.
-- The fields are the minimum supported release's, from
-- wezterm-gui/src/termwindow/mod.rs at tag 20230320-124340-559cb7b0; a test
-- that needs a newer one sets it itself.

local function names(list)
  local set = {}
  for name in list:gmatch("%S+") do set[name] = true end
  return set
end

local function strict(known, values)
  local function read(_, key)
    local value = rawget(values, key)
    if value == nil and not known[key] then
      error("attempt to get an unknown field '" .. tostring(key) .. "'", 2)
    end
    return value
  end
  -- Userdata, as WezTerm's are, so a table-only guard fails here too. The smoke
  -- script runs in WezTerm's Lua, which cannot make one.
  if not newproxy then return setmetatable(values, { __index = read }) end
  local object = newproxy(true)
  getmetatable(object).__index = read
  getmetatable(object).__newindex = values
  return object
end

local PANE = names([[pane_id pane_index is_active is_zoomed has_unseen_output
  left top width height pixel_width pixel_height title user_vars
  foreground_process_name current_working_dir domain_name]])
local TAB = names([[tab_id tab_index is_active active_pane panes window_id
  tab_title window_title]])

return {
  pane_information = function(values) return strict(PANE, values) end,
  tab_information = function(values) return strict(TAB, values) end,
}
