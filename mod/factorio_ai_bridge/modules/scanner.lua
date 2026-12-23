-- 扫描器：矿点聚类、水源岸线、占用栅格（给指挥程序 A* 自动连接器用）、电力满足率估算、
-- 产量统计、总线饱和度采样、原型导出，以及存量工厂感知（产能审计、取料点、地图协作标签）。
-- 本模块不保存可变的模块级状态；电力采样缓存放在 storage.power_sample。

local util = require("modules.util")

local S = {}

local MAX_RADIUS = 512
local MAX_RESOURCE_RADIUS = 768
local NATURAL_TYPES = { tree = true, plant = true, ["simple-entity"] = true }
local NATURAL_OBSTACLES = { ["fulgoran-ruin-attractor"] = true }
local TRANSIENT_TYPES = {
  character = true, ["item-entity"] = true, corpse = true, ["character-corpse"] = true, particle = true,
  explosion = true, ["smoke-with-trigger"] = true, fire = true, ["highlight-box"] = true,
}
local SOLID_RESOURCE_CATS = { ["basic-solid"] = true, ["hard-solid"] = true }
local BELT_TYPES = { ["transport-belt"] = true, ["underground-belt"] = true, splitter = true }

local function raw_get(obj, key) return obj[key] end
local function safe_get(obj, key)
  local ok, v = pcall(raw_get, obj, key)
  if ok then return v end
  return nil
end
local function raw_method0(obj, key) return obj[key]() end
local function safe_call0(obj, key)
  local ok, v = pcall(raw_method0, obj, key)
  if ok then return v end
  return nil
end
local function raw_method1(obj, key, a1) return obj[key](a1) end
local function safe_call1(obj, key, a1)
  local ok, v = pcall(raw_method1, obj, key, a1)
  if ok then return v end
  return nil
end

local function tile_fluid_name(proto)
  if not proto then return nil end
  local fl = safe_get(proto, "fluid")
  if not fl then return nil end
  if type(fl) == "string" then return fl end
  return safe_get(fl, "name")
end

local function tile_layers(proto)
  if not proto then return {} end
  local cm = safe_get(proto, "collision_mask")
  if type(cm) == "table" and type(cm.layers) == "table" then return cm.layers end
  return {}
end

local function tile_supports_rail_support(name, layers, fluid)
  if layers["lava_tile"] or layers["rail_support"] or layers["rail"] or fluid == "lava" or name == "lava" or name == "lava-hot" then
    return false
  end
  if name == "oil-ocean-deep" then return false end
  if name == "oil-ocean-shallow" or name == "oil-ocean-shallow-2" or name == "ammoniacal-ocean"
      or name == "ammoniacal-ocean-2" or name == "brash-ice" then
    return true
  end
  local rs = prototypes.entity["rail-support"]
  if rs then
    local cm = safe_get(rs, "collision_mask")
    local rm = type(cm) == "table" and cm.layers or nil
    if type(rm) == "table" then
      for layer, _ in pairs(rm) do
        if layers[layer] then return false end
      end
      return true
    end
  end
  return not layers["water_tile"]
end

--- Space Age 地形格分类：
---   L 岩浆   O 浅油海(可放高架桥墩)   D 深油海   I 氨海/碎冰(可放高架桥墩)
---   M 可融化冰面(需铺 concrete，不可直放管/建筑)   W Gleba 湿地   ~ 普通水
local function classify_tile_proto(name, proto, extended)
  if name == "out-of-map" then return "X" end
  local layers = tile_layers(proto)
  local fl = tile_fluid_name(proto)
  if layers["water_tile"] or layers["lava_tile"] then
    if not extended then return "~" end
    if layers["lava_tile"] or fl == "lava" or name == "lava" or name == "lava-hot" then return "L" end
    if fl == "heavy-oil" or string.sub(name, 1, 10) == "oil-ocean-" then
      return tile_supports_rail_support(name, layers, fl) and "O" or "D"
    end
    if fl == "ammoniacal-solution" or name == "ammoniacal-ocean" or name == "ammoniacal-ocean-2" or name == "brash-ice" then
      return "I"
    end
    if string.sub(name, 1, 8) == "wetland-" then return "W" end
    return "~"
  end
  if layers.meltable then return "M" end
  return "."
end

local function classify_tile_char(tile, extended)
  return classify_tile_proto(tile.name, tile.prototype, extended)
end

local function has_lava_only_tiles()
  for _, tl in pairs(prototypes.tile) do
    local layers = tile_layers(tl)
    if layers["lava_tile"] and not layers["water_tile"] then return true end
  end
  return false
end

local function clamp_radius(r, default, maximum)
  r = tonumber(r) or default
  maximum = maximum or MAX_RADIUS
  if r > maximum then r = maximum end
  if r < 1 then r = 1 end
  return r
end

---------------------------------------------------------------------------
-- 矿点聚类：按 cell×cell 网格汇总，再做 8 邻接连通分量
---------------------------------------------------------------------------

