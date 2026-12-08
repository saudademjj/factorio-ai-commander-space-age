-- Read actual passive fluid segment membership in one simulation snapshot.
local util = require("modules.util")
local F = {}

local function tile_coord(v)
  return type(v) == "number" and v >= -1000000 and v <= 1000000 and v == math.floor(v)
end

local function probe(e)
  local ok, id = pcall(function() return e.get_fluid_segment_id(1) end)
  if ok and type(id) == "number" and id > 0 then return id end
  ok, id = pcall(function() return e.fluidbox.get_fluid_segment_id(1) end)
  if ok and type(id) == "number" and id > 0 then return id end
end

-- One pipe has a single fluidbox. Inspect its real neighbours rather than
-- inferring all membership from the sampled segment IDs.
local function neighbours(e)
  local ok, boxes = pcall(function() return e.fluidbox_neighbours end)
  if not ok or type(boxes) ~= "table" or type(boxes[1]) ~= "table" then
    return nil
  end
  local unique, out = {}, {}
  for _, next_entity in pairs(boxes[1]) do
    if not (next_entity.valid and next_entity.unit_number) then return nil end
    local unit = next_entity.unit_number
    if not unique[unit] then
      unique[unit] = true
      local entry = {
        unit = unit, name = next_entity.name, direction = next_entity.direction,
        x = next_entity.position.x, y = next_entity.position.y,
      }
      local job = storage.ai_built and storage.ai_built[unit]
      if type(job) == "number" then entry.build_job = job end
      local original = storage.ai_original_job and storage.ai_original_job[unit]
      if type(original) == "number" then entry.original_build_job = original end
      if next_entity.type == "assembling-machine" then
        local ok, recipe = pcall(function() return next_entity.get_recipe() end)
        if ok and recipe then entry.recipe = recipe.name end
      end
      out[#out + 1] = entry
    end
  end
  table.sort(out, function(a, b) return a.unit < b.unit end)
  return out
end

function F.segments(args)
  local positions = args.positions
  if type(positions) ~= "table" or #positions == 0 or #positions > 1024 then
    error("fluid_segments requires 1 to 1024 pipe tiles")
  end
  local surface = util.surface(args.surface)
  local force = util.force()
  local rows = {}
  for i, pos in ipairs(positions) do
    if type(pos) ~= "table" or #pos ~= 2 or not (tile_coord(pos[1]) and tile_coord(pos[2])) then
      error("fluid_segments expects integer [x, y] pipe tiles")
    end
    local x, y = pos[1], pos[2]
    local hits = surface.find_entities_filtered{
      name = {"pipe", "pipe-to-ground"},
      position = {x + 0.5, y + 0.5},
      radius = 0.1,
      force = force,
    }
    local row = {x = x, y = y}
    if #hits ~= 1 then
      row.status = #hits == 0 and "missing" or "ambiguous"
    else
      local e = hits[1]
      row.name, row.unit, row.direction = e.name, e.unit_number, e.direction
      -- A segment match alone would also accept a player's replacement pipe.
      -- Keep job provenance separate; nil means this physical unit is untracked.
      if row.unit and storage.ai_built then
        local job = storage.ai_built[row.unit]
        if type(job) == "number" then row.build_job = job end
        local original = storage.ai_original_job and storage.ai_original_job[row.unit]
        if type(original) == "number" then row.original_build_job = original end
      end
      row.connections = neighbours(e)
      row.segment = probe(e)
      row.status = row.segment and "ok" or "unknown_segment"
    end
    rows[i] = row
  end
  return {tick = game.tick, surface = surface.name, rows = rows, owned_job_restore = true}
end


-- Discover underground candidates before routing. The caller includes a halo
-- beyond the build window, since a foreign endpoint may be outside the route.
function F.route_occupancy(args)
  local b = args.bounds
  if type(b) ~= "table" or #b ~= 4 then error("fluid_route_occupancy requires [x0,y0,x1,y1]") end
  for _, v in ipairs(b) do
    if not tile_coord(v) then error("fluid_route_occupancy bounds must be integer tiles") end
  end
  local width, height = b[3]-b[1]+1, b[4]-b[2]+1
  -- Permit narrow long manifolds but preserve the total occupancy budget.
  if width < 1 or height < 1 or width > 352 or height > 352 or width*height > 161*161 then
    error("fluid_route_occupancy bounds exceed the bounded scan budget")
  end
  local s = util.surface(args.surface)
  local hits = s.find_entities_filtered{
    area = {{b[1],b[2]},{b[3]+1,b[4]+1}},
    name = {"pipe","pipe-to-ground"},
    limit = 4097,
  }
  if #hits > 4096 then error("fluid_route_occupancy exceeds the entity limit") end
  local rows = {}
  for _, e in ipairs(hits) do
    local x, y = math.floor(e.position.x), math.floor(e.position.y)
    if b[1] <= x and x <= b[3] and b[2] <= y and y <= b[4] then
      rows[#rows+1] = {x=x,y=y,name=e.name,direction=e.direction,unit=e.unit_number}
    end
  end
  table.sort(rows, function(a,b)
    if a.x ~= b.x then return a.x < b.x end
    return a.y < b.y
  end)
  return {surface=s.name,tick=game.tick,bounds=b,rows=rows}
end

return F