function S.resources(args)
  local surf = util.surface(args.surface)
  local center = util.pos(args.center or { 0, 0 })
  local radius = clamp_radius(args.radius, 128, args.district_survey == true and 1024 or MAX_RESOURCE_RADIUS)
  local cell = math.max(2, math.floor(tonumber(args.cell) or 8))
  local origin = args.origin and util.pos(args.origin) or center
  local ents = surf.find_entities_filtered { area = util.area_around(center, radius), type = "resource", name = args.names }
  if args.include_plants or args.plants then
    local plants = surf.find_entities_filtered { area = util.area_around(center, radius), type = "plant", name = args.names }
    for _, pe in pairs(plants) do ents[#ents + 1] = pe end
  end

  -- name -> "cx:cy" -> { amount, n, sx, sy }
  local grid = {}
  for _, e in pairs(ents) do
    local p = e.position
    local cx, cy = math.floor(p.x / cell), math.floor(p.y / cell)
    local g = grid[e.name]
    if not g then g = {}; grid[e.name] = g end
    local k = cx .. ":" .. cy
    local c = g[k]
    if not c then c = { cx = cx, cy = cy, amount = 0, n = 0, sx = 0, sy = 0 }; g[k] = c end
    local a = (e.type == "resource" and e.amount) or 1
    c.amount = c.amount + a
    c.n = c.n + 1
    c.sx = c.sx + p.x * a
    c.sy = c.sy + p.y * a
  end

  local clusters = {}
  for name, g in pairs(grid) do
    local seen = {}
    for k, c in pairs(g) do
      if not seen[k] then
        -- 广度优先合并相邻网格
        local stack = { c }
        seen[k] = true
        local acc = { amount = 0, n = 0, sx = 0, sy = 0, x1 = c.cx, y1 = c.cy, x2 = c.cx, y2 = c.cy }
        while #stack > 0 do
          local cur = table.remove(stack)
          acc.amount = acc.amount + cur.amount
          acc.n = acc.n + cur.n
          acc.sx = acc.sx + cur.sx
          acc.sy = acc.sy + cur.sy
          if cur.cx < acc.x1 then acc.x1 = cur.cx end
          if cur.cy < acc.y1 then acc.y1 = cur.cy end
          if cur.cx > acc.x2 then acc.x2 = cur.cx end
          if cur.cy > acc.y2 then acc.y2 = cur.cy end
          for dx = -1, 1 do
            for dy = -1, 1 do
              local nk = (cur.cx + dx) .. ":" .. (cur.cy + dy)
              local nc = g[nk]
              if nc and not seen[nk] then
                seen[nk] = true
                stack[#stack + 1] = nc
              end
            end
          end
        end
        local cxw = acc.amount > 0 and acc.sx / acc.amount or (acc.x1 + acc.x2 + 1) * cell / 2
        local cyw = acc.amount > 0 and acc.sy / acc.amount or (acc.y1 + acc.y2 + 1) * cell / 2
        local cpos = { x = util.round(cxw, 1), y = util.round(cyw, 1) }
        clusters[#clusters + 1] = {
          resource = name,
          center = cpos,
          amount = acc.amount,
          tiles = acc.n,
          box = { acc.x1 * cell, acc.y1 * cell, (acc.x2 + 1) * cell, (acc.y2 + 1) * cell },
          dist = util.round(util.dist(cpos, origin), 1),
        }
      end
    end
  end
  table.sort(clusters, function(a, b)
    if a.dist ~= b.dist then return a.dist < b.dist end
    return a.resource < b.resource
  end)
  local limit = tonumber(args.limit) or 24
  local out = {}
  for i = 1, math.min(limit, #clusters) do out[i] = clusters[i] end
  return { clusters = out, total_clusters = #clusters, scanned = #ents }
end

---------------------------------------------------------------------------
-- 资源实体列表（原油井这类流体资源：每口井一个实体，要逐个放抽油机）
---------------------------------------------------------------------------

-- 让 center 周围 chunks 格区块半径内还没生成的区块立刻生成（新地图只生成了出生点附近，远处矿点扫不到）
function S.generate_chunks(args)
  local surf = util.surface(args.surface)
  local center = util.pos(args.center or { 0, 0 })
  local r = math.floor(tonumber(args.chunks) or 8)
  if r < 1 then r = 1 end
  if r > 16 then r = 16 end
  local cx, cy = math.floor(center.x / 32), math.floor(center.y / 32)
  local missing = 0
  for dx = -r, r do
    for dy = -r, r do
      if not surf.is_chunk_generated({ cx + dx, cy + dy }) then missing = missing + 1 end
    end
  end
  if missing > 0 then
    surf.request_to_generate_chunks(center, r)
    surf.force_generate_chunk_requests()
  end
  return { missing = missing, chunks = r }
end

function S.resource_entities(args)
  local surf = util.surface(args.surface)
  local area = util.area(args.area)
  local w = area.right_bottom.x - area.left_top.x
  local h = area.right_bottom.y - area.left_top.y
  if w <= 0 or h <= 0 or w * h > 1048576 then error("区域必须非空且不超过 1024x1024") end
  local limit = math.min(tonumber(args.limit) or 400, 2000)
  local out = {}
  for _, e in pairs(surf.find_entities_filtered { area = area, type = "resource", name = args.name }) do
    if #out >= limit then break end
    out[#out + 1] = { name = e.name, x = e.position.x, y = e.position.y, amount = e.amount }
  end
  return { entities = out }
end

---------------------------------------------------------------------------
-- 水源：找有陆地相邻的水格（岸线），按 16 格聚类返回候选点
---------------------------------------------------------------------------

-- 还没生成的区块读出来是 out-of-map，它也带 water_tile 碰撞层：不算水（否则未探索区的边缘会被当成岸线放抽水泵）
local function liquid_tile_lists(surf, area)
  local ok, tiles = pcall(surf.find_tiles_filtered, { area = area, collision_mask = "water_tile" })
  if not ok then
    tiles = surf.find_tiles_filtered { area = area, name = { "water", "deepwater", "water-green", "deepwater-green", "water-shallow", "water-mud" } }
  end
  -- 兼容只带 lava_tile 不带 water_tile 的岩浆块（Space Age 2.1 中所有岩浆地块均已含 water_tile）
  if has_lava_only_tiles() then
    local okl, ltiles = pcall(surf.find_tiles_filtered, { area = area, collision_mask = "lava_tile" })
    return tiles, okl and ltiles or nil
  end
  return tiles, nil
end

local function find_liquid_tiles(surf, area)
  local tiles, ltiles = liquid_tile_lists(surf, area)
  local out = {}
  local seen = {}
  for _, t in pairs(tiles) do
    if t.name ~= "out-of-map" then
      local p = t.position
      seen[p.x .. ":" .. p.y] = true
      out[#out + 1] = t
    end
  end
  if ltiles then
    for _, t in pairs(ltiles) do
      local p = t.position
      local k = p.x .. ":" .. p.y
      if t.name ~= "out-of-map" and not seen[k] then
        seen[k] = true
        out[#out + 1] = t
      end
    end
  end
  return out
end

local function scan_shores(args, default_fluid)
  local surf = util.surface(args.surface)
  local center = util.pos(args.center or { 0, 0 })
  local radius = clamp_radius(args.radius, 128)
  local want_fluid = args.fluid
  if want_fluid == nil then want_fluid = default_fluid end
  local all_tiles = find_liquid_tiles(surf, util.area_around(center, radius))
  local water = {}
  local matched = {}
  local fluids = {}
  for _, t in pairs(all_tiles) do
    local p = t.position
    local fl = tile_fluid_name(t.prototype)
    if fl then fluids[fl] = (fluids[fl] or 0) + 1 end
    water[p.x .. ":" .. p.y] = true
    if (want_fluid == nil and fl ~= nil) or (want_fluid ~= nil and fl == want_fluid) then
      matched[#matched + 1] = { tile = t, fluid = fl }
    end
  end
  local bins = {}
  for _, item in ipairs(matched) do
    local t = item.tile
    local p = t.position
    local fl = item.fluid
    -- 岸线：四邻里有非液体格
    local shore = not (water[(p.x + 1) .. ":" .. p.y] and water[(p.x - 1) .. ":" .. p.y]
      and water[p.x .. ":" .. (p.y + 1)] and water[p.x .. ":" .. (p.y - 1)])
    if shore then
      local k = (fl or "") .. ":" .. math.floor(p.x / 16) .. ":" .. math.floor(p.y / 16)
      local b = bins[k]
      local d2 = util.dist2(p, center)
      if not b then
        bins[k] = { pos = { x = p.x + 0.5, y = p.y + 0.5 }, n = 1, d2 = d2, fluid = fl, tile = t.name }
      else
        b.n = b.n + 1
        if d2 < b.d2 then b.d2 = d2; b.pos = { x = p.x + 0.5, y = p.y + 0.5 }; b.tile = t.name end
      end
    end
  end
  local arr = {}
  for _, b in pairs(bins) do
    arr[#arr + 1] = { pos = b.pos, shore_tiles = b.n, dist = util.round(math.sqrt(b.d2), 1), fluid = b.fluid, tile = b.tile }
  end
  table.sort(arr, function(a, b) return a.dist < b.dist end)
  local out = {}
  for i = 1, math.min(tonumber(args.limit) or 8, #arr) do out[i] = arr[i] end
  return { water_tiles = #matched, total_liquid_tiles = #all_tiles, fluids = fluids, shores = out }
end

--- 水源岸线：默认只返回真正可抽水（fluid == "water"）的岸线，避免把岩浆/油海/氨海误报为水源；
--- 传 args.fluid 可查指定流体（"lava" / "heavy-oil" / "ammoniacal-solution"）。
function S.water(args)
  return scan_shores(args or {}, "water")
end

--- 全星球流体岸线：不传 fluid 返回所有近海流体（水、岩浆、重油海、氨海）并带 fluid 标签。
function S.fluid_shores(args)
  return scan_shores(args or {}, nil)
end

---------------------------------------------------------------------------
-- 占用栅格：给 指挥程序选址与 A* 曼哈顿布线用
--   .  空地      T 树/石（可清）   ~ 水      R 矿（可建，矿不阻挡建筑）
--   H 人类建筑  A AI 建筑         X 其他阵营/悬崖等不可清障碍
--   belt 详情另外列出（位置、方向、物品）
---------------------------------------------------------------------------

function S.is_ai_built(e)
  local un = e.unit_number
  if un ~= nil then return storage.ai_built ~= nil and storage.ai_built[un] ~= nil end
  local map = storage.ai_built_pos
  if not map then return false end
  local p = e.position
  local base = e.name .. "@" .. p.x .. "," .. p.y
  local sidx = e.surface and e.surface.index
  if sidx ~= nil and map[tostring(sidx) .. ":" .. base] ~= nil then return true end
  return map[base] ~= nil
end

function S.area_grid(args)
  local surf = util.surface(args.surface)
  local area = util.area(args.area)
  local floor, ceil = math.floor, math.ceil
  local x0, y0 = floor(area.left_top.x), floor(area.left_top.y)
  local x1, y1 = ceil(area.right_bottom.x), ceil(area.right_bottom.y)
  local w, h = x1 - x0, y1 - y0
  if w <= 0 or h <= 0 or w * h > 65536 then error("区域必须非空且不超过 65536 格") end
  local force = util.force()
  local extended = args.extended and true or false
  -- Belt contents cost two transport-line reads per belt and most of the reply's JSON; no caller reads them by default.
  local belt_items = args.belt_items == true
  local prio = {
    ["."] = 0, R = 1, M = 2, T = 3, A = 4, H = 5, X = 6,
    ["~"] = 7, L = 7, O = 7, D = 7, I = 7, W = 7,
  }
  local search = { left_top = { x = x0, y = y0 }, right_bottom = { x = x1, y = y1 } }
  local total_cells = w * h
  local need_lava = has_lava_only_tiles()

  -- 统计液体格数量：液体占主导（如 Fulgora 油海、Aquilo 氨海、Nauvis 大湖）时反填主液格并只扫少数干地/异类液格
  local ok_cnt, n_liq = pcall(surf.count_tiles_filtered, { area = search, collision_mask = "water_tile" })
  local fill_ch = "."
  local inverted = false
  local other_groups = nil
  local dom_names = nil
  if ok_cnt and type(n_liq) == "number" and n_liq > total_cells * 0.5 then
    if not extended then
      fill_ch = "~"
      inverted = true
    else
      local by_ch = {}
      local ch_order = {}
      for name, tl in pairs(prototypes.tile) do
        if name ~= "out-of-map" then
          local layers = tile_layers(tl)
          if layers["water_tile"] then
            local ch = classify_tile_proto(name, tl, true)
            local list = by_ch[ch]
            if not list then list = {}; by_ch[ch] = list; ch_order[#ch_order + 1] = ch end
            list[#list + 1] = name
          end
        end
      end
      local dom_ch, dom_n = nil, 0
      local counts = {}
      for i = 1, #ch_order do
        local ch = ch_order[i]
        local okc, cn = pcall(surf.count_tiles_filtered, { area = search, name = by_ch[ch] })
        local c = (okc and type(cn) == "number") and cn or 0
        counts[ch] = c
        if c > dom_n then dom_ch, dom_n = ch, c end
      end
      if dom_ch and (total_cells - dom_n) < n_liq * 0.85 then
        fill_ch = dom_ch
        dom_names = by_ch[dom_ch]
        inverted = true
        other_groups = {}
        for i = 1, #ch_order do
          local ch = ch_order[i]
          if ch ~= dom_ch and (counts[ch] or 0) > 0 then
            other_groups[#other_groups + 1] = { ch = ch, names = by_ch[ch] }
          end
        end
      end
    end
  end

  local grid = {}
  for y = 1, h do
    local row = {}
    for x = 1, w do row[x] = fill_ch end
    grid[y] = row
  end

  local x1m1, y1m1 = x1 - 1, y1 - 1
  local ox, oy = 1 - x0, 1 - y0
  local function mark_coords(ltx, lty, rbx, rby, ch, want)
    local bx0 = floor(ltx + 0.01)
    if bx0 < x0 then bx0 = x0 end
    local by0 = floor(lty + 0.01)
    if by0 < y0 then by0 = y0 end
    local bx1 = ceil(rbx - 0.01) - 1
    if bx1 > x1m1 then bx1 = x1m1 end
    local by1 = ceil(rby - 0.01) - 1
    if by1 > y1m1 then by1 = y1m1 end
    if bx0 == bx1 and by0 == by1 then
      local row = grid[by0 + oy]
      local tx = bx0 + ox
      if prio[row[tx]] < want then row[tx] = ch end
      return
    end
    for ty = by0, by1 do
      local row = grid[ty + oy]
      for tx = bx0 + ox, bx1 + ox do
        if prio[row[tx]] < want then row[tx] = ch end
      end
    end
  end

  local function mark_box(box, ch, want)
    local lt, rb = box.left_top, box.right_bottom
    mark_coords(lt.x, lt.y, rb.x, rb.y, ch, want)
  end

  if inverted then
    local dry = surf.find_tiles_filtered { area = search, collision_mask = "water_tile", invert = true }
    for i = 1, #dry do
      local p = dry[i].position
      local row = grid[p.y + oy]
      if row then
        local tx = p.x + ox
        if tx >= 1 and tx <= w then row[tx] = "." end
      end
    end
    if other_groups then
      for gi = 1, #other_groups do
        local grp = other_groups[gi]
        local ch = grp.ch
        local gt = surf.find_tiles_filtered { area = search, name = grp.names }
        for i = 1, #gt do
          local p = gt[i].position
          local row = grid[p.y + oy]
          if row then
            local tx = p.x + ox
            if tx >= 1 and tx <= w then row[tx] = ch end
          end
        end
      end
    end
    if need_lava then
      local okl, ltiles = pcall(surf.find_tiles_filtered, { area = search, collision_mask = "lava_tile" })
      if okl and ltiles then
        local tile_chars = {}
        for i = 1, #ltiles do
          local t = ltiles[i]
          local name = t.name
          if name ~= "out-of-map" then
            local ch = tile_chars[name]
            if not ch then ch = classify_tile_char(t, extended); tile_chars[name] = ch end
            local p = t.position
            local row = grid[p.y + oy]
            if row then
              local tx = p.x + ox
              if tx >= 1 and tx <= w then row[tx] = ch end
            end
          end
        end
      end
    end
  elseif (not ok_cnt) or n_liq > 0 or need_lava then
    local tile_chars = {}
    local t1, t2 = liquid_tile_lists(surf, search)
    if t1 then
      for i = 1, #t1 do
        local t = t1[i]
        local name = t.name
        if name ~= "out-of-map" then
          local ch = tile_chars[name]
          if not ch then ch = classify_tile_char(t, extended); tile_chars[name] = ch end
          local p = t.position
          local row = grid[p.y + oy]
          if row then
            local tx = p.x + ox
            if tx >= 1 and tx <= w then row[tx] = ch end
          end
        end
      end
    end
    if t2 then
      for i = 1, #t2 do
        local t = t2[i]
        local name = t.name
        if name ~= "out-of-map" then
          local ch = tile_chars[name]
          if not ch then ch = classify_tile_char(t, extended); tile_chars[name] = ch end
          local p = t.position
          local row = grid[p.y + oy]
          if row then
            local tx = p.x + ox
            if tx >= 1 and tx <= w and prio[row[tx]] < 7 then row[tx] = ch end
          end
        end
      end
    end
  end

  -- Aquilo 可融化冰面（ice-rough / ice-smooth / ice-platform）：带 meltable 碰撞层，不可直放管/建筑，标 'M'（需铺 concrete）
  local okm, mtiles = pcall(surf.find_tiles_filtered, { area = search, collision_mask = "meltable" })
  if okm and mtiles then
    for i = 1, #mtiles do
      local t = mtiles[i]
      if t.name ~= "out-of-map" then
        local p = t.position
        local row = grid[p.y + oy]
        if row then
          local tx = p.x + ox
          if tx >= 1 and tx <= w and row[tx] == "." then row[tx] = "M" end
        end
      end
    end
  end

  -- 2.1.24 实测：还没生成的区块里找不到任何地块（也不是 out-of-map），以前会被读成空地，选址和总线以为能建，
  -- 放的时候游戏又说放不下（只报 blocked）。整块标成硬障碍（与原语义 prio['X']=6 一致：保留已预生成的液体/太空 prio=7 地块）
  for cy = floor(y0 / 32), floor(y1m1 / 32) do
    for cx = floor(x0 / 32), floor(x1m1 / 32) do
      if not surf.is_chunk_generated({ cx, cy }) then
        local bx0 = cx * 32
        if bx0 < x0 then bx0 = x0 end
        local by0 = cy * 32
        if by0 < y0 then by0 = y0 end
        local bx1 = cx * 32 + 31
        if bx1 > x1m1 then bx1 = x1m1 end
        local by1 = cy * 32 + 31
        if by1 > y1m1 then by1 = y1m1 end
        if not inverted then
          for ty = by0, by1 do
            local row = grid[ty + oy]
            for tx = bx0 + ox, bx1 + ox do
              if prio[row[tx]] < 6 then row[tx] = "X" end
            end
          end
        else
          local cbox = { left_top = { x = bx0, y = by0 }, right_bottom = { x = bx1 + 1, y = by1 + 1 } }
          local c_cells = (bx1 - bx0 + 1) * (by1 - by0 + 1)
          local okw, cw = pcall(surf.count_tiles_filtered, { area = cbox, collision_mask = "water_tile" })
          cw = (okw and type(cw) == "number") and cw or 0
          local all_dom = false
          if cw == c_cells then
            if not extended then
              all_dom = true
            elseif dom_names then
              local okd, cd = pcall(surf.count_tiles_filtered, { area = cbox, name = dom_names })
              all_dom = (okd and cd == c_cells)
            end
          end
          if not all_dom then
            for ty = by0, by1 do
              local row = grid[ty + oy]
              for tx = bx0 + ox, bx1 + ox do row[tx] = "X" end
            end
            if cw > 0 then
              local tile_chars = {}
              local okf, ctiles = pcall(surf.find_tiles_filtered, { area = cbox, collision_mask = "water_tile" })
              if okf and ctiles then
                for i = 1, #ctiles do
                  local t = ctiles[i]
                  local name = t.name
                  if name ~= "out-of-map" then
                    local ch = tile_chars[name]
                    if not ch then ch = classify_tile_char(t, extended); tile_chars[name] = ch end
                    local p = t.position
                    local row = grid[p.y + oy]
                    if row then
                      local tx = p.x + ox
                      if tx >= 1 and tx <= w then row[tx] = ch end
                    end
                  end
                end
              end
            end
          end
        end
      end
    end
  end

  -- 没生成的区块边界 out-of-map：按悬崖一类的硬障碍标（直接覆写 'X'，与原语义跳过 liquid 后标 'X' 完全一致）
  local oom = surf.find_tiles_filtered { area = search, name = "out-of-map" }
  for i = 1, #oom do
    local p = oom[i].position
    local row = grid[p.y + oy]
    if row then
      local tx = p.x + ox
      if tx >= 1 and tx <= w then row[tx] = "X" end
    end
  end

  local fast_json = (args._fast_json == true) and (not belt_items)
  local belts = {}
  local belt_parts = fast_json and {} or nil
  local quoted_names = fast_json and {} or nil
  local belts_n = 0
  local function emit_belt_json(bname, px, py, dir, ug, ai)
    local qn = quoted_names[bname]
    if not qn then
      qn = '"' .. string.gsub(string.gsub(bname, '\\', '\\\\'), '"', '\\"') .. '"'
      quoted_names[bname] = qn
    end
    local s = '{"name":' .. qn .. ',"x":' .. px .. ',"y":' .. py .. ',"dir":' .. dir
    if ug then s = s .. ',"ug":"' .. ug .. '"' end
    if ai then s = s .. ',"ai":true' end
    belt_parts[belts_n] = s .. '}'
  end

  -- 旋转不变实体的 collision_box 缓存：避免为每个 1x1/对称实体构造 3 张 bounding_box 表
  local sym_cb = {}
  local function mark_entity(e, ename, ch, want)
    local cb = sym_cb[ename]
    if cb == nil then
      local pr = e.prototype
      local c = pr.collision_box
      local ltx, lty, rbx, rby = c.left_top.x, c.left_top.y, c.right_bottom.x, c.right_bottom.y
      if (not pr.supports_direction) or (ltx == -rbx and lty == -rby and ltx == lty) then
        cb = { ltx, lty, rbx, rby }
      else
        cb = false
      end
      sym_cb[ename] = cb
    end
    if cb then
      local p = e.position
      mark_coords(p.x + cb[1], p.y + cb[2], p.x + cb[3], p.y + cb[4], ch, want)
      return p
    end
    mark_box(e.bounding_box, ch, want)
    return nil
  end

  local ai_built_map = storage.ai_built
  local ai_built_pos = storage.ai_built_pos
  local has_pos_map = ai_built_pos ~= nil and next(ai_built_pos) ~= nil
  local sidx_prefix = tostring(surf.index) .. ":"
  local force_index, own_force = force.index, force.name ~= "neutral"
  local ents = surf.find_entities_filtered { area = search }
  for i = 1, #ents do
    local e = ents[i]
    local ty = e.type
    if ty == "resource" then
      local ename = e.name
      local cb = sym_cb[ename]
      if cb == nil then
        local c = e.prototype.collision_box
        cb = { c.left_top.x, c.left_top.y, c.right_bottom.x, c.right_bottom.y }
        sym_cb[ename] = cb
      end
      local p = e.position
      local bx0 = floor(p.x + cb[1] + 0.01)
      if bx0 < x0 then bx0 = x0 end
      local by0 = floor(p.y + cb[2] + 0.01)
      if by0 < y0 then by0 = y0 end
      local bx1 = ceil(p.x + cb[3] - 0.01) - 1
      if bx1 > x1m1 then bx1 = x1m1 end
      local by1 = ceil(p.y + cb[4] - 0.01) - 1
      if by1 > y1m1 then by1 = y1m1 end
      if bx0 == bx1 and by0 == by1 then
        local row = grid[by0 + oy]
        local tx = bx0 + ox
        if row[tx] == "." then row[tx] = "R" end
      else
        for ty2 = by0, by1 do
          local row = grid[ty2 + oy]
          for tx = bx0 + ox, bx1 + ox do
            if row[tx] == "." then row[tx] = "R" end
          end
        end
      end
    elseif ty == "tree" or (ty == "plant" and e.force and e.force.name == "neutral") then
      mark_entity(e, e.name, "T", 3)
    elseif ty == "simple-entity" then
      mark_box(e.bounding_box, "T", 3)
    elseif ty == "cliff" or (ty == "lightning-attractor" and NATURAL_OBSTACLES[e.name]) then
      mark_box(e.bounding_box, "X", 6)
    elseif own_force and e.force_index == force_index then
      if ty == "entity-ghost" then
        local tags = e.tags
        if tags and tags.fai_job then
          mark_box(e.bounding_box, "A", 4)
          local gty = e.ghost_type
          if BELT_TYPES[gty] and belts_n < 2000 then
            belts_n = belts_n + 1
            local pos = e.position
            local ug = gty == "underground-belt" and e.belt_to_ground_type or nil
            if fast_json then
              emit_belt_json(e.ghost_name, pos.x, pos.y, e.direction, ug, true)
            else
              belts[belts_n] = {
                name = e.ghost_name, x = pos.x, y = pos.y, dir = e.direction,
                ug = ug,
                items = belt_items and {} or nil, ai = true,
              }
            end
          end
        end
      elseif ty ~= "character" and ty ~= "item-entity" and ty ~= "character-corpse"
        and ty ~= "cargo-pod" and ty ~= "rocket-silo-rocket" and ty ~= "rocket-silo-rocket-shadow"
        and ty ~= "construction-robot" and ty ~= "logistic-robot" then
        local un = e.unit_number
        local owned = false
        local pos = nil
        local ename = nil
        if un ~= nil then
          owned = ai_built_map ~= nil and ai_built_map[un] ~= nil
        elseif has_pos_map then
          pos = e.position
          ename = e.name
          local base = ename .. "@" .. pos.x .. "," .. pos.y
          owned = (ai_built_pos[sidx_prefix .. base] ~= nil) or (ai_built_pos[base] ~= nil)
        end
        if not ename then ename = e.name end
        local ch = owned and "A" or "H"
        local want = owned and 4 or 5
        local used_pos = mark_entity(e, ename, ch, want)
        if BELT_TYPES[ty] and belts_n < 2000 then
          belts_n = belts_n + 1
          pos = used_pos or pos or e.position
          if fast_json then
            local ug = ty == "underground-belt" and e.belt_to_ground_type or nil
            emit_belt_json(ename, pos.x, pos.y, e.direction, ug, owned)
          else
            local items
            if belt_items then
              items = {}
              for li = 1, 2 do
                for name, n in pairs(util.contents_to_map(e.get_transport_line(li).get_contents())) do items[name] = (items[name] or 0) + n end
              end
            end
            belts[belts_n] = {
              name = ename, x = pos.x, y = pos.y, dir = e.direction,
              ug = ty == "underground-belt" and e.belt_to_ground_type or nil,
              items = items, ai = owned or nil,
            }
          end
        end
      end
    elseif not TRANSIENT_TYPES[ty] then
      mark_box(e.bounding_box, "X", 6)
    end
  end

  local rows = {}
  for y = 1, h do rows[y] = table.concat(grid[y]) end
  if fast_json then
    local belts_json = belts_n == 0 and '{}' or ('[' .. table.concat(belt_parts, ',') .. ']')
    return {
      __raw_json = '{"x0":' .. x0 .. ',"y0":' .. y0 .. ',"w":' .. w .. ',"h":' .. h
        .. ',"rows":["' .. table.concat(rows, '","') .. '"],"belts":' .. belts_json .. '}',
    }
  end
  return { x0 = x0, y0 = y0, w = w, h = h, rows = rows, belts = belts }
end

--- 矿物分布：O 是目标矿，R 是别的固体矿（含 Vulcanus hard-solid 钨矿），. 是没矿。
--- 传 include_plants=true 或 ore 为植物名（yumako-tree / jellystem）时一并扫描 Gleba 植物。
function S.resource_grid(args)
  local surf = util.surface(args.surface)
  local area = util.area(args.area)
  local x0, y0 = math.floor(area.left_top.x), math.floor(area.left_top.y)
  local x1, y1 = math.ceil(area.right_bottom.x), math.ceil(area.right_bottom.y)
  local w, h = x1 - x0, y1 - y0
  if w <= 0 or h <= 0 or w * h > 65536 then error("区域必须非空且不超过 65536 格") end
  local grid = {}
  for y = 1, h do
    local row = {}
    for x = 1, w do row[x] = "." end
    grid[y] = row
  end
  local ore = args.ore
  local n, plant_n = 0, 0
  local categories = {}
  for _, e in pairs(surf.find_entities_filtered { area = { { x0, y0 }, { x1, y1 } }, type = "resource" }) do
    local tx, ty = math.floor(e.position.x) - x0 + 1, math.floor(e.position.y) - y0 + 1
    local cat = e.prototype.resource_category
    if tx >= 1 and tx <= w and ty >= 1 and ty <= h and SOLID_RESOURCE_CATS[cat] then
      categories[e.name] = cat
      if e.name == ore then
        grid[ty][tx] = "O"
        n = n + 1
      elseif grid[ty][tx] == "." then
        grid[ty][tx] = "R"
      end
    end
  end
  local want_plants = args.include_plants or args.plants or (ore and prototypes.entity[ore] and prototypes.entity[ore].type == "plant")
  if want_plants then
    for _, e in pairs(surf.find_entities_filtered { area = { { x0, y0 }, { x1, y1 } }, type = "plant" }) do
      local tx, ty = math.floor(e.position.x) - x0 + 1, math.floor(e.position.y) - y0 + 1
      if tx >= 1 and tx <= w and ty >= 1 and ty <= h then
        categories[e.name] = "plant"
        if e.name == ore then
          grid[ty][tx] = "O"
          n = n + 1
          plant_n = plant_n + 1
        elseif grid[ty][tx] == "." then
          grid[ty][tx] = "R"
        end
      end
    end
  end
  local soil_rows = nil
  local soil_n = 0
  if type(args.soil_tiles) == "table" and #args.soil_tiles > 0 then
    local sgrid = {}
    for y = 1, h do
      local row = {}
      for x = 1, w do row[x] = "." end
      sgrid[y] = row
    end
    local ok_s, stiles = pcall(surf.find_tiles_filtered, { area = { { x0, y0 }, { x1, y1 } }, name = args.soil_tiles })
    if ok_s and stiles then
      for _, tl in pairs(stiles) do
        local tx, ty = math.floor(tl.position.x) - x0 + 1, math.floor(tl.position.y) - y0 + 1
        if tx >= 1 and tx <= w and ty >= 1 and ty <= h then
          sgrid[ty][tx] = "S"
          soil_n = soil_n + 1
        end
      end
    end
    soil_rows = {}
    for y = 1, h do soil_rows[y] = table.concat(sgrid[y]) end
  end
  local rows = {}
  for y = 1, h do rows[y] = table.concat(grid[y]) end
  return { x0 = x0, y0 = y0, w = w, h = h, rows = rows, ore_tiles = n, plant_tiles = plant_n, soil_rows = soil_rows, soil_tiles = soil_n, categories = categories }
end

--- 点火：给区域里 AI 建的、燃料栏是空的烧煤建筑（锅炉、烧煤机械臂…）各放几块燃料。
--- 只在沙盒（instant）模式由指挥层调用；其他模式提示玩家或让 AI 角色自己放。
function S.kickstart_fuel(args)
  local cfg = util.cfg()
  if not (cfg.allow_cheats or cfg.free_materials) then
    return { fueled = {}, reason = "fuel_stock_required" }
  end
  local surf = util.surface(args.surface)
  local item = args.item or "coal"
  local count = math.max(1, math.min(50, math.floor(tonumber(args.count) or 5)))
  local done = {}
  for _, e in pairs(surf.find_entities_filtered { area = util.area(args.area), force = util.force() }) do
    if S.is_ai_built(e) then
      local inv = e.get_fuel_inventory()
      if inv and inv.is_empty() and inv.can_insert({ name = item, count = count }) then
        local n = inv.insert({ name = item, count = count })
        if n > 0 then done[#done + 1] = { name = e.name, x = e.position.x, y = e.position.y, n = n } end
      end
    end
  end
  return { fueled = done }
end

---------------------------------------------------------------------------
-- 电力：按电网采样耗电机器，估算满足率
--   working -> 1；low_power -> 缓冲能量 / 缓冲容量；no_power -> 0；空闲类状态不计入
---------------------------------------------------------------------------

local CONSUMER_TYPES = {
  "assembling-machine", "furnace", "lab", "mining-drill", "inserter", "radar", "roboport",
  "beacon", "electric-turret", "pump", "rocket-silo",
}

local function refresh_power_sample(surf, force)
  local per_net = {}
  local nets = {}
  for _, e in pairs(surf.find_entities_filtered { force = force, type = CONSUMER_TYPES }) do
    if e.prototype.electric_energy_source_prototype then
      local nid = e.electric_network_id
      if nid then
        local list = per_net[nid]
        if not list then list = {}; per_net[nid] = list; nets[#nets + 1] = nid end
        if #list < 24 then list[#list + 1] = e end
      end
    end
  end
  local boilers = surf.find_entities_filtered { name = "boiler", force = force }
  storage.power_samples = storage.power_samples or {}
  storage.power_samples[surf.index] = { tick = game.tick, surface = surf.index, nets = nets, per_net = per_net, boilers = boilers }
end

function S.invalidate_power_sample(surface_index)
  if not storage.power_samples then return end
  if surface_index then
    storage.power_samples[surface_index] = nil
  else
    storage.power_samples = {}
  end
end

function S.invalidate_power_sample_if_empty(surface_index)
  local samples = storage.power_samples
  if not (samples and surface_index) then return end
  local ps = samples[surface_index]
  if ps and (not ps.nets or #ps.nets == 0) then
    samples[surface_index] = nil
  end
end

function S.power(args)
  args = args or {}
  local surf = util.surface(args.surface)
  local force = util.force()
  storage.power_samples = storage.power_samples or {}
  local ps = storage.power_samples[surf.index]
  local ttl = (ps and ps.nets and #ps.nets == 0) and 600 or 18000
  if not ps or game.tick - ps.tick > ttl or args.refresh or (not args.skip_boilers and ps.boilers == nil) then
    refresh_power_sample(surf, force)
    ps = storage.power_samples[surf.index]
  end
  local st = defines.entity_status
  local networks = {}
  local total_sum, total_n = 0, 0
  for _, nid in ipairs(ps.nets) do
    local sum, n, low = 0, 0, 0
    for _, e in ipairs(ps.per_net[nid]) do
      if e.valid then
        local s = e.status
        if s == st.working then
          sum = sum + 1; n = n + 1
        elseif s == st.low_power then
          local buf = e.electric_buffer_size
          local r = (buf and buf > 0) and math.min(1, e.energy / buf) or 0.5
          sum = sum + r; n = n + 1; low = low + 1
        elseif s == st.no_power then
          n = n + 1; low = low + 1
        end
      end
    end
    networks[#networks + 1] = { id = nid, satisfaction = n > 0 and sum / n or 1, sampled = n, low = low }
    total_sum = total_sum + sum
    total_n = total_n + n
  end
  -- 锅炉缺燃料时再加电站没用，单独报出来（只看燃煤锅炉，不算核电热交换器）
  -- 后台周期供电巡检传 skip_boilers=true，避免无谓消耗；RCON 查询复用随建/拆即时失效的缓存锅炉列表
  local boilers, unfueled, dry_at = 0, 0, nil
  if not args.skip_boilers then
    local blist = ps.boilers or {}
    for i = 1, #blist do
      local b = blist[i]
      if b.valid then
        boilers = boilers + 1
        if b.status == st.no_fuel then
          unfueled = unfueled + 1
          dry_at = dry_at or { x = b.position.x, y = b.position.y }
        end
      end
    end
  end
  return {
    surface = surf.name,
    satisfaction = total_n > 0 and total_sum / total_n or 1,
    networks = networks,
    boilers = boilers,
    boilers_no_fuel = unfueled,
    boilers_no_fuel_at = dry_at,
  }
end

--- 电力预算（瓦）：发电机组满载出力，和各电网上用电建筑满载耗电（不算常驻待机耗电）。
--- 蒸汽机受锅炉限制：指挥程序按 min(蒸汽机, 锅炉×2 台蒸汽机) 算。
local BUDGET_GEN = {
  generator = true, ["solar-panel"] = true, ["burner-generator"] = true,
  ["fusion-generator"] = true, ["lightning-attractor"] = true,
}
local BUDGET_USE = {
  ["assembling-machine"] = true, furnace = true, inserter = true, ["mining-drill"] = true, lab = true,
  pump = true, beacon = true, radar = true, ["rocket-silo"] = true, roboport = true, ["electric-turret"] = true,
  ["agricultural-tower"] = true, ["fusion-reactor"] = true,
}
local BUDGET_SCAN_TYPES_BASE = {
  "generator", "solar-panel", "burner-generator",
  "assembling-machine", "furnace", "inserter", "mining-drill", "lab",
  "pump", "beacon", "radar", "rocket-silo", "roboport", "electric-turret",
}
local BUDGET_SCAN_TYPES_SA = {
  "generator", "solar-panel", "burner-generator", "fusion-generator", "lightning-attractor",
  "assembling-machine", "furnace", "inserter", "mining-drill", "lab",
  "pump", "beacon", "radar", "rocket-silo", "roboport", "electric-turret",
  "agricultural-tower", "fusion-reactor",
}
local function proto_num(pr, getter, field, q)
  local v = safe_call1(pr, getter, q)
  if type(v) == "number" then return v end
  v = safe_get(pr, field)
  if type(v) == "number" then return v end
  return 0
end
function S.power_budget(args)
  args = args or {}
  local surf = util.surface(args.surface)
  local force = util.force()
  local gen = {}
  local use_w, n_use = 0, 0
  local by_name = {}
  local acid_steam_plants = 0
  local fusion_reactors = 0
  local lightning_collectors = 0
  local scan_types = script.active_mods["space-age"] and BUDGET_SCAN_TYPES_SA or BUDGET_SCAN_TYPES_BASE
  local ok_f, ents = pcall(surf.find_entities_filtered, { force = force, type = scan_types })
  if not ok_f or not ents then
    ents = surf.find_entities_filtered { force = force }
  end
  local gen_w_cache = {}
  local use_w_cache = {}
  for i = 1, #ents do
    local e = ents[i]
    local ty = e.type
    if ty == "fusion-reactor" then fusion_reactors = fusion_reactors + 1 end
    if ty == "lightning-attractor" then lightning_collectors = lightning_collectors + 1 end
    if ty == "assembling-machine" then
      local rec = safe_call0(e, "get_recipe")
      if rec and (rec.name == "acid-neutralisation" or rec.name == "acid-neutralization") then
        acid_steam_plants = acid_steam_plants + 1
      end
    end
    if BUDGET_GEN[ty] then
      local ename = e.name
      local q = e.quality
      local qk = ename .. "|" .. (q and q.name or "")
      local w = gen_w_cache[qk]
      if w == nil then
        w = proto_num(e.prototype, "get_max_power_output", "max_power_output", q) * 60
        gen_w_cache[qk] = w
      end
      local g = gen[ename]
      if not g then g = { n = 0, w = 0 }; gen[ename] = g end
      g.n = g.n + 1; g.w = g.w + w
    elseif BUDGET_USE[ty] and e.electric_network_id then
      local ename = e.name
      local q = e.quality
      local qk = ename .. "|" .. (q and q.name or "")
      local w = use_w_cache[qk]
      if w == nil then
        w = proto_num(e.prototype, "get_max_energy_usage", "max_energy_usage", q) * 60
        use_w_cache[qk] = w
      end
      -- 原型满载耗电不含插件：装了插件的按耗电加成换算（实测加成已截断到 ≥ -80%）
      local cb = safe_get(e, "consumption_bonus")
      local eff_w = (cb and cb ~= 0) and (w * (1 + cb)) or w
      if eff_w > 0 then
        use_w = use_w + eff_w; n_use = n_use + 1
        by_name[ename] = (by_name[ename] or 0) + eff_w
      end
    end
  end
  local boilers = surf.count_entities_filtered { name = "boiler", force = force }
  local heat_exchangers = surf.count_entities_filtered { name = "heat-exchanger", force = force }
  local reactors, reactor_w, heating_towers = 0, 0, 0
  for _, r in pairs(surf.find_entities_filtered { type = "reactor", force = force }) do
    if r.name == "heating-tower" then
      heating_towers = heating_towers + 1
    else
      reactors = reactors + 1
    end
    local base_w = proto_num(r.prototype, "get_max_energy_usage", "max_energy_usage", r.quality) * 60
    reactor_w = reactor_w + base_w * (1 + (safe_get(r, "neighbour_bonus") or 0))
  end
  local solar_mult = 1.0
  local sp = safe_call1(surf, "get_property", "solar-power")
  if type(sp) == "number" then solar_mult = sp / 100.0 end
  local sm = safe_get(surf, "solar_power_multiplier")
  if type(sm) == "number" and sm > 0 then solar_mult = solar_mult * sm end
  -- 太阳能按峰值算会虚高：指挥官按板数、蓄电池数和表面日照倍率算全天能恒定供的功率
  local accumulators = surf.count_entities_filtered { type = "accumulator", force = force }
  return { generators = gen, boilers = boilers, heat_exchangers = heat_exchangers, reactors = reactors,
    reactor_w = reactor_w, heating_towers = heating_towers, acid_steam_plants = acid_steam_plants,
    fusion_reactors = fusion_reactors, lightning_collectors = lightning_collectors,
    surface_solar_mult = util.round(solar_mult, 4),
    accumulators = accumulators, use_w = use_w, consumers = n_use,
    by_name = by_name }
end

--- 电网拓扑（只读）：每张电网的电线杆坐标、可用发电机数、缺电用电机器数。
--- 给指挥程序 判断“哪张网有机器却没电、离哪张有电源的网最近”，再拉杆接通（2026-11-27 实机：两网相隔 20 格、工厂 10 小时全黑）。
--- 蒸汽机没负载时发电量为 0，所以电源按“有蒸汽的蒸汽机 / 太阳能等”计数，不看当前发电量。
local GEN_TYPES = { "generator", "solar-panel", "burner-generator", "electric-energy-interface", "fusion-generator", "lightning-attractor" }
local USE_TYPES = { "assembling-machine", "furnace", "lab", "inserter", "mining-drill", "radar", "roboport", "beacon",
  "pump", "electric-turret", "rocket-silo", "agricultural-tower" }
function S.pole_networks(args)
  args = args or {}
  local surf = util.surface(args.surface)
  local force = util.force()
  local nets, order = {}, {}
  local function net_of(nid)
    local netrec = nets[nid]
    if not netrec then
      netrec = { id = nid, poles = {}, gen_ready = 0, gen_total = 0, starved = 0, consumers = 0 }
      nets[nid] = netrec
      order[#order + 1] = nid
    end
    return netrec
  end
  local copper_id = defines.wire_connector_id and defines.wire_connector_id.pole_copper
  for _, pole in pairs(surf.find_entities_filtered { force = force, type = "electric-pole" }) do
    local nid = pole.electric_network_id
    if nid then
      local wires = 0
      if copper_id then
        local wc = pole.get_wire_connector(copper_id, false)
        if wc then wires = wc.connection_count or 0 end
      end
      local plist = net_of(nid).poles
      plist[#plist + 1] = { util.round(pole.position.x, 1), util.round(pole.position.y, 1), wires }
    end
  end
  for _, g in pairs(surf.find_entities_filtered { force = force, type = GEN_TYPES }) do
    local nid = g.electric_network_id
    if nid then
      local gnet = net_of(nid)
      gnet.gen_total = gnet.gen_total + 1
      local ready = true
      if g.type == "generator" then
        local ok, fl = pcall(function() return g.get_fluid(1) end)
        ready = ok and fl ~= nil and (fl.amount or 0) > 0
      end
      if ready then gnet.gen_ready = gnet.gen_ready + 1 end
    end
  end
  local st = defines.entity_status
  for _, e in pairs(surf.find_entities_filtered { force = force, type = USE_TYPES }) do
    local nid = e.electric_network_id
    if nid then
      local unet = net_of(nid)
      unet.consumers = unet.consumers + 1
      local est = e.status
      if est == st.no_power or est == st.low_power then unet.starved = unet.starved + 1 end
    end
  end
  local out = {}
  for _, nid in ipairs(order) do out[#out + 1] = nets[nid] end
  return { networks = out }
end

--- 最近十分钟里最高的一分钟负荷（瓦），只算要靠雷电和蓄电池供的部分：
--- 蓄电池充电不算，太阳能等别的发电机供的扣掉。停电的时段读数偏低，所以取最高的一分钟。
local FLOW_SAMPLES, FLOW_WINDOW = 300, 30
local function lightning_load(stats)
  local precision = defines.flow_precision_index.ten_minutes
  local load = {}
  for i = 1, FLOW_SAMPLES do load[i] = 0 end
  local function add(counts, category, sign, skip)
    for name, _ in pairs(counts) do
      local pr = prototypes.entity[name]
      if not (pr and skip[pr.type]) then
        local req = { name = name, category = category, precision_index = precision }
        for i = 1, FLOW_SAMPLES do
          req.sample_index = i
          load[i] = load[i] + sign * stats.get_flow_count(req)
        end
      end
    end
  end
  add(stats.input_counts, "input", 1, { accumulator = true })
  add(stats.output_counts, "output", -1, { accumulator = true, ["lightning-attractor"] = true })
  local sum, peak = 0, 0
  for i = 1, FLOW_SAMPLES do
    sum = sum + load[i] - (load[i - FLOW_WINDOW] or 0)
    if i >= FLOW_WINDOW and sum > peak then peak = sum end
  end
  return peak / FLOW_WINDOW * 60
end

--- 发电/用电功率（瓦）：取每个电网一根电线杆的统计，五秒精度的最近一个样本。
--- storage = 电网编号：另给这张电网的蓄电池总容量（焦）和雷电负荷（瓦）。
function S.power_flow(args)
  args = args or {}
  local surf = util.surface(args.surface)
  local force = util.force()
  local seen = {}
  local out = {}
  for _, pole in pairs(surf.find_entities_filtered { force = force, type = "electric-pole" }) do
    local nid = pole.electric_network_id
    if nid and not seen[nid] then
      seen[nid] = true
      local stats = pole.electric_network_statistics
      local prod, cons = 0, 0
      local precision = defines.flow_precision_index.five_seconds
      for name, _ in pairs(stats.output_counts) do
        prod = prod + util.flow_count(stats, name, "output", precision)
      end
      for name, _ in pairs(stats.input_counts) do
        cons = cons + util.flow_count(stats, name, "input", precision)
      end
      -- get_flow_count 对电网返回每 tick 焦耳的平均值，乘 60 得瓦
      local row = { id = nid, production_w = prod * 60, consumption_w = cons * 60 }
      if nid == args.storage then
        local joules = 0
        for _, acc in pairs(surf.find_entities_filtered { force = force, type = "accumulator" }) do
          if acc.electric_network_id == nid then joules = joules + (acc.electric_buffer_size or 0) end
        end
        row.storage_j = joules
        row.lightning_load_w = lightning_load(stats)
      end
      out[#out + 1] = row
    end
  end
  local res = { networks = out }
  -- at = {x, y}：那根杆子在哪张电网上、这张网有没有发过电（有发电机接着；刚建、没接电站的总线电网是 false）
  if args.at then
    local p = surf.find_entities_filtered { position = util.pos(args.at), radius = 1.5, force = force,
      type = "electric-pole", limit = 1 }[1]
    if p then
      local produced = false
      for _, n in pairs(p.electric_network_statistics.output_counts) do
        if n and n > 0 then produced = true; break end
      end
      res.at = { id = p.electric_network_id, produced = produced }
    else
      res.at = { missing = true }
    end
  end
  return res
end

---------------------------------------------------------------------------
-- 产量统计：每分钟产出/消耗
---------------------------------------------------------------------------

function S.production(args)
  local surf = util.surface(args.surface)
  local force = util.force()
  local stats = force.get_item_production_statistics(surf)
  local fstats = nil
  pcall(function() fstats = force.get_fluid_production_statistics(surf) end)
  local precision = defines.flow_precision_index[args.precision or "one_minute"] or defines.flow_precision_index.one_minute
  local counts = args.count == true
  local out = {}
  for _, name in ipairs(args.items or {}) do
    local st = stats
    if prototypes.fluid[name] and fstats then st = fstats end
    local made = util.flow_count(st, name, "input", precision, counts)
    local used = util.flow_count(st, name, "output", precision, counts)
    out[name] = {
      made = counts and made or util.round(made, 1),
      used = counts and used or util.round(used, 1),
    }
  end
  return out
end

---------------------------------------------------------------------------
-- 总线饱和度：指挥程序给出每条轨道的若干采样位置
---------------------------------------------------------------------------

function S.belt_saturation(args)
  local surf = util.surface(args.surface)
  local out = {}
  for _, lane in ipairs(args.lanes or {}) do
    local items, cap, found = 0, 0, 0
    local by_item = {}
    for _, p in ipairs(lane.positions or {}) do
      local pos = util.pos(p)
      local e = surf.find_entities_filtered { position = pos, type = { "transport-belt", "underground-belt", "splitter" }, limit = 1 }[1]
      if e then
        found = found + 1
        for li = 1, 2 do
          local line = e.get_transport_line(li)
          local c = util.contents_to_map(line.get_contents())
          for name, n in pairs(c) do
            items = items + n
            by_item[name] = (by_item[name] or 0) + n
          end
          cap = cap + math.max(1, line.line_length) * 4
        end
      end
    end
    out[#out + 1] = {
      id = lane.id,
      sampled = found,
      saturation = cap > 0 and util.round(items / cap, 2) or 0,
      items = util.top_n(by_item, 3),
    }
  end
  return out
end

---------------------------------------------------------------------------
-- 科研
---------------------------------------------------------------------------

function S.research()
  local force = util.force()
  local cur = force.current_research
  local queue = {}
  for _, t in pairs(force.research_queue or {}) do queue[#queue + 1] = t.name end
  local researched = 0
  local available = {}
  local available_triggers = {}
  for name, t in pairs(force.technologies) do
    if t.researched then
      researched = researched + 1
    elseif t.enabled then
      local ready = true
      for _, pre in pairs(t.prerequisites) do
        if not pre.researched then ready = false; break end
      end
      if ready then
        local target = util.try_get(t.prototype, "research_trigger") and available_triggers or available
        target[#target + 1] = name
      end
    end
  end
  table.sort(available)
  table.sort(available_triggers)
  return {
    current = cur and cur.name or nil,
    progress = cur and util.round(force.research_progress, 3) or nil,
    queue = queue,
    researched = researched,
    available = available,
    available_triggers = available_triggers,
  }
end

local RESEARCH_SUPPLY_LAB_LIMIT = 256

--- 科研科技包的即时库存、近期供给和实验室缺料。
function S.research_supply(args)
  local surf, force = util.surface(args.surface), util.force()
  local tech = force.current_research
  local out = { surface = surf.name, packs = {}, labs = 0, compatible_labs = 0,
    unpowered_labs = 0, missing_pack_labs = 0, lab_positions = {} }
  if not tech then return out end
  out.research = tech.name
  out.progress = force.research_progress
  local unit_count = safe_get(tech, "research_unit_count")
  out.unit_count = type(unit_count) == "number" and unit_count or 0
  local names = {}
  for _, pack in ipairs(tech.research_unit_ingredients) do
    names[#names+1] = pack.name
    out.packs[pack.name] = { amount = pack.amount, missing_labs = 0, need_per_s = 0 }
  end
  local production = S.production({ surface = surf.name, items = names, precision = "one_minute" })
  -- Long-window exact counts for the measured scrap -> electromagnetic pack ratio
  -- (avoids one-decimal per-minute rounding; other S.production callers still get rounded averages).
  out.production = S.production({ surface = surf.name, items = { "scrap", "electromagnetic-science-pack" }, precision = "fifty_hours", count = true })
  local status = defines.entity_status
  local input_types = {}
  for _, lab in pairs(surf.find_entities_filtered { type = "lab", force = force }) do
    out.labs = out.labs + 1
    local accepted = input_types[lab.name]
    if not accepted then
      accepted = {}
      for _, item in ipairs(lab.prototype.lab_inputs or {}) do accepted[item] = true end
      input_types[lab.name] = accepted
    end
    local compatible = true
    for _, name in ipairs(names) do
      if not accepted[name] then compatible = false; break end
    end
    local powered = lab.status ~= status.no_power
    local active = lab.active == true
    local units = 0
    local missing_names = {}
    if compatible then
      out.compatible_labs = out.compatible_labs + 1
      if not powered then
        out.unpowered_labs = out.unpowered_labs + 1
      elseif active then
        local inventory = lab.get_inventory(defines.inventory.lab_input)
        local speed = lab.prototype.get_researching_speed(lab.quality)
          * (1 + force.laboratory_speed_modifier) * (1 + lab.speed_bonus)
        units = tech.research_unit_energy > 0 and speed * 60 / tech.research_unit_energy or 0
        local missing = false
        for _, name in ipairs(names) do
          local row = out.packs[name]
          row.need_per_s = row.need_per_s + units * row.amount
          if inventory and inventory.get_item_count(name) < row.amount then
            row.missing_labs = row.missing_labs + 1
            missing = true
            missing_names[#missing_names + 1] = name
          end
        end
        if missing then out.missing_pack_labs = out.missing_pack_labs + 1 end
      end
    end
    if #out.lab_positions < RESEARCH_SUPPLY_LAB_LIMIT then
      out.lab_positions[#out.lab_positions + 1] = {
        x = math.floor(lab.position.x),
        y = math.floor(lab.position.y),
        compatible = compatible,
        powered = powered,
        active = active,
        units = units,
        missing = missing_names,
      }
    end
  end
  table.sort(names)
  for _, name in ipairs(names) do
    local row, flow = out.packs[name], production[name]
    row.made_per_s = util.round(flow.made / 60, 3)
    row.used_per_s = util.round(flow.used / 60, 3)
    row.need_per_s = util.round(row.need_per_s, 3)
    row.shortfall_per_s = util.round(math.max(0, row.need_per_s - row.made_per_s), 3)
    local prior = out.bottleneck and out.packs[out.bottleneck]
    if row.missing_labs > 0 and (not prior or row.missing_labs > prior.missing_labs
      or (row.missing_labs == prior.missing_labs and row.shortfall_per_s > prior.shortfall_per_s)) then
      out.bottleneck = name
    end
  end
  return out
end

---------------------------------------------------------------------------
-- 原型导出（供指挥程序的求解器用真实数据，兼容 MachineSpeedMultiplier 等改速度的 Mod）
---------------------------------------------------------------------------

local function surface_conds_list(proto)
  local sc = safe_get(proto, "surface_conditions")
  if type(sc) ~= "table" or #sc == 0 then return nil end
  local out = {}
  for _, c in ipairs(sc) do
    out[#out + 1] = { property = c.property, min = c.min, max = c.max }
  end
  return out
end

local function machine_sa_fields(p, rec)
  local er = safe_get(p, "effect_receiver")
  if type(er) == "table" and type(er.base_effect) == "table" and er.base_effect.productivity and er.base_effect.productivity ~= 0 then
    rec.bp = er.base_effect.productivity
  end
  local sc = surface_conds_list(p)
  if sc then rec.sc = sc end
  local he = safe_get(p, "heating_energy")
  if type(he) == "number" and he > 0 then rec.heat_w = he end
  local bp = safe_get(p, "burner_prototype")
  if bp then
    rec.energy = "burner"
    local fcats = {}
    for fc, _ in pairs(safe_get(bp, "fuel_categories") or {}) do fcats[#fcats + 1] = fc end
    table.sort(fcats)
    if #fcats > 0 then rec.fuel_cats = fcats end
  elseif safe_get(p, "electric_energy_source_prototype") then
    rec.energy = "electric"
  end
  return rec
end

local function recipe_cats_fast(r)
  local cats = safe_get(r, "categories")
  if cats then return cats end
  local c = safe_get(r, "category")
  if c then return { c } end
  return { "crafting" }
end

local function export_recipes(force, names)
  local out = {}
  local frecs = force.recipes
  local function one(r)
    local ing, prod, cat = {}, {}, nil
    for _, i in ipairs(r.ingredients) do ing[#ing + 1] = { i.type, i.name, i.amount } end
    for _, p in ipairs(r.products) do
      local amount = p.amount
      if amount == nil then amount = ((p.amount_min or 0) + (p.amount_max or 0)) / 2 end
      -- 2.1.24 实测：uranium-processing 等互斥概率配方用 shared_probability {min, max}，p.probability 为 nil
      local prob = p.probability
      if prob == nil then
        prob = p.independent_probability or 1
        if p.shared_probability then
          prob = prob * ((p.shared_probability.max or 1) - (p.shared_probability.min or 0))
        end
      end
      amount = amount * prob + (p.extra_count_fraction or 0)
      prod[#prod + 1] = { p.type, p.name, amount }
      local ig = p.ignored_by_productivity
      if type(ig) == "number" and ig > 0 then
        cat = cat or {}
        cat[p.name] = (cat[p.name] or 0) + ig
      end
    end
    local fr = frecs[r.name]
    local ae = safe_get(r, "allowed_effects")
    local mp = safe_get(r, "maximum_productivity")
    local pb = fr and safe_get(fr, "productivity_bonus") or nil
    out[r.name] = {
      t = r.energy,
      i = ing,
      p = prod,
      c = recipe_cats_fast(r),
      e = fr and fr.enabled or false,
      np = (ae and ae.productivity == false) or nil,
      sc = surface_conds_list(r),
      cat = cat,
      max_prod = (type(mp) == "number" and mp < 1000) and mp or nil,
      pb = (type(pb) == "number" and pb ~= 0) and pb or nil,
    }
  end
  if names then
    for _, n in ipairs(names) do
      local r = prototypes.recipe[n]
      if r then one(r) end
    end
  else
    for _, r in pairs(prototypes.recipe) do
      if not r.hidden and not r.parameter then one(r) end
    end
  end
  return out
end

local function proto_size(p)
  return { p.tile_width, p.tile_height }
end

--- 插件槽数和允许的效果（品质不管）
local function module_info(p, out)
  local n = safe_get(p, "module_inventory_size")
  out.slots = n or 0
  local ae = safe_get(p, "allowed_effects")
  if ae then
    local list = {}
    for _, k in ipairs({ "speed", "productivity", "consumption", "pollution" }) do
      if ae[k] then list[#list + 1] = k end
    end
    out.allowed = list
  end
  return out
end

local function export_modules(force)
  local out = {}
  local frecs = force.recipes
  for name, it in pairs(prototypes.item) do
    if it.type == "module" and not it.hidden then
      local fr = frecs[name]
      local eff = {}
      for k, v in pairs(it.module_effects or {}) do eff[k] = v end
      out[name] = { cat = it.category, tier = it.tier, eff = eff, e = fr and fr.enabled or false }
    end
  end
  return out
end

local function export_machines()
  local out = {}
  for _, p in pairs(prototypes.get_entity_filtered { { filter = "crafting-machine" } }) do
    if not p.hidden then
      local cats = {}
      for c, _ in pairs(p.crafting_categories or {}) do cats[#cats + 1] = c end
      table.sort(cats)
      local rec = module_info(p, { type = p.type, speed = util.crafting_speed(p), cats = cats, size = proto_size(p), w = p.energy_usage and p.energy_usage * 60 or 0 })
      if p.type == "rocket-silo" and p.rocket_parts_required then rec.rpr = p.rocket_parts_required end
      machine_sa_fields(p, rec)
      out[p.name] = rec
    end
  end
  for _, p in pairs(prototypes.get_entity_filtered { { filter = "type", type = "mining-drill" } }) do
    if not p.hidden then
      local cats = {}
      for c, _ in pairs(p.resource_categories or {}) do cats[#cats + 1] = c end
      table.sort(cats)
      local rec = module_info(p, {
        type = p.type, speed = p.mining_speed, cats = cats, res_cats = cats,
        size = proto_size(p), radius = p.get_mining_drill_radius(),
        w = p.energy_usage and p.energy_usage * 60 or 0,
      })
      local dr = safe_get(p, "resource_drain_rate_percent")
      if type(dr) == "number" then rec.drain = dr / 100.0 end
      machine_sa_fields(p, rec)
      out[p.name] = rec
    end
  end
  for _, p in pairs(prototypes.get_entity_filtered { { filter = "type", type = "lab" } }) do
    if not p.hidden then
      local rec = module_info(p, {
        type = p.type, speed = p.get_researching_speed(), size = proto_size(p),
        w = p.energy_usage and p.energy_usage * 60 or 0,
      })
      local dr = safe_get(p, "science_pack_drain_rate_percent")
      if type(dr) == "number" then rec.drain = dr / 100.0 end
      local li = safe_get(p, "lab_inputs")
      if type(li) == "table" and #li > 0 then rec.lab_inputs = li end
      machine_sa_fields(p, rec)
      out[p.name] = rec
    end
  end
  local oka, ags = pcall(prototypes.get_entity_filtered, { { filter = "type", type = "agricultural-tower" } })
  if oka and ags then
    for _, p in pairs(ags) do
      if not p.hidden then
        local rec = {
          type = p.type, speed = 1, size = proto_size(p),
          w = p.energy_usage and p.energy_usage * 60 or 0,
          radius = safe_get(p, "agricultural_tower_radius"),
        }
        machine_sa_fields(p, rec)
        out[p.name] = rec
      end
    end
  end
  return out
end

local function export_logistics()
  local belts, ugs, inserters, poles = {}, {}, {}, {}
  for _, p in pairs(prototypes.get_entity_filtered { { filter = "type", type = "transport-belt" } }) do
    if not p.hidden then belts[p.name] = { speed = p.belt_speed, items_per_s = util.round(p.belt_speed * 480, 2) } end
  end
  for _, p in pairs(prototypes.get_entity_filtered { { filter = "type", type = "underground-belt" } }) do
    if not p.hidden then ugs[p.name] = { max = p.max_underground_distance } end
  end
  for _, p in pairs(prototypes.get_entity_filtered { { filter = "type", type = "inserter" } }) do
    if not p.hidden then
      local rec = {
        rot = p.get_inserter_rotation_speed(),
        ext = safe_get(p, "inserter_extension_speed"),
        electric = safe_get(p, "electric_energy_source_prototype") ~= nil,
      }
      local sb = safe_get(p, "belt_stack_size_bonus")
      if type(sb) == "number" and sb > 0 then rec.stack_bonus = sb end
      local fc = safe_get(p, "filter_count")
      if type(fc) == "number" and fc > 0 then rec.filters = fc end
      local he = safe_get(p, "heating_energy")
      if type(he) == "number" and he > 0 then rec.heat_w = he end
      inserters[p.name] = rec
    end
  end
  for _, p in pairs(prototypes.get_entity_filtered { { filter = "type", type = "electric-pole" } }) do
    if not p.hidden then poles[p.name] = { supply = p.get_supply_area_distance(), wire = p.get_max_wire_distance(), size = proto_size(p) } end
  end
  return { belts = belts, undergrounds = ugs, inserters = inserters, poles = poles }
end

local function export_sa_entities()
  local out = {}
  local types = {
    "ammo-turret", "electric-turret", "fluid-turret", "artillery-turret",
    "lightning-attractor", "fusion-reactor", "fusion-generator", "reactor",
    "agricultural-tower", "rail-ramp", "rail-support",
  }
  for _, ty in ipairs(types) do
    local ok, list = pcall(prototypes.get_entity_filtered, { { filter = "type", type = ty } })
    if ok and list then
      for _, p in pairs(list) do
        if not p.hidden then
          local rec = {
            type = p.type,
            size = proto_size(p),
            electric = safe_get(p, "electric_energy_source_prototype") ~= nil,
            sc = surface_conds_list(p),
          }
          local w = safe_get(p, "energy_usage")
          if type(w) == "number" and w > 0 then rec.w = w * 60 end
          local he = safe_get(p, "heating_energy")
          if type(he) == "number" and he > 0 then rec.heat_w = he end
          local ap = safe_get(p, "attack_parameters")
          if type(ap) == "table" then
            rec.range = ap.range
            rec.min_range = ap.min_range
            if type(ap.ammo_categories) == "table" then
              local ac = {}
              for _, c in pairs(ap.ammo_categories) do
                local cn = (type(c) == "string" and c)
                  or ((type(c) == "table" or type(c) == "userdata") and safe_get(c, "name"))
                  or nil
                if type(cn) == "string" then ac[#ac + 1] = cn end
              end
              table.sort(ac)
              if #ac > 0 then rec.ammo_cats = ac end
            end
          end
          local lrange = safe_call0(p, "get_attraction_range_elongation")
          if not (type(lrange) == "number" and lrange > 0) then
            lrange = safe_get(p, "lightning_protection_range")
          end
          if not (type(lrange) == "number" and lrange > 0) then
            lrange = safe_get(p, "range_elongation")
          end
          if type(lrange) == "number" and lrange > 0 then rec.range = lrange end
          out[p.name] = rec
        end
      end
    end
  end
  return out
end

local function surface_snapshot(surf)
  local props = {}
  local planet_name = nil
  local planet = safe_get(surf, "planet")
  if planet and planet.prototype then
    planet_name = planet.name
    local sp = safe_get(planet.prototype, "surface_properties")
    if type(sp) == "table" then
      for k, v in pairs(sp) do props[k] = v end
    end
  end
  for _, k in ipairs({ "gravity", "pressure", "magnetic-field", "solar-power" }) do
    if props[k] == nil then
      local v = safe_call1(surf, "get_property", k)
      if type(v) == "number" then props[k] = v end
    end
  end
  local pol_obj = safe_get(surf, "pollutant_type")
  local pol = pol_obj and safe_get(pol_obj, "name") or nil
  local dt = safe_get(surf, "ticks_per_day")
  return {
    name = surf.name,
    planet = planet_name,
    gravity = props["gravity"] or 10,
    pressure = props["pressure"] or 1000,
    magnetic_field = props["magnetic-field"] or 90,
    solar_power = props["solar-power"] or 100,
    pollutant = pol,
    daytime_ticks = dt,
    properties = props,
  }
end

local function export_surfaces()
  local out = {}
  for _, surf in pairs(game.surfaces) do
    out[surf.name] = surface_snapshot(surf)
  end
  return out
end

function S.list_surfaces()
  local out = {}
  for _, surf in pairs(game.surfaces) do
    local rec = surface_snapshot(surf)
    rec.index = surf.index
    rec.is_platform = surf.platform ~= nil
    out[#out + 1] = rec
  end
  table.sort(out, function(a, b) return a.index < b.index end)
  return { surfaces = out }
end

local function export_items()
  local out = {}
  for name, it in pairs(prototypes.item) do
    if not it.hidden then
      local st = safe_call0(it, "get_spoil_ticks")
      if type(st) ~= "number" then st = safe_get(it, "spoil_ticks") end
      local sr = safe_get(it, "spoil_result")
      local fv = safe_get(it, "fuel_value")
      local fc = safe_get(it, "fuel_category")
      local wt = safe_get(it, "weight")
      if (type(st) == "number" and st > 0) or (type(fv) == "number" and fv > 0) or (type(wt) == "number" and wt > 0) then
        out[name] = {
          spoil_ticks = (type(st) == "number" and st > 0) and st or 0,
          spoil_result = (sr and sr.name) or nil,
          fuel_category = fc,
          fuel_value_j = (type(fv) == "number" and fv > 0) and fv or 0,
          rocket_lift_weight = (type(wt) == "number" and wt > 0) and wt or nil,
          stack_size = it.stack_size,
        }
      end
    end
  end
  return out
end

local function export_tiles()
  local fill_by_tile = {}
  for _, it in pairs(prototypes.item) do
    local pr = safe_get(it, "place_as_tile_result")
    if pr and type(pr.tile_condition) == "table" then
      for _, tc in pairs(pr.tile_condition) do
        local tname = (type(tc) == "string") and tc or ((type(tc) == "table" or type(tc) == "userdata") and tc.name) or nil
        if tname then
          if fill_by_tile[tname] == nil or it.name == "landfill" or it.name == "ice-platform" then
            fill_by_tile[tname] = it.name
          end
        end
      end
    end
  end
  local out = {}
  for name, tl in pairs(prototypes.tile) do
    if not tl.hidden then
      local layers = tile_layers(tl)
      local llist = {}
      for lk, _ in pairs(layers) do llist[#llist + 1] = lk end
      table.sort(llist)
      local fl = tile_fluid_name(tl)
      local fill = fill_by_tile[name]
      local overlay = layers.meltable and "concrete" or nil
      if fl == "ammoniacal-solution" or name == "ammoniacal-ocean" or name == "ammoniacal-ocean-2" or name == "brash-ice" then
        overlay = "concrete"
      end
      if fl or fill or layers["meltable"] or layers["water_tile"] or layers["lava_tile"] then
        out[name] = {
          fluid = fl,
          collision_layers = llist,
          fill_item = fill,
          overlay_item = overlay,
          supports_rail_support = tile_supports_rail_support(name, layers, fl),
        }
      end
    end
  end
  return out
end

local function export_resources()
  local out = {}
  for _, p in pairs(prototypes.get_entity_filtered { { filter = "type", type = "resource" } }) do
    local mp = p.mineable_properties
    local prods = {}
    for _, pr in ipairs(mp.products or {}) do prods[#prods + 1] = { pr.type, pr.name, pr.amount or 1 } end
    out[p.name] = { time = mp.mining_time, category = p.resource_category, products = prods, fluid = mp.required_fluid,
      fluid_amount = mp.fluid_amount, infinite = p.infinite_resource }
  end
  return out
end

-- 科技树：是否已研究、前置、解锁的配方、研究成本（每单位科技包与秒数）、触发式科技的触发类型
local function export_technologies(force, names, include_disabled)
  local out = {}
  local function one(t)
    local proto = t.prototype
    local pre = {}
    for n, _ in pairs(t.prerequisites) do pre[#pre + 1] = n end
    table.sort(pre)
    local unlocks = {}
    for _, eff in ipairs(proto.effects or {}) do
      if eff.type == "unlock-recipe" and eff.recipe then unlocks[#unlocks + 1] = eff.recipe end
    end
    local ing = {}
    for _, i in ipairs(t.research_unit_ingredients or {}) do ing[#ing + 1] = { i.name, i.amount } end
    local trig = safe_get(proto, "research_trigger")
    local trig_item = trig and trig.item
    local trig_item_name = (type(trig_item) == "table") and trig_item.name or (type(trig_item) == "string" and trig_item or nil)
    local count = 0
    if #ing > 0 then
      local c = safe_get(t, "research_unit_count")
      count = type(c) == "number" and c or 0
    end
    local rec = {
      r = t.researched,
      p = pre,
      u = unlocks,
      n = count,
      i = ing,
      s = util.round((t.research_unit_energy or 0) / 60, 3),
      tr = trig and trig.type or nil,
      ti = trig_item_name,
      tc = trig and trig.count or nil,
      lv = t.level,
    }
    if include_disabled then rec.en = t.enabled end
    out[t.name] = rec
  end
  if names then
    for _, n in ipairs(names) do
      local t = force.technologies[n]
      if t then one(t) end
    end
  else
    for _, t in pairs(force.technologies) do
      if include_disabled or t.enabled then one(t) end
    end
  end
  return out
end

local function proto_signature()
  local parts = { "v1" }
  for _, name in ipairs(util.sorted_keys(script.active_mods)) do
    parts[#parts + 1] = name .. "=" .. tostring(script.active_mods[name])
  end
  if settings and settings.startup then
    pcall(function()
      local skeys = {}
      for k, _ in pairs(settings.startup) do skeys[#skeys + 1] = k end
      table.sort(skeys)
      parts[#parts + 1] = "|s"
      for i = 1, #skeys do
        local k = skeys[i]
        local s = settings.startup[k]
        parts[#parts + 1] = k .. "=" .. tostring(s and s.value)
      end
    end)
  end
  return table.concat(parts, ";")
end

local function export_recipe_state(force)
  local enabled = {}
  local pb = {}
  local frecs = force.recipes
  for name, r in pairs(prototypes.recipe) do
    if not r.hidden and not r.parameter then
      local fr = frecs[name]
      if fr then
        if fr.enabled then enabled[#enabled + 1] = name end
        local b = safe_get(fr, "productivity_bonus")
        if type(b) == "number" and b ~= 0 then pb[name] = b end
      end
    end
  end
  return enabled, pb
end

local function export_tech_state(force)
  local out = {}
  for name, t in pairs(force.technologies) do
    if t.enabled then
      local ing = t.research_unit_ingredients
      local count = 0
      if ing and #ing > 0 then
        local c = safe_get(t, "research_unit_count")
        if type(c) == "number" then count = c end
      end
      out[name] = { t.researched, t.level, count }
    end
  end
  return out
end

function S.export_prototypes(args)
  local force = util.force()
  local kind = args.kind or "recipes"
  if kind == "sync" then
    local sig = proto_signature()
    if args.have_sig == sig then
      local recipe_enabled, recipe_pb = export_recipe_state(force)
      return {
        sig = sig,
        cached = true,
        surfaces = export_surfaces(),
        recipe_enabled = recipe_enabled,
        recipe_pb = recipe_pb,
        tech_state = export_tech_state(force),
      }
    end
    return {
      sig = sig,
      cached = false,
      recipes = export_recipes(force),
      technologies = export_technologies(force, nil, true),
      machines = export_machines(),
      logistics = export_logistics(),
      modules = export_modules(force),
      resources = export_resources(),
      sa_entities = export_sa_entities(),
      surfaces = export_surfaces(),
      items = export_items(),
      tiles = export_tiles(),
    }
  end
  if kind == "recipes" then return export_recipes(force, args.names) end
  if kind == "technologies" then return export_technologies(force, args.names) end
  if kind == "machines" then return export_machines() end
  if kind == "logistics" then return export_logistics() end
  if kind == "resources" then return export_resources() end
  if kind == "modules" then return export_modules(force) end
  if kind == "sa_entities" then return export_sa_entities() end
  if kind == "surfaces" then return export_surfaces() end
  if kind == "items" then return export_items() end
  if kind == "tiles" then return export_tiles() end
  if kind == "bonuses" then
    return {
      mining_productivity = force.mining_drill_productivity_bonus,
      laboratory_speed = force.laboratory_speed_modifier,
      inserter_stack = force.inserter_stack_size_bonus,
      manual_mining = force.manual_mining_speed_modifier,
    }
  end
  error("未知的原型类别 " .. tostring(kind))
end

---------------------------------------------------------------------------
-- 存量工厂感知 1：现有产能审计
---------------------------------------------------------------------------

local AUDIT_TYPES = { "assembling-machine", "furnace", "mining-drill", "rocket-silo" }

---------------------------------------------------------------------------
-- 插件补装目标：AI 登记过、有插件槽的机器，带当前插件和状态（指挥程序多次采样判断缺料/堵料）
---------------------------------------------------------------------------

local MODULE_TARGET_TYPES = { "assembling-machine", "furnace", "mining-drill", "lab" }

local function ai_built(e)
  local un = e.unit_number
  return un and storage.ai_built and storage.ai_built[un] ~= nil
end

--- 解析熔炉 previous_recipe（Factorio 2.0/2.1 中 pr.name 为 LuaRecipePrototype userdata，不可直接索引 prototypes.recipe）
local function resolve_recipe_proto(pr)
  if not pr then return nil end
  local rn = (type(pr) == "table") and pr.name or pr
  if type(rn) == "userdata" then return rn end
  if type(rn) == "string" then return prototypes.recipe[rn] end
  if type(rn) == "table" and type(rn.name) == "string" then return prototypes.recipe[rn.name] or rn end
  return nil
end

--- Compact crafting-machine snapshot for locked byproduct repair:
--- recipe, entity status, item output contents and fluid contents of every
--- assembling-machine/furnace in the area (read-only, bounded to the district).
function S.byproduct_scan(args)
  args = args or {}
  local surf = util.surface(args.surface)
  local force = util.force()
  local filter = { force = force, type = { "assembling-machine", "furnace" } }
  if args.area then
    filter.area = util.area(args.area)
  elseif args.center and args.radius then
    filter.area = util.area_around(util.pos(args.center), clamp_radius(args.radius, 128))
  end
  local names = {}
  for k, v in pairs(defines.entity_status) do names[v] = k end
  local out = {}
  for _, e in pairs(surf.find_entities_filtered(filter)) do
    local r = e.get_recipe()
    if not r and e.type == "furnace" and e.previous_recipe then
      r = resolve_recipe_proto(e.previous_recipe)
    end
    if r then
      local output = {}
      local oko, oinv = pcall(function() return e.get_inventory(defines.inventory.crafter_output) end)
      if oko and oinv then output = util.contents_to_map(oinv.get_contents()) end
      local fluids = {}
      local okf, fc = pcall(function() return e.get_fluid_contents() end)
      if okf and type(fc) == "table" then
        for name, n in pairs(fc) do fluids[name] = n end
      end
      out[#out + 1] = {
        name = e.name,
        type = e.type,
        x = util.round(e.position.x, 1),
        y = util.round(e.position.y, 1),
        recipe = r.name,
        status = names[e.status] or tostring(e.status),
        output = output,
        fluids = fluids,
      }
    end
  end
  return { machines = out, tick = game.tick }
end

--- Live probe for existing lab-chain spoilage drains and their electrical network.
--- module_area: box containing the recorded module; probe_area: expanded search box.
--- Returns live poles with their electric_network_id, live consumers' networks,
--- inserters with status/network/held stack, and heating-towers with fuel/status.
function S.spoilage_drain_probe(args)
  args = args or {}
  local surf = util.surface(args.surface)
  local force = util.force()
  local marea = util.area(args.module_area or args.probe_area)
  local parea = util.area(args.probe_area or args.module_area)
  local status_names = {}
  for k, v in pairs(defines.entity_status) do status_names[v] = k end
  local out = { tick = game.tick, module_networks = {}, poles = {}, inserters = {}, towers = {} }
  for _, e in pairs(surf.find_entities_filtered { area = marea, force = force }) do
    local nid = e.electric_network_id
    if nid and (e.type == "inserter" or e.type == "lab" or e.type == "assembling-machine"
      or e.type == "furnace" or e.type == "mining-drill" or e.type == "roboport") then
      local key = tostring(nid)
      out.module_networks[key] = (out.module_networks[key] or 0) + 1
    end
  end
  for _, e in pairs(surf.find_entities_filtered { area = parea, force = force, type = "electric-pole" }) do
    out.poles[#out.poles + 1] = {
      name = e.name, x = util.round(e.position.x, 1), y = util.round(e.position.y, 1),
      network = e.electric_network_id,
    }
  end
  for _, e in pairs(surf.find_entities_filtered { area = parea, force = force, type = "inserter" }) do
    out.inserters[#out.inserters + 1] = {
      name = e.name, x = util.round(e.position.x, 1), y = util.round(e.position.y, 1),
      status = status_names[e.status] or tostring(e.status),
      network = e.electric_network_id,
    }
  end
  for _, e in pairs(surf.find_entities_filtered { area = parea, force = force, name = "heating-tower" }) do
    local temp = nil
    local okt, tt = pcall(function() return e.temperature end)
    if okt and type(tt) == "number" then temp = util.round(tt, 1) end
    local fuel = {}
    local oki, inv = pcall(function() return e.get_fuel_inventory() end)
    if oki and inv then fuel = util.contents_to_map(inv.get_contents()) end
    local burning = false
    local okb, b = pcall(function() return e.burning end)
    if okb and b then burning = true end
    out.towers[#out.towers + 1] = {
      name = e.name, x = util.round(e.position.x, 1), y = util.round(e.position.y, 1),
      status = status_names[e.status] or tostring(e.status), temp = temp, fuel = fuel, burning = burning,
    }
  end
  return out
end

function S.module_targets(args)
  args = args or {}
  local surf = util.surface(args.surface)
  local force = util.force()
  local st = defines.entity_status
  local function status_name(s)
    if s == st.working or s == st.normal then return "working" end
    if s == st.no_ingredients or s == st.item_ingredient_shortage or s == st.fluid_ingredient_shortage
      or s == st.missing_science_packs then
      return "starved"
    end
    if s == st.full_output or s == st.not_enough_space_in_output or s == st.waiting_for_space_in_destination then return "blocked" end
    if s == st.low_power or s == st.no_power then return "power" end
    if s == st.no_minable_resources then return "depleted" end
    return "other"
  end
  local out = {}
  local filter = { force = force, type = MODULE_TARGET_TYPES }
  if args.area then filter.area = util.area(args.area) end
  for _, e in pairs(surf.find_entities_filtered(filter)) do
    local inv = e.get_module_inventory()
    if inv and #inv > 0 and ai_built(e) then
      local mods = {}
      for i = 1, #inv do
        local stk = inv[i]
        mods[i] = stk.valid_for_read and stk.name or ""
      end
      local key, recipe
      if e.type == "mining-drill" then
        local t = e.mining_target
        key = "mine:" .. ((t and t.valid) and t.name or "?")
      elseif e.type == "lab" then
        key = "lab:" .. e.name
      else
        local r = e.get_recipe()
        if not r and e.type == "furnace" and e.previous_recipe then
          r = resolve_recipe_proto(e.previous_recipe)
        end
        recipe = r and r.name or nil
        key = recipe or "?"
      end
      local w = 0
      local ok, v = pcall(function() return e.prototype.get_max_energy_usage(e.quality) end)
      if ok and v then w = v * 60 end
      out[#out + 1] = { n = e.name, x = e.position.x, y = e.position.y, t = e.type, k = key, r = recipe,
                        mo = mods, s = status_name(e.status), w = w }
    end
  end
  return { targets = out, tick = game.tick, mining_productivity = force.mining_drill_productivity_bonus }
end

--- 总线车道实测余量用（server/lane_audit.py）：给几个外框（AI 产线模块），返回每个框里每种固体产物的
--- 产能（件/秒，含速度/产能加成）和按状态分的产能：w 满速干活、b 出料堵、s 缺料、o 其他（缺电、没配方等）。
--- 出料堵的那部分产能就是下游没要走的，也就是这条车道上真正还能分出去的量。
function S.machine_flow(args)
  args = args or {}
  local surf = util.surface(args.surface)
  local force = util.force()
  local st = defines.entity_status
  local function cls(s)
    if s == st.working or s == st.normal then return "w" end
    if s == st.full_output or s == st.not_enough_space_in_output then return "b" end
    if s == st.no_ingredients or s == st.item_ingredient_shortage or s == st.fluid_ingredient_shortage then return "s" end
    return "o"
  end
  local out = {}
  for i, bx in ipairs(args.boxes or {}) do
    local items = {}
    local filter = { force = force, type = { "assembling-machine", "furnace" },
                     area = { { bx[1], bx[2] }, { bx[3], bx[4] } } }
    for _, e in pairs(surf.find_entities_filtered(filter)) do
      local r = e.get_recipe()
      if not r and e.type == "furnace" and e.previous_recipe then
        r = resolve_recipe_proto(e.previous_recipe)
      end
      if r then
        local crafts = e.crafting_speed / r.energy
        local k = cls(e.status)
        for _, p in ipairs(r.products) do
          if p.type == "item" then
            local amount = p.amount or ((p.amount_min or 0) + (p.amount_max or 0)) / 2
            local v = crafts * amount * (p.probability or 1) * (1 + e.productivity_bonus)
            local it = items[p.name]
            if not it then it = { cap = 0, w = 0, b = 0, s = 0, o = 0, n = 0 }; items[p.name] = it end
            it.cap = it.cap + v
            it[k] = it[k] + v
            it.n = it.n + 1
          end
        end
      end
    end
    out[i] = items
  end
  return { boxes = out, tick = game.tick }
end

function S.audit_existing_factory(args)
  args = args or {}
  local surf = util.surface(args.surface)
  local force = util.force()
  local filter = { force = force, type = AUDIT_TYPES }
  if args.area then
    filter.area = util.area(args.area)
  elseif args.center and args.radius then
    local c = util.pos(args.center)
    local r = tonumber(args.radius) or 128
    filter.area = util.area_around(c, r)
  end
  local st = defines.entity_status
  local recipes = {}   -- recipe -> { machines, ai, human, crafts_per_s, status = {} }
  local items = {}     -- item -> { prod, cons }
  local function flow(name, key, v)
    local it = items[name]
    if not it then it = { prod = 0, cons = 0 }; items[name] = it end
    it[key] = it[key] + v
  end
  local function status_name(s)
    if s == st.working then return "working" end
    if s == st.no_ingredients or s == st.item_ingredient_shortage or s == st.fluid_ingredient_shortage then return "starved" end
    if s == st.full_output or s == st.not_enough_space_in_output then return "blocked" end
    if s == st.low_power or s == st.no_power then return "power" end
    if s == st.no_minable_resources then return "depleted" end
    return "other"
  end
  local mining_bonus = force.mining_drill_productivity_bonus
  local count = 0
  for _, e in pairs(surf.find_entities_filtered(filter)) do
    count = count + 1
    local key, crafts, prod_bonus = nil, 0, 0
    if e.type == "mining-drill" then
      local target = e.mining_target
      if target and target.valid then
        local mp = target.prototype.mineable_properties
        key = "mine:" .. target.name
        local speed = e.prototype.mining_speed * (1 + e.speed_bonus)
        crafts = speed / mp.mining_time
        prod_bonus = e.productivity_bonus + mining_bonus
        for _, pr in ipairs(mp.products or {}) do
          flow(pr.name, "prod", crafts * (pr.amount or 1) * (1 + prod_bonus))
        end
        if mp.required_fluid then flow(mp.required_fluid, "cons", crafts * (mp.fluid_amount or 0) / 10) end
      end
    else
      local r = e.get_recipe()
      if not r and e.type == "furnace" then
        r = resolve_recipe_proto(e.previous_recipe)
      end
      if r then
        key = r.name
        crafts = e.crafting_speed / r.energy
        prod_bonus = e.productivity_bonus
        for _, p in ipairs(r.products) do
          local amount = p.amount or ((p.amount_min or 0) + (p.amount_max or 0)) / 2
          flow(p.name, "prod", crafts * amount * (p.probability or 1) * (1 + prod_bonus))
        end
        for _, i in ipairs(r.ingredients) do flow(i.name, "cons", crafts * i.amount) end
      end
    end
    if key then
      local rec = recipes[key]
      if not rec then rec = { machines = 0, ai = 0, crafts_per_s = 0, status = {} }; recipes[key] = rec end
      rec.machines = rec.machines + 1
      if S.is_ai_built(e) then rec.ai = rec.ai + 1 end
      rec.crafts_per_s = rec.crafts_per_s + crafts
      local sn = status_name(e.status)
      rec.status[sn] = (rec.status[sn] or 0) + 1
    end
  end
  -- 余量表：理论产出 - 理论消耗（每秒）
  local balance = {}
  for name, it in pairs(items) do
    balance[name] = { prod = util.round(it.prod, 2), cons = util.round(it.cons, 2), net = util.round(it.prod - it.cons, 2) }
  end
  for _, rec in pairs(recipes) do rec.crafts_per_s = util.round(rec.crafts_per_s, 3) end
  return { machines = count, recipes = recipes, balance = balance }
end

---------------------------------------------------------------------------
-- 存量工厂感知 2：取料点发现（传送带、箱子、储液罐、物流网，加上人类标注的 TAP 标签）
---------------------------------------------------------------------------

function S.find_supply_points(args)
  args = args or {}
  local surf = util.surface(args.surface)
  local force = util.force()
  local center = util.pos(args.center or { 0, 0 })
  local radius = clamp_radius(args.radius, 160)
  local want = args.item
  local area = util.area_around(center, radius)
  local cell = 8
  local clusters = {} -- item|kind|cell -> cluster

  local function add(item, kind, pos, amount, cap, ai)
    if want and item ~= want then return end
    local k = item .. "|" .. kind .. "|" .. math.floor(pos.x / cell) .. ":" .. math.floor(pos.y / cell)
    local c = clusters[k]
    local d2 = util.dist2(pos, center)
    if not c then
      c = { item = item, kind = kind, n = 0, amount = 0, cap = 0, best = pos, best_d2 = d2, ai = 0 }
      clusters[k] = c
    end
    c.n = c.n + 1
    c.amount = c.amount + amount
    c.cap = c.cap + cap
    if ai then c.ai = c.ai + 1 end
    if d2 < c.best_d2 then c.best_d2 = d2; c.best = pos end
  end

  for _, e in pairs(surf.find_entities_filtered { area = area, force = force, type = { "transport-belt", "underground-belt", "splitter" } }) do
    local ai = S.is_ai_built(e)
    for li = 1, 2 do
      local line = e.get_transport_line(li)
      local cap = math.max(1, line.line_length) * 4
      for name, n in pairs(util.contents_to_map(line.get_contents())) do
        add(name, "belt", e.position, n, cap, ai)
      end
    end
  end
  for _, e in pairs(surf.find_entities_filtered { area = area, force = force, type = { "container", "logistic-container" } }) do
    local inv = e.get_inventory(defines.inventory.chest)
    if inv then
      for name, n in pairs(util.contents_to_map(inv.get_contents())) do
        add(name, e.type == "logistic-container" and "logistic_chest" or "chest", e.position, n, 0, S.is_ai_built(e))
      end
    end
  end
  for _, e in pairs(surf.find_entities_filtered { area = area, force = force, type = "storage-tank" }) do
    for name, n in pairs(e.get_fluid_contents()) do
      add(name, "tank", e.position, n, e.prototype.fluid_capacity, S.is_ai_built(e))
    end
  end

  local out = {}
  for _, c in pairs(clusters) do
    local sat = nil
    if c.kind == "belt" and c.cap > 0 then sat = util.round(c.amount / c.cap, 2) end
    if c.kind == "tank" and c.cap > 0 then sat = util.round(c.amount / c.cap, 2) end
    out[#out + 1] = {
      item = c.item, kind = c.kind,
      pos = { x = c.best.x, y = c.best.y },
      dist = util.round(math.sqrt(c.best_d2), 1),
      entities = c.n, amount = math.floor(c.amount), saturation = sat,
      ai_built = c.ai > 0 and c.ai or nil,
    }
  end
  table.sort(out, function(a, b) return a.dist < b.dist end)
  local limit = tonumber(args.limit) or 12
  local res = {}
  for i = 1, math.min(limit, #out) do res[i] = out[i] end

  -- 物流网络库存
  local networks = {}
  local nets = force.logistic_networks[surf.name]
  if nets then
    for _, net in pairs(nets) do
      local n = want and net.get_item_count(want) or 0
      if (not want) or n > 0 then
        networks[#networks + 1] = { id = net.network_id, count = want and n or nil, robots = net.available_construction_robots }
      end
    end
  end
  -- 人类 TAP 标签优先
  local tags = S.read_map_tags(args)
  local taps = {}
  for _, t in ipairs(tags.taps) do
    if (not want) or t.item == want then taps[#taps + 1] = t end
  end
  return { points = res, total = #out, logistic_networks = networks, tagged_taps = taps }
end

---------------------------------------------------------------------------
-- 存量工厂感知 3：地图协作标签
--   [AI_ZONE]          以标签为中心的默认尺寸施工区
--   [AI_ZONE:WxH]      以标签为中心、宽 W 高 H 的施工区
--   [AI_ZONE:名字]     同名标签两个为一组，作为矩形对角
--   [NO_AI] / [NO_AI:WxH]   禁止 AI 施工区
--   [TAP:物品名]       人类指定的取料口
---------------------------------------------------------------------------

local function parse_size(s)
  local w, h = string.match(s or "", "^(%d+)[xX*](%d+)$")
  if w then return tonumber(w), tonumber(h) end
  return nil
end

function S.read_map_tags(args)
  args = args or {}
  local surf = util.surface(args.surface)
  local force = util.force()
  local default = util.cfg().default_zone_size
  local zones, no_zones, taps, pairs_by_name, other = {}, {}, {}, {}, {}
  for _, tag in pairs(force.find_chart_tags(surf)) do
    local text = tag.text or ""
    local p = tag.position
    local user = tag.last_user and tag.last_user.name or nil
    local handled = false
    for kind, param in string.gmatch(text, "%[([%a_]+):?([^%]]*)%]") do
      local K = string.upper(kind)
      if K == "AI_ZONE" or K == "NO_AI" then
        handled = true
        local w, h = parse_size(param)
        if param ~= "" and not w and K == "AI_ZONE" then
          local list = pairs_by_name[param]
          if not list then list = {}; pairs_by_name[param] = list end
          list[#list + 1] = p
        else
          w = w or default
          h = h or default
          local box = { p.x - w / 2, p.y - h / 2, p.x + w / 2, p.y + h / 2 }
          local z = { box = box, center = { x = p.x, y = p.y }, by = user, text = text }
          if K == "AI_ZONE" then zones[#zones + 1] = z else no_zones[#no_zones + 1] = z end
        end
      elseif K == "TAP" then
        handled = true
        taps[#taps + 1] = { item = param, pos = { x = p.x, y = p.y }, by = user }
      end
    end
    if not handled and string.find(text, "AI", 1, true) then
      other[#other + 1] = { text = text, pos = { x = p.x, y = p.y }, by = user }
    end
  end
  for name, list in pairs(pairs_by_name) do
    if #list >= 2 then
      local a, b = list[1], list[2]
      zones[#zones + 1] = {
        box = { math.min(a.x, b.x), math.min(a.y, b.y), math.max(a.x, b.x), math.max(a.y, b.y) },
        center = { x = (a.x + b.x) / 2, y = (a.y + b.y) / 2 }, name = name,
      }
    else
      other[#other + 1] = { text = "[AI_ZONE:" .. name .. "] 只有一个角", pos = list[1] }
    end
  end
  return { zones = zones, no_ai = no_zones, taps = taps, unparsed = other }
end

--- 查询区域内友方实体的坐标与燃料/进料/出料/箱子库存（燃烧时代自举与开荒状态感知用）
function S.inspect_entities(args)
  args = args or {}
  local surf = util.surface(args.surface)
  local force = util.force()
  local filter = { force = force }
  if args.area then
    filter.area = util.area(args.area)
  else
    filter.position = util.pos(args.position or { 0, 0 })
    filter.radius = clamp_radius(args.radius, 96)
  end
  if args.names then filter.name = args.names end
  if args.types then filter.type = args.types end
  local limit = math.min(tonumber(args.limit) or 200, 500)
  local out = {}
  for _, e in pairs(surf.find_entities_filtered(filter)) do
    if #out >= limit then break end
    if e.type ~= "character" and e.type ~= "entity-ghost" and (not args.ai_only or ai_built(e)) then
      local rec = {
        name = e.name,
        type = e.type,
        x = util.round(e.position.x, 1),
        y = util.round(e.position.y, 1),
      }
      if args.inserter_positions and e.type == "inserter" then
        rec.pickup = e.pickup_position
        rec.drop = e.drop_position
      end
      if args.machine_state and (e.type == "assembling-machine" or e.name == "recycler") then
        local okr, recipe = pcall(function() return e.get_recipe() end)
        if not okr then recipe = nil end
        local status = defines.entity_status
        local status_name = nil
        for k, v in pairs(status) do
          if v == e.status then status_name = k; break end
        end
        if not status_name then status_name = tostring(e.status) end
        rec.recipe = recipe and recipe.name or nil
        rec.status = status_name
        rec.status_name = status_name
        rec.products_finished = e.type == "assembling-machine" and e.products_finished or nil
        if e.name == "recycler" then
          local okp, pf = pcall(function() return e.products_finished end)
          if okp then rec.products_finished = pf end
        end
        rec.ingredient_shortage = e.status == status.no_ingredients
          or e.status == status.item_ingredient_shortage
      end
      local finv = e.get_fuel_inventory()
      if finv and #finv > 0 then rec.fuel = util.contents_to_map(finv.get_contents()) end
      if e.name == "boiler" then rec.no_fuel = e.status == defines.entity_status.no_fuel end
      local iinv = e.get_inventory(defines.inventory.crafter_input)
        or e.get_inventory(defines.inventory.lab_input)
      if iinv and #iinv > 0 then rec.input = util.contents_to_map(iinv.get_contents()) end
      local oinv = e.get_inventory(defines.inventory.crafter_output)
      if oinv and #oinv > 0 then rec.output = util.contents_to_map(oinv.get_contents()) end
      local cinv = e.get_inventory(defines.inventory.chest)
      if cinv and #cinv > 0 then rec.chest = util.contents_to_map(cinv.get_contents()) end
      out[#out + 1] = rec
    end
  end
  return { entities = out, total = #out }
end

-- Exact, bounded witness for existing recorded drills. Never search for a
-- replacement at a nearby position or infer electrical readiness from layout.
function S.mine_power_status(a)
  local rows = {}
  local surface = util.surface(a.surface)
  local force = util.force()
  if type(a.drills) ~= "table" or #a.drills > 128 then error("expected up to 128 drills") end
  local stat = defines.entity_status
  local status_name = {}
  for k, v in pairs(stat) do status_name[v] = k end
  local function coordinate(p)
    return type(p) == "number" and p >= -1000000 and p <= 1000000 and p*2 == math.floor(p*2)
  end
  for i, wanted in ipairs(a.drills) do
    if not (coordinate(wanted.x) and coordinate(wanted.y) and type(wanted.name) == "string") then
      error("invalid drill position")
    end
    local row = { status = "missing" }
    local e = surface.find_entities_filtered{
      position = {wanted.x,wanted.y}, name=wanted.name, type="mining-drill", force=force, limit=1
    }[1]
    if e and e.valid and e.position.x == wanted.x and e.position.y == wanted.y then
      local job = storage.ai_built and e.unit_number and storage.ai_built[e.unit_number]
      row.unit = e.unit_number
      if type(job) == "number" then row.build_job = job end
      row.network = e.electric_network_id
      row.raw_status = status_name[e.status]
      if job == nil or (wanted.job and job ~= wanted.job) then
        row.status = "foreign"
      elseif e.burner then
        row.status = e.status == stat.no_fuel and "needs_fuel" or "burner"
      elseif not row.network or e.status == stat.no_power or e.status == stat.low_power or e.energy <= 0 then
        row.status = "needs_power"
      else
        row.status = "powered"
      end
    end
    rows[i] = row
  end
  return { surface = surface.name, tick = game.tick, rows = rows }
end

return S
