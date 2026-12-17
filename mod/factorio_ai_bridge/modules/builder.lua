-- 建造器：批量实体 / 虚影放置、碰撞校验、自然障碍清理（只清树和岩石）、人类建筑保护边距。
-- 三种模式：
--   instant   直接生成实体（沙盒/测试），按每 tick 预算分批
--   ghost     放置建造虚影，自然障碍标记拆除，交给工程机器人
--   character 交给 AI 工程师角色逐个走过去、消耗背包物品放置（见 agent_controller）
-- 所有任务状态在 storage.jobs；不在模块局部保存任何可变状态。

local util = require("modules.util")
local Q = require("modules.event_queue")

local B = {}

function B.share_bus_splitters(args)
  local surface = util.surface(args.surface)
  local force = util.force()
  local splitters = {}
  for _, spec in ipairs(args.splitters) do
    local entity = surface.find_entity(spec.name, spec.position)
    if not (entity and entity.valid and entity.type == "splitter" and entity.force == force
        and entity.direction == spec.direction and B.is_ai_built(entity)
        and not entity.splitter_filter and (entity.splitter_output_priority == "right"
          or entity.splitter_output_priority == "none")) then
      error("分流器配置与登记不一致，未调整出料优先级")
    end
    splitters[#splitters + 1] = entity
  end
  for _, entity in ipairs(splitters) do entity.splitter_output_priority = "none" end
  return { shared = #splitters }
end

local NATURAL_TYPES = { tree = true, plant = true, ["simple-entity"] = true }
local NATURAL_OBSTACLES = { ["fulgoran-ruin-attractor"] = true }
local RAIL_ATTACH = { ["train-stop"] = true, ["rail-signal"] = true, ["rail-chain-signal"] = true }
local ELEVATED_TRACK = {
  ["elevated-straight-rail"] = true, ["elevated-half-diagonal-rail"] = true,
  ["elevated-curved-rail-a"] = true, ["elevated-curved-rail-b"] = true,
}
local ELEVATED_RAILS = {
  ["rail-ramp"] = true, ["rail-support"] = true,
  ["elevated-straight-rail"] = true, ["elevated-half-diagonal-rail"] = true,
  ["elevated-curved-rail-a"] = true, ["elevated-curved-rail-b"] = true,
}
local CURVED_RAILS = {
  ["curved-rail-a"] = true, ["curved-rail-b"] = true, ["half-diagonal-rail"] = true,
  ["elevated-curved-rail-a"] = true, ["elevated-curved-rail-b"] = true, ["elevated-half-diagonal-rail"] = true,
  ["elevated-straight-rail"] = true, ["rail-ramp"] = true, ["rail-support"] = true,
}
local ANY_RAIL = {
  ["straight-rail"] = true, ["half-diagonal-rail"] = true, ["curved-rail-a"] = true, ["curved-rail-b"] = true,
  ["elevated-straight-rail"] = true, ["elevated-half-diagonal-rail"] = true,
  ["elevated-curved-rail-a"] = true, ["elevated-curved-rail-b"] = true, ["rail-ramp"] = true,
}
local ROLLING_STOCK = {
  locomotive = true, ["cargo-wagon"] = true, ["fluid-wagon"] = true, ["artillery-wagon"] = true,
}
local IGNORE_TYPES = {
  resource = true, ["item-entity"] = true, corpse = true, ["character-corpse"] = true, particle = true,
  explosion = true, ["smoke-with-trigger"] = true, fire = true, ["highlight-box"] = true, ["speech-bubble"] = true,
  ["flying-text"] = true, sticker = true, projectile = true, beam = true, stream = true,
  ["deconstructible-tile-proxy"] = true, ["tile-ghost"] = true, ["item-request-proxy"] = true,
  ["cargo-pod"] = true, ["rocket-silo-rocket"] = true, ["rocket-silo-rocket-shadow"] = true,
  ["logistic-robot"] = true, ["construction-robot"] = true, ["combat-robot"] = true,
  ["lightning"] = true, ["trivial-smoke"] = true,
}

local function legacy_pos_key(name, p)
  return name .. "@" .. p.x .. "," .. p.y
end

local function pos_key(surf_index, name, p)
  return tostring(surf_index) .. ":" .. name .. "@" .. p.x .. "," .. p.y
end

local function migrate_pos_table(tbl, default_sidx)
  if type(tbl) ~= "table" then return end
  local move = {}
  for k, v in pairs(tbl) do
    if type(k) == "string" and not string.find(k, ":", 1, true) then
      move[k] = v
    end
  end
  for k, v in pairs(move) do
    local nk = tostring(default_sidx) .. ":" .. k
    if tbl[nk] == nil then tbl[nk] = v end
    tbl[k] = nil
  end
end

function B.init()
  storage.jobs = storage.jobs or {}
  storage.job_order = storage.job_order or {}
  storage.next_job_id = storage.next_job_id or 1
  storage.ai_built = storage.ai_built or {}       -- unit_number -> job_id
  storage.ai_built_pos = storage.ai_built_pos or {} -- "surf_idx:名字@x,y" -> job_id（无 unit_number 的实体）
  storage.ai_upgrade = storage.ai_upgrade or {}   -- "surf_idx:新名字@x,y" -> job_id：ghost 模式标记升级、等机器人换好后认领
  storage.dying_ai_entities = storage.dying_ai_entities or {}
  storage.ai_original_job = storage.ai_original_job or {}
  local ok_s, def_surf = pcall(util.surface)
  local def_idx = (ok_s and def_surf and def_surf.index) or 1
  migrate_pos_table(storage.ai_built_pos, def_idx)
  migrate_pos_table(storage.ai_upgrade, def_idx)
end

---------------------------------------------------------------------------
-- AI 建筑登记（用于“人类建筑绝对保护”：只有登记过的才算 AI 的）
---------------------------------------------------------------------------

function B.register_ai_built(e, job_id, original_job)
  if not (e and e.valid) then return end
  local un = e.unit_number
  if un then
    storage.ai_built[un] = job_id or 0
    storage.ai_original_job = storage.ai_original_job or {}
    storage.ai_original_job[un] = original_job ~= job_id and original_job or nil
  else
    local sidx = e.surface and e.surface.index or 1
    storage.ai_built_pos[pos_key(sidx, e.name, e.position)] = job_id or 0
    storage.ai_built_pos[legacy_pos_key(e.name, e.position)] = nil
  end
end

function B.is_ai_built(e)
  local un = e.unit_number
  if un then return storage.ai_built ~= nil and storage.ai_built[un] ~= nil end
  if not storage.ai_built_pos then return false end
  local sidx = e.surface and e.surface.index
  if sidx ~= nil and storage.ai_built_pos[pos_key(sidx, e.name, e.position)] ~= nil then return true end
  return storage.ai_built_pos[legacy_pos_key(e.name, e.position)] ~= nil
end

function B.forget(e)
  if not (e and e.valid) then return end
  local un = e.unit_number
  if un then
    storage.ai_built[un] = nil
    if storage.ai_original_job then storage.ai_original_job[un] = nil end
  else
    local sidx = e.surface and e.surface.index
    if sidx ~= nil then storage.ai_built_pos[pos_key(sidx, e.name, e.position)] = nil end
    storage.ai_built_pos[legacy_pos_key(e.name, e.position)] = nil
  end
end

function B.forget_info(un, name, pos, surf_index)
  if un then
    storage.ai_built[un] = nil
    if storage.ai_original_job then storage.ai_original_job[un] = nil end
  elseif name and pos then
    if surf_index ~= nil then storage.ai_built_pos[pos_key(surf_index, name, pos)] = nil end
    storage.ai_built_pos[legacy_pos_key(name, pos)] = nil
  end
end

function B.note_ai_death(entity)
  if not (entity and entity.valid and B.is_ai_built(entity)) then return end
  local unit = entity.unit_number
  local key = unit or pos_key(entity.surface.index, entity.name, entity.position)
  local job = unit and storage.ai_built[unit] or storage.ai_built_pos[key]
  if type(job) ~= "number" then return end
  storage.dying_ai_entities = storage.dying_ai_entities or {}
  local original = unit and storage.ai_original_job and storage.ai_original_job[unit]
  storage.dying_ai_entities[key] = { job = job, original = original }
end

function B.tag_death_ghost(event)
  if not storage.dying_ai_entities then return end
  local key = event.unit_number or pos_key(event.surface_index, event.prototype.name, event.position)
  local dead = storage.dying_ai_entities[key]
  if dead == nil then return end
  storage.dying_ai_entities[key] = nil
  if type(dead) == "number" then dead = { job = dead } end
  local ghost = event.ghost
  if ghost and ghost.valid and ghost.ghost_name == event.prototype.name then
    local tags = ghost.tags or {}
    tags.fai_job = dead.job
    tags.fai_original_job = dead.original
    ghost.tags = tags
  end
end

local VALID_COMPARATORS = {
  ["<"] = true, ["<="] = true, ["≤"] = true,
  [">"] = true, [">="] = true, ["≥"] = true,
  ["="] = true, ["!="] = true, ["≠"] = true,
}

local function resolve_quality(q)
  if type(q) ~= "string" or q == "" then return "normal" end
  local ok_p, qp = pcall(function() return prototypes.quality end)
  if ok_p and qp then
    if qp[q] then return q end
    return "normal"
  end
  return q
end

--- 机器人或玩家按 AI 虚影建成的实体：通过虚影标签认领
function B.on_built_from_ghost(e)
  local tags = e.tags
  if tags and tags.fai_job then B.register_ai_built(e.entity, tags.fai_job, tags.fai_original_job) end
  if tags and tags.fai_bar and e.entity and e.entity.valid then B.apply_bar(e.entity, tags.fai_bar) end
  if tags and tags.fai_al and e.entity and e.entity.valid then
    pcall(function() e.entity.send_to_orbit_automatically = true end)
  end
  if tags and tags.fai_rc and tags.fai_q and e.entity and e.entity.valid then
    local rq = resolve_quality(tags.fai_q)
    if rq ~= "normal" then
      pcall(function() e.entity.set_recipe(tags.fai_rc, rq) end)
    end
  end
  if tags and (tags.fai_rq or tags.fai_tu) and e.entity and e.entity.valid then
    pcall(B.apply_logistic_requests, e.entity, tags.fai_rq, tags.fai_tu, tags.fai_q)
  end
  if tags and tags.fai_lc and e.entity and e.entity.valid then
    pcall(B.apply_logistic_condition, e.entity, tags.fai_lc, tags.fai_q)
  end
  -- 机器人（或玩家）按升级标记换上的新实体：位置和新名字对得上就认领
  local ent = e.entity
  local ups = storage.ai_upgrade
  if ups and ent and ent.valid and next(ups) then
    local sidx = ent.surface and ent.surface.index or 1
    local k = pos_key(sidx, ent.name, ent.position)
    local lk = legacy_pos_key(ent.name, ent.position)
    local jid = ups[k] or ups[lk]
    if jid then
      B.register_ai_built(ent, jid)
      ups[k] = nil
      ups[lk] = nil
    end
  end
end

---------------------------------------------------------------------------
-- 实体规格规范化（接受短键以节省 RCON 字节）
---------------------------------------------------------------------------

function B.normalize(spec, idx)
  local name = spec.n or spec.name
  if type(name) ~= "string" or not prototypes.entity[name] then
    error("第 " .. idx .. " 个实体名无效: " .. tostring(name))
  end
  local x = spec.x or (spec.position and (spec.position.x or spec.position[1]))
  local y = spec.y or (spec.position and (spec.position.y or spec.position[2]))
  if type(x) ~= "number" or type(y) ~= "number" then error("第 " .. idx .. " 个实体缺少坐标") end
  local recipe = spec.r or spec.recipe
  if recipe and not prototypes.recipe[recipe] then error("第 " .. idx .. " 个实体配方无效: " .. recipe) end
  local mo = spec.mo
  if mo ~= nil then
    if type(mo) ~= "table" then error("第 " .. idx .. " 个实体插件列表无效") end
    for _, m in ipairs(mo) do
      local it = prototypes.item[m]
      if not (it and it.type == "module") then error("第 " .. idx .. " 个实体插件无效: " .. tostring(m)) end
    end
    if #mo == 0 then mo = nil end
  end
  if spec.fill and not mo then error("第 " .. idx .. " 个实体补装插件但没给插件") end
  local mt = spec.mt
  if mt ~= nil then
    if type(mt) ~= "table" or type(mt.i) ~= "string" or not prototypes.item[mt.i] then
      error("第 " .. idx .. " 个实体限速配置无效")
    end
    for _, k in ipairs({ "inc", "s", "cap" }) do
      if type(mt[k]) ~= "number" then error("第 " .. idx .. " 个实体限速配置缺 " .. k) end
    end
    for _, k in ipairs({ "b", "c", "a" }) do
      if type(mt[k]) ~= "table" or type(mt[k][1]) ~= "number" or type(mt[k][2]) ~= "number" then
        error("第 " .. idx .. " 个实体限速配置缺坐标 " .. k)
      end
    end
  end
  local am = spec.am
  if am ~= nil then
    if type(am) ~= "table" or type(am.i) ~= "string" or not prototypes.item[am.i] or type(am.n) ~= "number" then
      error("第 " .. idx .. " 个实体弹药配置无效")
    end
  end
  local qt = spec.qt
  if qt ~= nil then
    if type(qt) ~= "table" or type(qt.i) ~= "string" or not prototypes.item[qt.i] or type(qt.g) ~= "number"
        or type(qt.c) ~= "table" or type(qt.gates) ~= "table" or type(qt.reads) ~= "table" or type(qt.w) ~= "table" then
      error("第 " .. idx .. " 个实体定额配置无效")
    end
  end
  local rq = spec.rq or spec.req
  if rq ~= nil then
    if type(rq) ~= "table" then error("第 " .. idx .. " 个实体物流请求表无效") end
    if next(rq) == nil then
      rq = nil
    else
      for item, cnt in pairs(rq) do
        if type(item) ~= "string" or not prototypes.item[item] or type(cnt) ~= "number" then
          error("第 " .. idx .. " 个实体物流请求项无效: " .. tostring(item))
        end
      end
    end
  end
  local lc = spec.lc or spec.lcond
  if lc ~= nil then
    if type(lc) ~= "table" or type(lc[1]) ~= "string" or type(lc[3]) ~= "number" then
      error("第 " .. idx .. " 个实体无线物流条件无效")
    end
    if lc[2] ~= nil and (type(lc[2]) ~= "string" or not VALID_COMPARATORS[lc[2]]) then
      error("第 " .. idx .. " 个实体无线物流条件比较符无效: " .. tostring(lc[2]))
    end
    if not (prototypes.item[lc[1]] or prototypes.fluid[lc[1]] or prototypes.virtual_signal[lc[1]]) then
      error("第 " .. idx .. " 个实体无线物流条件信号无效: " .. tostring(lc[1]))
    end
  end
  local cl = spec.cl or spec.circuit_limit
  if cl ~= nil then
    if type(cl) ~= "table" or type(cl[1]) ~= "number" or type(cl[2]) ~= "number"
        or type(cl[3]) ~= "string" or type(cl[4]) ~= "number" then
      error("第 " .. idx .. " 个实体电路限位配置无效")
    end
  end
  local cc = spec.cc or spec.circuit
  if cc ~= nil and type(cc) ~= "table" then
    error("第 " .. idx .. " 个实体电路配置无效")
  end
  local mq = spec.mq
  if mq ~= nil and (type(mq) ~= "string" or not prototypes.quality[mq] or not mo or spec.fill) then
    error("第 " .. idx .. " 个实体插件品质无效")
  end
  return {
    name = name,
    pos = { x = x, y = y },
    dir = util.parse_direction(spec.d or spec.direction),
    recipe = recipe,
    ug = spec.u or spec.type,                 -- underground-belt: "input"/"output"
    in_prio = spec.ip or spec.input_priority,
    out_prio = spec.op or spec.output_priority,
    filter = spec.f or spec.filter,
    margin = spec.m or spec.margin,           -- 单个实体覆盖保护边距（接入人类取料口时为 0）
    gate = spec.g,                            -- {x, y, 信号, n}：连红线到该格传送带（物品 ≥ n）或储罐（流体 > n）才启用
    up = spec.up,                             -- 在位升级：原位上现有的旧实体名（name 是换成的新档）
    pair = type(spec.pg) == "string" and spec.pg or nil, -- 成对地下带同 tick 原子替换分组
    mo = mo,                                  -- 插件（按槽位顺序，一个槽一个）
    module_quality = mq,
    fill = spec.fill and true or nil,         -- 只给原位上现有的 AI 建筑补装插件，不新建
    bar = (type(spec.bar) == "number" and spec.bar >= 0) and math.floor(spec.bar) or nil, -- 箱子限格
    meter = mt,                               -- 出口限速（只在判断组合器上）：{i=物品, inc, s, cap, b=带, c=常量, a=算术}，见 B.apply_meter
    ammo = am,                                -- 炮塔建好就装弹：{i=弹药, n=件数}
    quota = qt,                               -- 定额放行（只在判断组合器上）：{i=物品, g=定额, c=常量, gates, reads, w=红线}，见 B.apply_quota
    station = type(spec.st) == "string" and spec.st or nil, -- 火车站名（backer_name）
    tlim = (type(spec.tl) == "number" and spec.tl >= 0) and math.floor(spec.tl) or nil, -- 火车站列车数上限
    auto_launch = spec.al and true or nil,                  -- 发射井：原版自动发卫星到轨道（send_to_orbit_automatically）
    reconfigure = (spec.rc == true or spec.reconfigure == true) or nil, -- 原地重配已有 AI 机械臂
    spoil_priority = type(spec.sp or spec.spoil_priority) == "string" and (spec.sp or spec.spoil_priority) or nil,
    filters = type(spec.fs or spec.filters) == "table" and (spec.fs or spec.filters) or nil,
    quality = type(spec.q or spec.quality) == "string" and (spec.q or spec.quality) or nil,
    quality_comparator = (spec.qc == "<" or spec.qc == "≥") and spec.qc or nil,
    priority_targets = type(spec.pt or spec.priority_targets) == "table" and (spec.pt or spec.priority_targets) or nil,
    ignore_unprioritized = (spec.iu or spec.ignore_unprioritized) and true or nil,
    req = rq,                                               -- 蓝箱/绿箱 2.1 logistic_sections 请求表
    trash_unreq = (spec.tu or spec.trash_unreq) and true or nil, -- 蓝箱自动清理未请求物品/腐败物
    lcond = lc,                                             -- 机械臂无线物流网条件 {item, cmp, count}
    circuit_limit = cl,                                     -- 通用电路限位 {cx, cy, sig, val, [cmp]}
    circuit = cc,                                           -- 扩展电路配置（指令平台统计、站台动态限车、组合器算式、红绿连线）
    status = "pending",
  }
end

---------------------------------------------------------------------------
-- 校验：exists / ok / clearable / self_block / conflict
---------------------------------------------------------------------------

local function water_in_box(surf, box)
  local ok, tiles = pcall(function()
    return surf.find_tiles_filtered { area = box, collision_mask = "water_tile" }
  end)
  if not ok or not tiles then return false end
  for _, t in pairs(tiles) do
    if t.name ~= "out-of-map" then return true end
  end
  return false
end

local function meltable_in_box(surf, box)
  local ok, n = pcall(function()
    return surf.count_tiles_filtered { area = box, collision_mask = "meltable", limit = 1 }
  end)
  if ok then return n > 0 end
  return false
end

local function shrink(box, m)
  return {
    left_top = { x = box.left_top.x + m, y = box.left_top.y + m },
    right_bottom = { x = box.right_bottom.x - m, y = box.right_bottom.y - m },
  }
end

--- 人类建筑保护：实体包围盒外扩 margin 内不得有非 AI 登记的己方建筑
local function human_too_close(surf, force, box, margin)
  if margin <= 0 then return nil end
  local found = surf.find_entities_filtered { area = util.box_expand(shrink(box, 0.01), margin), force = force }
  for _, e in pairs(found) do
    local ty = e.type
    if not IGNORE_TYPES[ty] and not NATURAL_OBSTACLES[e.name] and ty ~= "character" and ty ~= "entity-ghost" and not B.is_ai_built(e) then
      return e
    end
  end
  return nil
end

local function in_remove_boxes(pos, boxes)
  if not boxes then return false end
  for _, b in ipairs(boxes) do
    local a = util.area(b)
    if pos.x >= a.left_top.x and pos.x <= a.right_bottom.x and pos.y >= a.left_top.y and pos.y <= a.right_bottom.y then
      return true
    end
  end
  return false
end

local function matching_direction(proto, actual, expected)
  if actual == expected or not proto.supports_direction then return true end
  -- Steam generators have the same connections at both ends. Factorio may
  -- store a south-facing engine as north (or west as east).
  return (proto.name == "steam-engine" or proto.name == "steam-turbine")
    and actual % 8 == expected % 8
end

local function rebuild_origin(ghost, force, ent, proto)
  if not (ghost and ghost.valid and ghost.force == force and ghost.ghost_name == ent.name
      and matching_direction(proto, ghost.direction, ent.dir)) then return nil end
  local tags = ghost.tags
  if not tags or type(tags.fai_job) ~= "number" then return nil end
  return type(tags.fai_original_job) == "number" and tags.fai_original_job or tags.fai_job
end

function B.classify(surf, force, ent, mode, margin, remove_ai, agent_units, job_id)
  local proto = prototypes.entity[ent.name]
  local existing = surf.find_entity(ent.name, ent.pos)
  if existing and existing.valid and existing.force == force then
    if matching_direction(proto, existing.direction, ent.dir) then
      if proto.type == "underground-belt" and ent.ug and existing.belt_to_ground_type ~= ent.ug then
        return "conflict", { reason = "underground_end_mismatch", what = existing.name, at = existing.position }
      end
      if ent.reconfigure and proto.type == "inserter" and not B.is_ai_built(existing) then
        return "conflict", { reason = "human_entity", what = existing.name, at = existing.position }
      end
      return "exists", existing
    end
  end
  local ghost = surf.find_entity("entity-ghost", ent.pos)
  local rebuild_ghost
  if ghost and ghost.valid and ghost.force == force and ghost.ghost_name == ent.name then
    if mode == "ghost" then return "exists", ghost end
    if not rebuild_origin(ghost, force, ent, proto) then
      return "conflict", { reason = "other_ghost", what = ghost.ghost_name, at = ghost.position }
    end
    -- Physical construction may fulfill an AI ghost, but the ghost itself
    -- must not satisfy a physical construction or defense repair.
    rebuild_ghost = ghost
  end

  local box = util.entity_box(proto, ent.pos, ent.dir)
  local m = ent.margin
  if m == nil then m = margin end
  local params = {
    name = ent.name, position = ent.pos, direction = ent.dir, force = force,
    -- 2.1.24 实测：弯轨（curved-rail-a/b）在邻轨已建成时 manual 校验恒为 false，必须用 script 校验
    build_check_type = CURVED_RAILS[ent.name] and defines.build_check_type.script or defines.build_check_type.manual,
  }
  if mode == "ghost" then
    params.name = "entity-ghost"
    params.inner_name = ent.name
    params.build_check_type = CURVED_RAILS[ent.name] and defines.build_check_type.script_ghost
      or defines.build_check_type.manual_ghost
  end
  local placeable = surf.can_place_entity(params)
  if not placeable and mode == "ghost" then
    -- 2.1.24 实测：传送带类、抽水机恒为 false，电线杆、蒸汽机在附近有枯树等时也误报 false，
    -- 但 create_entity 能正常创建虚影；改用同位置真实实体的放置检查（真实体放得下，虚影一定放得下）
    placeable = surf.can_place_entity {
      name = ent.name, position = ent.pos, direction = ent.dir, force = force,
      build_check_type = CURVED_RAILS[ent.name] and defines.build_check_type.script or defines.build_check_type.manual,
    }
  end
  if placeable then
    -- manual 校验对同阵营可 fast-replace 实体（如不同朝向传送带/地下带/分流器、不同档机器）也会返回 true；
    -- 非显式在位升级（ent.up）且不在 remove_ai 拆除清单中的已建同阵营实体一律视为冲突，绝不静默覆盖或截断既有传送带
    if not ent.up and not ANY_RAIL[ent.name] then
      for _, b in pairs(surf.find_entities_filtered { area = shrink(box, 0.01), force = force }) do
        local ty = b.type
        if not IGNORE_TYPES[ty] and not NATURAL_TYPES[ty] and not NATURAL_OBSTACLES[b.name]
            and ty ~= "character" and ty ~= "entity-ghost" then
          -- Native placement already passed. Trains intentionally occupy their AI-built tracks;
          -- keep rejecting other AI entities and any human-owned rails as before.
          local on_ai_track = ROLLING_STOCK[proto.type] and ANY_RAIL[b.name] and B.is_ai_built(b)
          if not on_ai_track and not (B.is_ai_built(b) and in_remove_boxes(b.position, remove_ai)) then
            return "conflict", {
              reason = B.is_ai_built(b) and "ai_entity" or "human_entity",
              what = b.name,
              at = b.position,
              dir = b.direction,
            }
          end
        end
      end
    end
    local h = human_too_close(surf, force, box, m)
    if h then return "conflict", { reason = "near_human", what = h.name, at = h.position } end
    return "ok"
  end

  -- 找出阻挡物并分类
  local inner = shrink(box, 0.01)
  if not ELEVATED_RAILS[ent.name] and water_in_box(surf, inner) then return "conflict", { reason = "water" } end
  if not ELEVATED_RAILS[ent.name] and meltable_in_box(surf, inner) then return "conflict", { reason = "meltable" } end
  local naturals, hard, self_block, player_block, removed_ai = {}, nil, false, false, false
  local agents = agent_units or {}
  local same_job_curve = false
  for _, b in pairs(surf.find_entities_filtered { area = inner }) do
    local ty = b.type
    local name = ty == "entity-ghost" and b.ghost_name or b.name
    local can_join_curve = job_id ~= nil and ent.name == "straight-rail" and b.force == force
      and (name == "curved-rail-a" or name == "curved-rail-b" or name == "half-diagonal-rail")
      and ((ty == "entity-ghost" and b.tags and b.tags.fai_job == job_id)
        or (ty ~= "entity-ghost" and b.unit_number and storage.ai_built and storage.ai_built[b.unit_number] == job_id))
    if IGNORE_TYPES[ty] then
      -- 不阻挡
    elseif can_join_curve then
      same_job_curve = true
    elseif ELEVATED_TRACK[ent.name] and not ELEVATED_RAILS[b.name] and ty ~= "entity-ghost" then
      -- 高架轨仅占 elevated_rail 碰撞层，地面悬崖/树/石头/己方地面建筑不阻挡高架轨飞越
    elseif NATURAL_TYPES[ty] and b.prototype.mineable_properties.minable
        and (ty ~= "plant" or (b.force and b.force.name == "neutral")) then
      naturals[#naturals + 1] = b
    elseif ty == "character" then
      if agents[b.unit_number] then self_block = true else player_block = true end
    elseif ty == "cliff" then
      hard = hard or { reason = "cliff", at = b.position }
    elseif ty == "entity-ghost" then
      if b ~= rebuild_ghost and (not ELEVATED_TRACK[ent.name] or ELEVATED_RAILS[b.ghost_name]) then
        hard = hard or { reason = "other_ghost", what = b.ghost_name, at = b.position }
      end
    elseif b.force == force then
      if B.is_ai_built(b) and in_remove_boxes(b.position, remove_ai) then
        removed_ai = true
      else
        hard = hard or { reason = B.is_ai_built(b) and "ai_entity" or "human_entity", what = b.name, at = b.position, dir = b.direction }
      end
    else
      hard = hard or { reason = "foreign_entity", what = b.name, force = b.force.name, at = b.position }
    end
  end
  if hard then return "conflict", hard end
  local h = human_too_close(surf, force, box, m)
  if h then return "conflict", { reason = "near_human", what = h.name, at = h.position } end
  if player_block then return "player_block" end
  if #naturals > 0 then return "clearable", naturals, self_block end
  if self_block then return "self_block" end
  -- 2.1.24 实测：枯树碰撞框只蹭进格子 0.1 格时 can_place 为 false，但按缩小框找不到它（总线往东延伸被挡）。
  -- 外扩半格再找一遍树、石头，当成可清理的
  for _, b in pairs(surf.find_entities_filtered { area = util.box_expand(box, 0.5) }) do
    if NATURAL_TYPES[b.type] and b.prototype.mineable_properties.minable
        and (b.type ~= "plant" or (b.force and b.force.name == "neutral")) then
      naturals[#naturals + 1] = b
    end
  end
  if #naturals > 0 then return "clearable", naturals, false end
  -- Game 2.1 can reject a straight continuation of a curve in manual mode.
  -- Use the game script check only for a curve that this very job placed.
  if same_job_curve then
    params.build_check_type = mode == "ghost" and defines.build_check_type.script_ghost
      or defines.build_check_type.script
    if surf.can_place_entity(params) then return "ok" end
  end
  -- 2.1.24 实测：火车站 / 信号灯 / 高架轨道在同批前置轨道或桥墩尚未铺下前 can_place_entity 可能为 false；
  -- 即将由 mine_ai 拆除的旧 AI 建筑（如总线传送带改 2×1 分流器）同样放行预检
  if RAIL_ATTACH[ent.name] or ELEVATED_RAILS[ent.name] or removed_ai then return "ok" end
  return "conflict", { reason = "blocked" }
end

---------------------------------------------------------------------------
-- 插件
---------------------------------------------------------------------------

local MODULE_INV = {
  ["assembling-machine"] = "crafter_modules", furnace = "crafter_modules", ["rocket-silo"] = "crafter_modules",
  ["mining-drill"] = "mining_drill_modules", lab = "lab_modules", beacon = "beacon_modules",
}

local function module_inv_id(etype)
  local k = MODULE_INV[etype]
  return k and defines.inventory[k] or nil
end

--- 插件列表编成 BlueprintInsertPlan：同名插件合成一条，stack 是 0 起的槽位下标；only 给出时只编这些槽
local function module_plan(inv_id, mods, only, quality)
  local by, order = {}, {}
  for i, m in ipairs(mods) do
    if not only or only[i] then
      if not by[m] then by[m] = {}; order[#order + 1] = m end
      local list = by[m]
      list[#list + 1] = { inventory = inv_id, stack = i - 1, count = 1 }
    end
  end
  local plan = {}
  for _, m in ipairs(order) do plan[#plan + 1] = { id = { name = m, quality = quality }, items = { in_inventory = by[m] } } end
  return plan
end

local function all_slots(mods)
  local t = {}
  for i = 1, #mods do t[i] = true end
  return t
end

--- 现有插件和想要的比：返回 "same" / 要装的槽 {i=true}, 是否要换下低档 / nil, 原因
--- 只换同类低档（速度 1 → 速度 3）；装着别的插件（不同类、更高档）的槽不动，整台记为冲突
function B.module_diff(e, mods, quality)
  local inv = e.get_module_inventory()
  if not inv or #inv == 0 then return nil, "no_slots" end
  if #mods > #inv then return nil, "too_many_modules" end
  local todo, replace = {}, false
  for i, m in ipairs(mods) do
    local st = inv[i]
    if st.valid_for_read then
      if st.name ~= m or (quality and st.quality.name ~= quality) then
        local cur, want = prototypes.item[st.name], prototypes.item[m]
        local level = quality and prototypes.quality[quality].level
        local same_or_better_quality = not level or st.quality.level <= level
        local higher_tier = cur.type == "module" and cur.tier < want.tier
        local higher_quality = level and st.name == m and st.quality.level < level
        if cur.type == "module" and cur.category == want.category and same_or_better_quality
            and (higher_tier or higher_quality) then
          todo[i] = true
          replace = true
        else
          return nil, "has_modules"
        end
      end
    else
      todo[i] = true
    end
  end
  if not next(todo) then return "same" end
  return todo, replace
end

--- 直接装进槽里（instant；给了 character 就从它背包里扣，换下来的放回背包）。返回缺的插件 {名字=数量}
function B.apply_modules(e, mods, todo, character, quality)
  local inv = e.get_module_inventory()
  local missing = {}
  if not inv then return missing end
  quality = quality or "normal"
  for i, m in ipairs(mods) do
    if todo[i] then
      if character and character.get_item_count { name = m, quality = quality } < 1 then
        missing[m] = (missing[m] or 0) + 1
      else
        local st = inv[i]
        if st.valid_for_read then
          if character then character.insert { name = st.name, count = st.count, quality = st.quality } end
          st.clear()
        end
        if st.set_stack { name = m, count = 1, quality = quality } then
          if character then character.remove_item { name = m, count = 1, quality = quality } end
        else
          missing[m] = (missing[m] or 0) + 1
        end
      end
    end
  end
  return missing
end

--- 给已建成的建筑下物品请求（机器人送插件，换下的低档插件由机器人取走）
function B.request_modules(surf, force, e, mods, todo, quality)
  local inv_id = module_inv_id(e.type)
  if not inv_id then return nil end
  local inv = e.get_module_inventory()
  local rem = {}
  for i, _ in ipairs(mods) do
    if todo[i] and inv[i].valid_for_read then
      rem[#rem + 1] = { id = { name = inv[i].name, quality = inv[i].quality.name },
                        items = { in_inventory = { { inventory = inv_id, stack = i - 1, count = 1 } } } }
    end
  end
  local p = { name = "item-request-proxy", target = e, position = e.position, force = force,
              modules = module_plan(inv_id, mods, todo, quality) }
  if #rem > 0 then p.removal_plan = rem end
  return surf.create_entity(p)
end

--- 补装插件：返回 "ok", 实体, 要装的槽 / "exists" / "conflict", 原因
function B.classify_fill(surf, force, ent)
  local e = surf.find_entities_filtered { position = ent.pos, name = ent.name, force = force, limit = 1 }[1]
  if not e then return "conflict", { reason = "missing", what = ent.name } end
  if not B.is_ai_built(e) then return "conflict", { reason = "human_entity", what = e.name, at = e.position } end
  if e.item_request_proxy then return "exists" end        -- 已经在等机器人送
  local todo, why = B.module_diff(e, ent.mo)
  if todo == "same" then return "exists" end
  if not todo then return "conflict", { reason = why, what = e.name } end
  return "ok", e, todo
end

--- 这个实体要消耗的物品 {名字=数量}（补装只算插件）
function B.items_for(ent, todo)
  local out = {}
  if not ent.fill then
    local item, n = util.item_to_place(ent.name)
    if item then out[item] = n end
  end
  if ent.mo then
    for i, m in ipairs(ent.mo) do
      if not todo or todo[i] then out[m] = (out[m] or 0) + 1 end
    end
  end
  if ent.ammo and not todo then out[ent.ammo.i] = (out[ent.ammo.i] or 0) + ent.ammo.n end
  return out
end

--- 炮塔装弹：instant 直接塞；ghost 写虚影的 insert_plan（机器人建好后接着送）；character 从背包扣（不够的有多少装多少）
function B.load_ammo(e, ammo, mode, c)
  if not (e and e.valid and ammo) then return 0 end
  if mode == "ghost" then
    local ok, err = pcall(function()
      local gtype = (e.type == "entity-ghost") and e.ghost_type or e.type
      local inv_id = (gtype == "artillery-turret" and defines.inventory.artillery_turret_ammo) or defines.inventory.turret_ammo
      local stack_sz = (prototypes.item[ammo.i] and prototypes.item[ammo.i].stack_size) or 100
      local max_slots = (gtype == "artillery-turret") and 15 or 1
      local slots = {}
      local rem = math.floor(ammo.n)
      local s_idx = 0
      while rem > 0 and s_idx < max_slots do
        local take = math.min(rem, stack_sz)
        slots[#slots + 1] = { inventory = inv_id, stack = s_idx, count = take }
        rem = rem - take
        s_idx = s_idx + 1
      end
      if #slots > 0 then
        e.insert_plan = { { id = { name = ammo.i }, items = { in_inventory = slots } } }
      end
    end)
    if not ok then log("[fai] 炮塔弹药 insert_plan 失败: " .. tostring(err)) end
    return 0
  end
  local n = ammo.n
  if c then n = math.min(n, c.get_item_count(ammo.i)) end
  if n <= 0 then return 0 end
  local moved = e.insert { name = ammo.i, count = n }
  if c and moved > 0 then c.remove_item { name = ammo.i, count = moved } end
  return moved
end

--- 任务里还没放的实体一共要多少个 item（角色缺料时决定手搓/去箱子拿多少）
--- 任务里还没放（pending / missing）的实体一共要哪些物品：{物品 = 件数}
function B.pending_needs(job)
  local out = {}
  for _, e in ipairs(job.entities) do
    if e.status == "pending" or e.status == "missing" then
      for item, n in pairs(B.items_for(e)) do out[item] = (out[item] or 0) + n end
    end
  end
  return out
end

function B.pending_need(job, item)
  local need = 0
  for _, e in ipairs(job.entities) do
    if e.status == "pending" then need = need + (B.items_for(e)[item] or 0) end
  end
  return need
end

---------------------------------------------------------------------------
-- 放置
---------------------------------------------------------------------------

local function queue_meter(job, ent, existing)
  job.meters_pending = job.meters_pending or {}
  job.meters_pending[#job.meters_pending + 1] = {
    name = ent.name, pos = ent.pos, meter = ent.meter, existing = existing,
  }
end

--- 给机械臂套用过滤/多过滤/腐败优先级配置（新建与原地重配共用）
local function configure_inserter(e, ent)
  local ok_all, err_msg, fatal = true, nil, false
  if ent.filters and #ent.filters > 0 then
    local ok, err = pcall(function()
      e.use_filters = true
      if ent.quality then
        local fq = resolve_quality(ent.quality)
        for idx, fname in ipairs(ent.filters) do
          local ok_q = pcall(function()
            e.set_filter(idx, { name = fname, quality = fq, comparator = ent.quality_comparator or "=" })
          end)
          if not ok_q and ent.quality_comparator then error("不能设置品质范围过滤") end
          if not ok_q then e.set_filter(idx, fname) end
        end
      else
        for idx, fname in ipairs(ent.filters) do e.set_filter(idx, fname) end
      end
    end)
    if not ok then
      log("[fai] 机械臂多过滤失败: " .. tostring(err))
      ok_all, err_msg = false, tostring(err)
      fatal = ent.quality_comparator ~= nil
    end
  elseif ent.filter then
    -- 机械臂过滤（2.1.24 实测实体和虚影都能设，白名单；若指定 quality 则优先按品质精确过滤）
    local ok, err = pcall(function()
      e.use_filters = true
      if ent.quality then
        local fq = resolve_quality(ent.quality)
        local ok_q = pcall(function()
          e.set_filter(1, { name = ent.filter, quality = fq, comparator = ent.quality_comparator or "=" })
        end)
        if not ok_q and ent.quality_comparator then error("不能设置品质范围过滤") end
        if not ok_q then e.set_filter(1, ent.filter) end
      else
        e.set_filter(1, ent.filter)
      end
    end)
    if not ok then
      log("[fai] 机械臂过滤失败: " .. tostring(err))
      if ok_all then ok_all, err_msg = false, tostring(err) end
      fatal = fatal or ent.quality_comparator ~= nil
    end
  end
  if ent.spoil_priority then
    local ok, err = pcall(function() e.inserter_spoil_priority = ent.spoil_priority end)
    if not ok then
      log("[fai] 机械臂腐败优先级失败: " .. tostring(err))
      if ok_all then ok_all, err_msg = false, tostring(err) end
    end
  end
  return ok_all, err_msg, fatal
end

--- 原地重配已有 AI 机械臂（绝不碰玩家/非 AI 实体，不新建不拆除）
local function reconfigure_inserter(job, ent, existing, force)
  local proto = prototypes.entity[ent.name]
  if not (proto and proto.type == "inserter") then
    return false, { reason = "reconfigure_not_inserter" }
  end
  if not (existing and existing.valid and existing.force == force) then
    return false, { reason = "reconfigure_target_missing" }
  end
  if not B.is_ai_built(existing) then
    return false, { reason = "human_entity", what = existing.name, at = existing.position }
  end
  local ok, err = configure_inserter(existing, ent)
  if not ok then
    return false, {
      reason = "reconfigure_failed", detail = tostring(err),
      what = existing.name, at = existing.position,
    }
  end
  if job.inserters_reconfigured == nil then job.inserters_reconfigured = 0 end
  job.inserters_reconfigured = job.inserters_reconfigured + 1
  ent.status = "exists"
  return true
end

function B.create(surf, force, ent, mode, job_id)
  local p = {
    name = ent.name, position = ent.pos, direction = ent.dir, force = force,
    raise_built = true, create_build_effect_smoke = false, move_stuck_players = true,
  }
  if mode == "ghost" then
    p.name = "entity-ghost"
    p.inner_name = ent.name
    p.tags = {
      fai_job = job_id,
      fai_bar = ent.bar,
      fai_al = ent.auto_launch,
      fai_rq = ent.req,
      fai_tu = ent.trash_unreq,
      fai_lc = ent.lcond,
      fai_rc = (ent.recipe and ent.quality) and ent.recipe or nil,
      fai_q = ent.quality,
    }
  end
  if ent.ug then p.type = ent.ug end
  if ent.recipe then p.recipe = ent.recipe end
  if ent.in_prio then p.input_priority = ent.in_prio end
  if ent.out_prio then p.output_priority = ent.out_prio end
  local ptype = prototypes.entity[ent.name] and prototypes.entity[ent.name].type
  -- quality 在配方/请求箱/过滤机械臂/物流箱上代表配方/物品/过滤品质，避免误将建筑本体要求为高阶品质
  local item_quality_only = (ent.recipe ~= nil) or (ent.req ~= nil) or (ent.filter ~= nil)
    or (ent.filters ~= nil) or (ent.lcond ~= nil)
    or ptype == "logistic-container" or ptype == "inserter"
  if ent.quality and not item_quality_only then
    local eq = resolve_quality(ent.quality)
    if eq ~= "normal" then p.quality = eq end
  end
  if ent.filter and ptype == "splitter" then p.filter = { name = ent.filter } end
  local original
  if mode ~= "ghost" then
    original = rebuild_origin(surf.find_entity("entity-ghost", ent.pos), force, ent, prototypes.entity[ent.name])
  end
  local e = surf.create_entity(p)
  if not (e and e.valid) then return nil end
  if ent.recipe and ent.quality then
    local rq = resolve_quality(ent.quality)
    if rq ~= "normal" then
      local ok_r, err_r = pcall(function() e.set_recipe(ent.recipe, rq) end)
      if not ok_r then log("[fai] 配方品质设置失败: " .. tostring(err_r)) end
    end
  end
  if ptype == "inserter" then
    local ok, _err, fatal = configure_inserter(e, ent)
    if not ok and fatal then e.destroy(); return nil end
  end
  if e and ent.priority_targets and #ent.priority_targets > 0 then
    local ok, err = pcall(function()
      for idx, tname in ipairs(ent.priority_targets) do e.set_priority_target(idx, tname) end
      if ent.ignore_unprioritized then e.ignore_unprioritised_targets = true end
    end)
    if not ok then log("[fai] 炮塔优先目标设置失败: " .. tostring(err)) end
  end
  if e and (ent.req or ent.trash_unreq) then
    pcall(B.apply_logistic_requests, e, ent.req, ent.trash_unreq, ent.quality)
  end
  if e and ent.lcond then
    pcall(B.apply_logistic_condition, e, ent.lcond, ent.quality)
  end
  if e and ent.gate then
    local ok, res = pcall(B.apply_gate, surf, e, ent.gate)
    if not ok then log("[fai] gate 失败: " .. tostring(res)) end
    if not (ok and res) then
      -- 读的那一格（传送带/储罐）可能还没建：任务结束前再接一次（见 B.retry_gates）
      local job = storage.jobs and storage.jobs[job_id]
      if job then
        job.gates_pending = job.gates_pending or {}
        job.gates_pending[#job.gates_pending + 1] = { name = ent.name, pos = ent.pos, gate = ent.gate }
      end
    end
  end
  if e and ent.circuit_limit then
    local ok, res = pcall(B.apply_circuit_limit, surf, e, ent.circuit_limit)
    if not ok then log("[fai] circuit_limit 失败: " .. tostring(res)) end
    if not (ok and res) then
      local job = storage.jobs and storage.jobs[job_id]
      if job then
        job.circuits_pending = job.circuits_pending or {}
        job.circuits_pending[#job.circuits_pending + 1] = {
          kind = "cl", name = ent.name, pos = ent.pos, cl = ent.circuit_limit,
        }
      end
    end
  end
  if e and ent.circuit then
    local ok, res = pcall(B.apply_circuit, surf, e, ent.circuit)
    if not ok then log("[fai] circuit 失败: " .. tostring(res)) end
    if not (ok and res) then
      local job = storage.jobs and storage.jobs[job_id]
      if job then
        job.circuits_pending = job.circuits_pending or {}
        job.circuits_pending[#job.circuits_pending + 1] = {
          kind = "cc", name = ent.name, pos = ent.pos, cc = ent.circuit,
        }
      end
    end
  end
  if e and ent.meter then
    -- 常量/算术组合器和读数的传送带可能排在后面才建：任务结束时统一接线（见 B.apply_meters）
    local job = storage.jobs and storage.jobs[job_id]
    if job then queue_meter(job, ent, false) end
  end
  if e and ent.quota then
    local job = storage.jobs and storage.jobs[job_id]
    if job then
      job.quotas_pending = job.quotas_pending or {}
      job.quotas_pending[#job.quotas_pending + 1] = { name = ent.name, pos = ent.pos, quota = ent.quota }
    end
  end
  if e and mode ~= "ghost" then B.register_ai_built(e, job_id, original) end
  if not e.valid then return nil end
  if ent.ammo and mode ~= "character" then B.load_ammo(e, ent.ammo, mode) end
  if e.valid and ent.bar and mode ~= "ghost" then B.apply_bar(e, ent.bar) end
  if e.valid and ent.station then pcall(function() e.backer_name = ent.station end) end
  if e.valid and ent.tlim then pcall(function() e.trains_limit = ent.tlim end) end
  if e.valid and ent.auto_launch then pcall(function() e.send_to_orbit_automatically = true end) end
  if e.valid and ent.mo then
    if mode == "ghost" then
      -- 2.1.24 实测：虚影的 insert_plan 能写，机器人建好后接着送插件
      local inv_id = module_inv_id(prototypes.entity[ent.name].type)
      if inv_id then
        local ok, err = pcall(function() e.insert_plan = module_plan(inv_id, ent.mo, nil, ent.module_quality) end)
        if not ok then log("[fai] insert_plan 失败: " .. tostring(err)) end
      end
    elseif mode == "instant" then
      local missing = B.apply_modules(e, ent.mo, all_slots(ent.mo), nil, ent.module_quality)
      if ent.module_quality and next(missing) then
        B.forget(e)
        e.destroy()
        return nil
      end
    end
    -- character：由 character_try 从背包里扣
  end
  return e
end

--- 2.1 信号构造辅助：接受 {type, name} 表或字符串（按虚拟信号/物品/流体原型自动推导类型）
local function make_signal(s)
  if type(s) == "table" and type(s.name) == "string" then
    return { type = s.type or "virtual", name = s.name }
  end
  if type(s) ~= "string" then return nil end
  if prototypes.virtual_signal[s] then return { type = "virtual", name = s } end
  if prototypes.item[s] then return { type = "item", name = s } end
  if prototypes.fluid[s] then return { type = "fluid", name = s } end
  if string.sub(s, 1, 7) == "signal-" then return { type = "virtual", name = s } end
  return { type = "item", name = s }
end

--- 2.1 物流请求箱 / 缓冲箱请求写入（镜像 platform.lua 实测写法，实体和虚影均支持）
function B.apply_logistic_requests(e, req_map, trash_unreq, quality)
  if not (e and e.valid) then return false end
  local q = resolve_quality(quality)
  local ok_any = false
  if type(req_map) == "table" and next(req_map) ~= nil then
    local ok, err = pcall(function()
      local secs = nil
      local ok_s, res_s = pcall(function() return e.get_logistic_sections() end)
      if ok_s and res_s then secs = res_s end
      if not secs then
        local ok_p, rp = pcall(function() return e.get_requester_point() end)
        if ok_p and rp then secs = rp end
      end
      if not secs then error("实体不支持物流请求分组") end
      local sec = (secs.sections and secs.sections[1]) or secs.add_section()
      if not sec then error("无法创建物流请求分组") end
      if sec.filters then
        for i, _ in pairs(sec.filters) do
          pcall(function() sec.clear_slot(i) end)
        end
      end
      local slot = 1
      for _, item in ipairs(util.sorted_keys(req_map)) do
        local cnt = math.floor(tonumber(req_map[item]) or 0)
        if cnt > 0 and prototypes.item[item] then
          local ok_slot = pcall(function()
            sec.set_slot(slot, { value = { type = "item", name = item, quality = q, comparator = "=" }, min = cnt })
          end)
          if not ok_slot then
            sec.set_slot(slot, { value = { name = item, quality = q }, min = cnt })
          end
          slot = slot + 1
        end
      end
    end)
    if ok then
      ok_any = true
    else
      log("[fai] 物流箱请求设置失败: " .. tostring(err))
    end
  end
  if trash_unreq then
    local ok_t, err_t = pcall(function()
      local ok_p, rp = pcall(function() return e.get_requester_point() end)
      if ok_p and rp then
        rp.trash_not_requested = true
      else
        e.trash_not_requested = true
      end
    end)
    if ok_t then
      ok_any = true
    else
      log("[fai] 物流箱 trash_not_requested 设置失败: " .. tostring(err_t))
    end
  end
  return ok_any
end

--- 2.1 机械臂无线物流网限产条件（实体和虚影均支持，无需拉红线；可选品质过滤）
function B.apply_logistic_condition(e, lcond, quality)
  if not (e and e.valid and type(lcond) == "table") then return false end
  local item, cmp, cnt = lcond[1], lcond[2] or "<", tonumber(lcond[3])
  if type(item) ~= "string" or type(cnt) ~= "number" then return false end
  local sig = make_signal(item)
  if not sig then return false end
  local lq = resolve_quality(quality)
  if lq ~= "normal" then
    sig.quality = lq
  end
  local ok, err = pcall(function()
    local cb = e.get_or_create_control_behavior()
    cb.connect_to_logistic_network = true
    cb.logistic_condition = {
      first_signal = sig,
      comparator = cmp,
      constant = math.floor(cnt),
    }
  end)
  if not ok then log("[fai] 无线物流条件设置失败: " .. tostring(err)) end
  return ok
end

--- 电路启用条件：红线接到 gate 格上的实体（实体或虚影都行），
--- 传送带（持续读取该格）→ 物品 ≥ n 才启用；储罐（自动输出内容）→ 流体 > n 才启用；
--- 指令平台 → 机器人统计信号（支持 X 空闲物流 / Y 总物流 / Z 空闲建设 / T 总建设）；
--- 箱子（自动输出内容）→ 物品 < n；组合器 → 输出信号按条件启用；
--- 核反应堆/加热塔（2.1 原生读温度）→ 温度信号 < n（默认 600℃）才喂 1 根燃料棒。
--- 虚影也能接线和设条件，机器人建成时保留（2.1.24 实测：虚影储罐 ↔ 虚影泵，revive 后条件和连线都在）。
--- 找不到可读的实体返回 false。
local GATE_SOURCES = {
  ["transport-belt"] = true, ["storage-tank"] = true, ["roboport"] = true,
  ["container"] = true, ["logistic-container"] = true, ["reactor"] = true, ["nuclear-reactor"] = true,
  ["arithmetic-combinator"] = true, ["decider-combinator"] = true, ["constant-combinator"] = true,
}
local COMBINATOR_TYPES = { ["arithmetic-combinator"] = true, ["decider-combinator"] = true }
local CIRCUIT_CONSUMERS = { ["train-stop"] = true, ["inserter"] = true, ["pump"] = true, ["transport-belt"] = true }

--- 箱子限格（满了机械臂放不进，带子回压）
function B.apply_bar(e, n)
  local inv = e.get_inventory(defines.inventory.chest)
  if inv and inv.supports_bar() then inv.set_bar(n + 1) end
end

local function gate_source(surf, force, gx, gy)
  for _, t in pairs(surf.find_entities_filtered { position = { gx, gy }, force = force }) do
    local ty = t.type == "entity-ghost" and t.ghost_type or t.type
    if GATE_SOURCES[ty] then return t, ty end
  end
  return nil
end

local function find_circuit_target(surf, force, wx, wy, self_ent)
  for _, t in pairs(surf.find_entities_filtered { position = { wx, wy }, force = force }) do
    if t.valid and t ~= self_ent then
      local ty = t.type == "entity-ghost" and t.ghost_type or t.type
      if not IGNORE_TYPES[ty] and not NATURAL_TYPES[ty] and ty ~= "character" then
        return t, ty
      end
    end
  end
  return nil, nil
end

local function wire_connector_for(ty, color, side)
  local W = defines.wire_connector_id
  local is_green = (color == "green")
  if COMBINATOR_TYPES[ty] then
    if side == "out" then
      return is_green and W.combinator_output_green or W.combinator_output_red
    end
    return is_green and W.combinator_input_green or W.combinator_input_red
  end
  return is_green and W.circuit_green or W.circuit_red
end

local function connect_circuit_pair(a, ta, b, tb, color, a_side, b_side)
  local sa, sb = a_side, b_side
  if COMBINATOR_TYPES[ta] and not sa then
    if CIRCUIT_CONSUMERS[tb] then sa = "out" else sa = "in" end
  end
  if COMBINATOR_TYPES[tb] and not sb then
    if CIRCUIT_CONSUMERS[ta] or COMBINATOR_TYPES[ta] then sb = "out" else sb = "in" end
  end
  local ca = wire_connector_for(ta, color, sa)
  local cb = wire_connector_for(tb, color, sb)
  local ok, err = pcall(function()
    local wa = a.get_wire_connector(ca, true)
    local wb = b.get_wire_connector(cb, true)
    if not (wa and wb) then error("缺少电路接线端") end
    wa.connect_to(wb, false)
  end)
  if not ok then log("[fai] 电路连线失败: " .. tostring(err)) end
  return ok
end

local function configure_roboport_signal(rcb, sig, stat)
  rcb.read_robot_stats = true
  local sid = make_signal(sig) or { type = "virtual", name = sig }
  local sname = sid.name
  if stat == "available_logistic" or (stat == nil and sname == "signal-X") then
    pcall(function() rcb.available_logistic_output_signal = sid end)
  elseif stat == "available_construction" or (stat == nil and sname == "signal-Z") then
    pcall(function() rcb.available_construction_output_signal = sid end)
  elseif stat == "total_construction" or (stat == nil and sname == "signal-T") then
    pcall(function() rcb.total_construction_output_signal = sid end)
  else
    pcall(function() rcb.total_logistic_output_signal = sid end)
  end
end

function B.apply_gate(surf, e, gate)
  local gx, gy, sig, n, cmp, stat = gate[1], gate[2], gate[3], gate[4], gate[5], gate[6]
  local src, ty = gate_source(surf, e.force, gx, gy)
  if not src then return false end
  local cond
  local ety = e.type == "entity-ghost" and e.ghost_type or e.type
  if ty == "transport-belt" then
    local bcb = src.get_or_create_control_behavior()
    bcb.read_contents = true
    bcb.read_contents_mode = defines.control_behavior.transport_belt.content_read_mode.hold
    cond = { first_signal = { type = "item", name = sig }, comparator = cmp or "≥", constant = n }
  elseif ty == "roboport" then
    -- 指令平台读机器人统计：默认 Y=总物流、X=空闲物流、Z=空闲建设、T=总建设，亦可由 gate[6] 指定统计项
    local rcb = src.get_or_create_control_behavior()
    configure_roboport_signal(rcb, sig, stat)
    cond = { first_signal = { type = "virtual", name = sig }, comparator = cmp or "<", constant = n }
    -- 2.1.24 实测：快速机械臂一次抓好几个、信号晚一拍，10 个的条件进了 12 个；一次只抓 1 个
    if ety == "inserter" then pcall(function() e.inserter_stack_size_override = 1 end) end
  elseif ty == "reactor" or ty == "nuclear-reactor" then
    -- 核反应堆 / 加热塔读温度（2.1 原生支持）：温度 < n（默认 600℃）才喂 1 根燃料棒，避免满温空烧
    local rcb = src.get_or_create_control_behavior()
    pcall(function()
      rcb.read_temperature = true
      rcb.temperature_signal = { type = "virtual", name = sig }
    end)
    cond = { first_signal = { type = "virtual", name = sig }, comparator = cmp or "<", constant = n }
    if ety == "inserter" then pcall(function() e.inserter_stack_size_override = 1 end) end
  elseif ty == "container" or ty == "logistic-container" then
    -- 箱子接上线就输出内容：箱子里件数 < n 才启用（补给站按件数收）；一次只抓 1 个，件数准
    if ty == "logistic-container" then
      pcall(function() src.get_or_create_control_behavior().read_contents = true end)
    end
    cond = { first_signal = { type = "item", name = sig }, comparator = cmp or "<", constant = n }
    if ety == "inserter" then pcall(function() e.inserter_stack_size_override = 1 end) end
  elseif COMBINATOR_TYPES[ty] or ty == "constant-combinator" then
    cond = { first_signal = make_signal(sig), comparator = cmp or "<", constant = n }
    if ety == "inserter" then pcall(function() e.inserter_stack_size_override = 1 end) end
  else
    cond = { first_signal = { type = "fluid", name = sig }, comparator = cmp or ">", constant = n }
  end
  local wired = connect_circuit_pair(e, ety, src, ty, "red", nil, COMBINATOR_TYPES[ty] and "out" or nil)
  if not wired then return false end
  local icb = e.get_or_create_control_behavior()
  icb.circuit_enable_disable = true
  icb.circuit_condition = cond
  return true
end

--- 通用电路限位（ent.cl）：火车站绑定动态 trains_limit_signal；机械臂/泵/带走 B.apply_gate
function B.apply_circuit_limit(surf, e, cl)
  if not (e and e.valid and type(cl) == "table") then return false end
  local ety = e.type == "entity-ghost" and e.ghost_type or e.type
  if ety == "train-stop" then
    local cx, cy, sig = cl[1], cl[2], cl[3]
    local src, sty = find_circuit_target(surf, e.force, cx, cy, e)
    if not src then return false end
    if not connect_circuit_pair(e, ety, src, sty, "red", nil, COMBINATOR_TYPES[sty] and "out" or nil) then
      return false
    end
    local ok, err = pcall(function()
      local cb = e.get_or_create_control_behavior()
      cb.set_trains_limit = true
      cb.trains_limit_signal = make_signal(sig)
    end)
    if not ok then log("[fai] 火车站动态限车设置失败: " .. tostring(err)) end
    return ok
  end
  return B.apply_gate(surf, e, cl)
end

--- 扩展电路配置（ent.cc）：支持指令平台机器人统计、火车站动态限车、算术/判断/常量组合器参数、箱子读数、机械臂电路条件及红绿连线
function B.apply_circuit(surf, e, opts)
  if not (e and e.valid and type(opts) == "table") then return false end
  local ety = e.type == "entity-ghost" and e.ghost_type or e.type
  local ok_cb, err_cb = pcall(function()
    local cb = e.get_or_create_control_behavior()
    if ety == "roboport" then
      if opts.read_robot_stats then cb.read_robot_stats = true end
      if opts.available_logistic_output_signal or opts.avail_log then
        cb.available_logistic_output_signal = make_signal(opts.available_logistic_output_signal or opts.avail_log)
      end
      if opts.total_logistic_output_signal or opts.total_log then
        cb.total_logistic_output_signal = make_signal(opts.total_logistic_output_signal or opts.total_log)
      end
      if opts.available_construction_output_signal or opts.avail_con then
        cb.available_construction_output_signal = make_signal(opts.available_construction_output_signal or opts.avail_con)
      end
      if opts.total_construction_output_signal or opts.total_con then
        cb.total_construction_output_signal = make_signal(opts.total_construction_output_signal or opts.total_con)
      end
      if opts.read_logistics then
        pcall(function() cb.read_items_mode = defines.control_behavior.roboport.read_items_mode.logistics end)
      end
    elseif ety == "train-stop" then
      if opts.set_trains_limit then cb.set_trains_limit = true end
      if opts.trains_limit_signal then cb.trains_limit_signal = make_signal(opts.trains_limit_signal) end
      if opts.read_from_train then cb.read_from_train = true end
      if opts.read_trains_count then cb.read_trains_count = true end
      if opts.trains_count_signal then cb.trains_count_signal = make_signal(opts.trains_count_signal) end
      if opts.send_to_train ~= nil then cb.send_to_train = opts.send_to_train and true or false end
    elseif ety == "arithmetic-combinator" then
      local ac = type(opts.arithmetic_conditions) == "table" and opts.arithmetic_conditions or opts
      local op = ac.operation or ac.op
      if op then
        local par = {
          operation = op,
          output_signal = make_signal(ac.output_signal),
        }
        if ac.first_signal then
          par.first_signal = make_signal(ac.first_signal)
        elseif type(ac.first_constant) == "number" then
          par.first_constant = math.floor(ac.first_constant)
        end
        if ac.second_signal then
          par.second_signal = make_signal(ac.second_signal)
        elseif type(ac.second_constant) == "number" then
          par.second_constant = math.floor(ac.second_constant)
        end
        cb.parameters = par
      end
    elseif ety == "decider-combinator" then
      local dc = type(opts.decider_conditions) == "table" and opts.decider_conditions or opts
      if type(dc.conditions) == "table" and type(dc.outputs) == "table" then
        local conds, outs = {}, {}
        for _, citem in ipairs(dc.conditions) do
          if type(citem) == "table" then
            local cp = {}
            for k, v in pairs(citem) do cp[k] = v end
            if cp.first_signal then cp.first_signal = make_signal(cp.first_signal) end
            if cp.second_signal then cp.second_signal = make_signal(cp.second_signal) end
            conds[#conds + 1] = cp
          end
        end
        for _, oitem in ipairs(dc.outputs) do
          if type(oitem) == "table" then
            local op_out = {}
            for k, v in pairs(oitem) do op_out[k] = v end
            if op_out.signal then op_out.signal = make_signal(op_out.signal) end
            outs[#outs + 1] = op_out
          end
        end
        cb.parameters = { conditions = conds, outputs = outs }
      end
    elseif ety == "constant-combinator" then
      if type(opts.signals) == "table" then
        local sec = cb.get_section(1) or cb.add_section()
        if sec then
          if sec.filters then
            for i, _ in pairs(sec.filters) do
              pcall(function() sec.clear_slot(i) end)
            end
          end
          local slot = 1
          for _, sname in ipairs(util.sorted_keys(opts.signals)) do
            local val = tonumber(opts.signals[sname])
            local sid = make_signal(sname)
            if val and sid then
              sec.set_slot(slot, { value = { type = sid.type, name = sid.name, quality = "normal" }, min = math.floor(val) })
              slot = slot + 1
            end
          end
        end
      end
    elseif ety == "container" or ety == "logistic-container" then
      if opts.read_contents then cb.read_contents = true end
    end
    -- 通用启用条件（机械臂 / 泵 / 传送带 / 火车站）
    local cond_cfg = type(opts.condition) == "table" and opts.condition or nil
    if cond_cfg then
      cb.circuit_enable_disable = true
      local cdef = {
        first_signal = make_signal(cond_cfg.first_signal or cond_cfg.signal),
        comparator = cond_cfg.comparator or "<",
      }
      if cond_cfg.second_signal then
        cdef.second_signal = make_signal(cond_cfg.second_signal)
      elseif type(cond_cfg.constant) == "number" then
        cdef.constant = math.floor(cond_cfg.constant)
      end
      cb.circuit_condition = cdef
    elseif opts.signal and type(opts.constant) == "number" then
      cb.circuit_enable_disable = true
      cb.circuit_condition = {
        first_signal = make_signal(opts.signal),
        comparator = opts.comparator or "<",
        constant = math.floor(opts.constant),
      }
    end
    if ety == "inserter" and type(opts.stack_size) == "number" then
      pcall(function() e.inserter_stack_size_override = math.floor(opts.stack_size) end)
    end
  end)
  if not ok_cb then log("[fai] 电路行为配置失败: " .. tostring(err_cb)) end

  -- 接线：支持 opts.src = {x, y} 与 opts.wires = { {x, y}, ... }（缺对端实体或连线失败时返回 false 交给 retry_circuits）
  local color = opts.wire or "red"
  local all_wired = true
  if type(opts.src) == "table" and type(opts.src[1]) == "number" and type(opts.src[2]) == "number" then
    local tgt, tty = find_circuit_target(surf, e.force, opts.src[1], opts.src[2], e)
    if tgt then
      if tty == "roboport" and opts.signal then
        pcall(function() configure_roboport_signal(tgt.get_or_create_control_behavior(), opts.signal, opts.stat) end)
      end
      if not connect_circuit_pair(e, ety, tgt, tty, color, opts.src_end, opts.dst_end) then
        all_wired = false
      end
    else
      all_wired = false
    end
  end
  if type(opts.wires) == "table" then
    for _, t in ipairs(opts.wires) do
      if type(t) == "table" then
        local wx = t[1] or t.x
        local wy = t[2] or t.y
        if type(wx) == "number" and type(wy) == "number" then
          local tgt, tty = find_circuit_target(surf, e.force, wx, wy, e)
          if tgt then
            if not connect_circuit_pair(e, ety, tgt, tty, t.wire or color, t.from or opts.src_end, t.to or opts.dst_end) then
              all_wired = false
            end
          else
            all_wired = false
          end
        end
      end
    end
  end
  return ok_cb and all_wired
end

--- 任务结束前补接没接上的扩展电路（cl / cc）；仍接不上的记进 job.circuit_failed
function B.retry_circuits(job)
  local pend = job.circuits_pending
  if not pend or #pend == 0 then return end
  job.circuits_pending = nil
  local surf = game.get_surface(job.surface)
  local force = game.forces[job.force]
  if not (surf and force) then return end
  for _, c in ipairs(pend) do
    local e = surf.find_entities_filtered { position = c.pos, name = c.name, force = force, limit = 1 }[1]
      or surf.find_entities_filtered { position = c.pos, ghost_name = c.name, force = force, limit = 1 }[1]
    local ok, res = false, false
    if e then
      if c.kind == "cl" then
        ok, res = pcall(B.apply_circuit_limit, surf, e, c.cl)
      else
        ok, res = pcall(B.apply_circuit, surf, e, c.cc)
      end
    end
    if not (ok and res) then
      job.circuit_failed = job.circuit_failed or {}
      job.circuit_failed[#job.circuit_failed + 1] = { name = c.name, x = c.pos.x, y = c.pos.y, kind = c.kind }
    end
  end
end

--- 任务结束前补接没接上的电路条件；仍接不上的记进 job.gate_failed（会出现在任务结果里）
function B.retry_gates(job)
  local pend = job.gates_pending
  if not pend or #pend == 0 then return end
  job.gates_pending = nil
  local surf = game.get_surface(job.surface)
  local force = game.forces[job.force]
  if not (surf and force) then return end
  for _, g in ipairs(pend) do
    local e = surf.find_entities_filtered { position = g.pos, name = g.name, force = force, limit = 1 }[1]
      or surf.find_entities_filtered { position = g.pos, ghost_name = g.name, force = force, limit = 1 }[1]
    local ok, res = false, false
    if e then ok, res = pcall(B.apply_gate, surf, e, g.gate) end
    if not (ok and res) then
      job.gate_failed = job.gate_failed or {}
      job.gate_failed[#job.gate_failed + 1] = { name = g.name, x = g.pos.x, y = g.pos.y, src = { g.gate[1], g.gate[2] } }
    end
  end
end

--- 出口限速（令牌桶）：判断组合器 D 当累加器，常量组合器 C 每 tick 加 inc，传送带 b 按脉冲读进入的物品，
--- 算术组合器 A 把物品数乘 -s 扣掉；四个实体用红线接成一个网络（D、A 的输入输出端各自短接）。
--- 桶 T < cap 时 D 原样输出（累加），到 cap 清零（堵住时不攒额度）；T > 0 时传送带才动。
--- 长期平均放行 inc*60/s 件每秒。虚影也照样设（2.1.24 实测虚影可接线、设条件）。找不到实体返回 false 和原因。
local function find_at(surf, force, pos, name, ty)
  for _, t in pairs(surf.find_entities_filtered { position = pos, force = force }) do
    local n = t.type == "entity-ghost" and t.ghost_name or t.name
    local tt = t.type == "entity-ghost" and t.ghost_type or t.type
    if (name and n == name) or (ty and tt == ty) then return t end
  end
  return nil
end

function B.apply_meter(surf, d, mt)
  local force = d.force
  local belt = find_at(surf, force, { mt.b[1], mt.b[2] }, nil, "transport-belt")
  local c = find_at(surf, force, { mt.c[1], mt.c[2] }, "constant-combinator")
  local a = find_at(surf, force, { mt.a[1], mt.a[2] }, "arithmetic-combinator")
  if not (belt and c and a) then
    return false, "缺 " .. (belt and "" or "传送带 ") .. (c and "" or "常量组合器 ") .. (a and "" or "算术组合器")
  end
  for _, entity in ipairs({belt, c, a, d}) do
    local owned = entity.type == "entity-ghost" and entity.tags and entity.tags.fai_job ~= nil
      or B.is_ai_built(entity)
    if not owned then return false, "限速器只能连接 AI 建筑" end
  end
  local T = { type = "virtual", name = "signal-T" }
  local cs = c.get_or_create_control_behavior()
  local sec = cs.get_section(1) or cs.add_section()
  sec.set_slot(1, { value = { type = "virtual", name = "signal-T", quality = "normal" }, min = mt.inc })
  d.get_or_create_control_behavior().parameters = {
    conditions = { { first_signal = T, comparator = "<", constant = mt.cap } },
    outputs = { { signal = T, copy_count_from_input = true } },
  }
  a.get_or_create_control_behavior().parameters = {
    first_signal = { type = "item", name = mt.i }, second_constant = -mt.s, operation = "*", output_signal = T,
  }
  local W = defines.wire_connector_id
  local function wire(x, xi, y, yi) x.get_wire_connector(xi, true).connect_to(y.get_wire_connector(yi, true), false) end
  wire(d, W.combinator_input_red, d, W.combinator_output_red)
  wire(a, W.combinator_input_red, a, W.combinator_output_red)
  wire(d, W.combinator_input_red, a, W.combinator_input_red)
  wire(c, W.circuit_red, a, W.combinator_input_red)
  wire(belt, W.circuit_red, d, W.combinator_input_red)
  local bcb = belt.get_or_create_control_behavior()
  bcb.read_contents = true
  bcb.read_contents_mode = defines.control_behavior.transport_belt.content_read_mode.pulse
  bcb.circuit_enable_disable = true
  bcb.circuit_condition = { first_signal = T, comparator = ">", constant = 0 }
  return true
end

--- 任务结束前给本任务建的限速器接线；接不上的记进 job.meter_failed（会出现在任务结果里）
function B.apply_meters(job)
  local pend = job.meters_pending
  if not pend or #pend == 0 then return end
  job.meters_pending = nil
  local surf = game.get_surface(job.surface)
  local force = game.forces[job.force]
  if not (surf and force) then return end
  for _, m in ipairs(pend) do
    local d = find_at(surf, force, m.pos, m.name)
    local ok, res, why = false, false, "判断组合器不在"
    if d then ok, res, why = pcall(B.apply_meter, surf, d, m.meter) end
    if not (ok and res) then
      job.meter_failed = job.meter_failed or {}
      job.meter_failed[#job.meter_failed + 1] = { x = m.pos.x, y = m.pos.y, reason = tostring(ok and why or res) }
    elseif m.existing then
      job.meters_reconfigured = job.meters_reconfigured + 1
    end
  end
end

--- 定额放行：产线里的机械臂（gates）和判断组合器 D、常量组合器 C 用红线接成一个网络（按 w 里的边接）。
--- D 当计数器（输入输出短接，条件 物品 > 0 时原样输出物品），出料机械臂（reads）按脉冲读手上的物品，
--- C 给 signal-G = 定额；每个机械臂的条件是 物品计数 < G。出料机械臂一次只抓 1 个（计数准）。
--- 2.1.24 实测（q1.lua）：定额 7，带上正好 7 个，之后机械臂停在 disabled_by_control_behavior。
local QUOTA_G = { type = "virtual", name = "signal-G" }

local function quota_node(surf, force, p)
  for _, t in pairs(surf.find_entities_filtered { position = { p[1], p[2] }, force = force }) do
    local ty = t.type == "entity-ghost" and t.ghost_type or t.type
    if ty == "inserter" or ty == "decider-combinator" or ty == "constant-combinator" then return t, ty end
  end
  return nil
end

local function set_const(c, g)
  local cs = c.get_or_create_control_behavior()
  local sec = cs.get_section(1) or cs.add_section()
  sec.set_slot(1, { value = { type = "virtual", name = "signal-G", quality = "normal" }, min = g })
end

function B.apply_quota(surf, d, q)
  local force = d.force
  local W = defines.wire_connector_id
  local I = { type = "item", name = q.i }
  local c = find_at(surf, force, { q.c[1], q.c[2] }, "constant-combinator")
  if not c then return false, "缺常量组合器" end
  for _, e in ipairs(q.w) do
    local a, ta = quota_node(surf, force, e[1])
    local b, tb = quota_node(surf, force, e[2])
    if not (a and b) then
      return false, "红线一端没有实体 (" .. e[1][1] .. "," .. e[1][2] .. ")-(" .. e[2][1] .. "," .. e[2][2] .. ")"
    end
    local ca = ta == "decider-combinator" and W.combinator_input_red or W.circuit_red
    local cb = tb == "decider-combinator" and W.combinator_input_red or W.circuit_red
    a.get_wire_connector(ca, true).connect_to(b.get_wire_connector(cb, true), false)
  end
  d.get_wire_connector(W.combinator_input_red, true).connect_to(d.get_wire_connector(W.combinator_output_red, true), false)
  d.get_or_create_control_behavior().parameters = {
    conditions = { { first_signal = I, comparator = ">", constant = 0 } },
    outputs = { { signal = I, copy_count_from_input = true } },
  }
  set_const(c, q.g)
  local reads = {}
  for _, p in ipairs(q.reads) do reads[p[1] .. "," .. p[2]] = true end
  for _, p in ipairs(q.gates) do
    local e = quota_node(surf, force, p)
    if not e then return false, "缺机械臂 (" .. p[1] .. "," .. p[2] .. ")" end
    local cb = e.get_or_create_control_behavior()
    cb.circuit_enable_disable = true
    cb.circuit_condition = { first_signal = I, comparator = "<", second_signal = QUOTA_G }
    if reads[p[1] .. "," .. p[2]] then
      cb.circuit_read_hand_contents = true
      cb.circuit_hand_read_mode = defines.control_behavior.inserter.hand_read_mode.pulse
      pcall(function() e.inserter_stack_size_override = 1 end)
    end
  end
  return true
end

function B.apply_quotas(job)
  local pend = job.quotas_pending
  if not pend or #pend == 0 then return end
  job.quotas_pending = nil
  local surf = game.get_surface(job.surface)
  local force = game.forces[job.force]
  if not (surf and force) then return end
  for _, m in ipairs(pend) do
    local d = find_at(surf, force, m.pos, m.name)
    local ok, res, why = false, false, "判断组合器不在"
    if d then ok, res, why = pcall(B.apply_quota, surf, d, m.quota) end
    if not (ok and res) then
      job.quota_failed = job.quota_failed or {}
      job.quota_failed[#job.quota_failed + 1] = { x = m.pos.x, y = m.pos.y, reason = tostring(ok and why or res) }
    end
  end
end

--- 定额常量组合器所在网络：返回 (常量组合器, 已放行件数, 现在的定额)
local function quota_read(surf, cpos, item)
  local c = find_at(surf, nil, { cpos[1], cpos[2] }, "constant-combinator")
  if not c then return nil end
  local g = 0
  local cs = c.get_control_behavior()
  local sec = cs and cs.get_section(1)
  local slot = sec and sec.get_slot(1)
  if slot and slot.min then g = slot.min end
  local passed = nil
  local net = c.get_circuit_network(defines.wire_connector_id.circuit_red)
  if net then passed = net.get_signal({ type = "item", name = item }) end
  return c, passed, g
end

--- 加定额：{c={x,y}, i=物品, n=件数, surface}
function B.quota_add(a)
  local ok, surf = pcall(util.surface, a.surface)
  if not ok or not surf then return { ok = false, reason = "没有地表" } end
  local c, passed, g = quota_read(surf, a.c, a.i)
  if not c then return { ok = false, reason = "常量组合器不在" } end
  g = g + math.floor(a.n or 0)
  set_const(c, g)
  return { ok = true, g = g, passed = passed }
end

--- Native retry-safe quota update: never apply a second delta after losing a reply.
function B.quota_cas(a)
  local ok, surf = pcall(util.surface, a.surface)
  if not ok or not surf then return { ok = false, reason = "no_surface" } end
  if type(a.c) ~= "table" or type(a.i) ~= "string" then return { ok = false, reason = "invalid_quota" } end
  local expected, target = a.expected, a.target
  local valid = function(n)
    return type(n) == "number" and n >= -2147483648 and n <= 2147483647 and n == math.floor(n)
  end
  if not valid(expected) or not valid(target) then return { ok = false, reason = "invalid_grant" } end
  local c, passed, g = quota_read(surf, a.c, a.i)
  if not c or c.force ~= util.force() or not B.is_ai_built(c) then
    return { ok = false, reason = "quota_not_ai_owned" }
  end
  if g == target then return { ok = true, g = g, passed = passed } end
  if g ~= expected then return { ok = false, reason = "grant_changed", g = g, passed = passed } end
  set_const(c, target)
  return { ok = true, g = target, passed = passed }
end

--- 查定额：{list={{c={x,y}, i=物品}, ...}, surface}
function B.quota_status(a)
  local ok, surf = pcall(util.surface, a.surface)
  if not ok then surf = nil end
  local out = {}
  for k, q in ipairs(a.list or {}) do
    local c, passed, g = nil, nil, nil
    if surf then c, passed, g = quota_read(surf, q.c, q.i) end
    out[k] = c and { ok = true, g = g, passed = passed } or { ok = false }
  end
  return { list = out }
end

--- 清理自然障碍：instant 直接移除，ghost 标记拆除；character 由角色去挖
---------------------------------------------------------------------------
-- 在位升级：同一位置、同一快速替换组、同样大小，旧档换新档（保留配方、物品、电路线和条件）
---------------------------------------------------------------------------

--- 返回 "ok", 旧实体 / "exists" / "conflict", 原因
function B.classify_upgrade(surf, force, ent, mode)
  local old = surf.find_entities_filtered { position = ent.pos, name = ent.up, force = force, limit = 1 }[1]
  if not old then
    local now = surf.find_entities_filtered { position = ent.pos, name = ent.name, force = force, limit = 1 }[1]
    if now then return "exists" end
    local g = surf.find_entities_filtered { position = ent.pos, ghost_name = ent.up, force = force, limit = 1 }[1]
    if g then return "conflict", { reason = "ghost_pending", what = ent.up } end
    return "conflict", { reason = "missing", what = ent.up }
  end
  if not B.is_ai_built(old) then return "conflict", { reason = "human_entity", what = old.name, at = old.position } end
  local po, pn = old.prototype, prototypes.entity[ent.name]
  if po.fast_replaceable_group == nil or po.fast_replaceable_group ~= pn.fast_replaceable_group
      or po.tile_width ~= pn.tile_width or po.tile_height ~= pn.tile_height then
    return "conflict", { reason = "not_replaceable", what = old.name }
  end
  if mode == "ghost" and old.to_be_upgraded() then
    local t = old.get_upgrade_target()
    if t and t.name == ent.name then return "exists" end
  end
  return "ok", old
end

--- 换掉 old；ghost 模式只标记升级（机器人去换），返回新实体或 true，失败返回 nil
function B.upgrade_one(surf, force, ent, old, mode, job_id, character)
  if mode == "ghost" then
    local ok = old.order_upgrade { target = ent.name, force = force }
    if ok then
      -- 旧存档（这个表出现之前开的局、模组版本没变时不会重跑 init）里可能还没有这个表
      storage.ai_upgrade = storage.ai_upgrade or {}
      storage.ai_upgrade[pos_key(surf.index, ent.name, old.position)] = job_id
    end
    return ok or nil
  end
  local p = {
    name = ent.name, position = old.position, direction = old.direction, force = force,
    fast_replace = true, spill = false, raise_built = true, create_build_effect_smoke = false,
  }
  if old.type == "underground-belt" then p.type = old.belt_to_ground_type end
  if character then p.character = character end
  local un = old.unit_number
  B.forget(old)
  local e = surf.create_entity(p)
  if old.valid then
    -- 2.1.24 实测：create_entity 不查碰撞，替换没成功时新实体会和旧的叠在一起，必须撤掉
    if e and e.valid then e.destroy() end
    B.register_ai_built(old, job_id)
    return nil
  end
  if e then B.register_ai_built(e, job_id) end
  return e
end

function B.clear_naturals(naturals, mode, force)
  for _, n in ipairs(naturals) do
    if n.valid then
      if mode == "instant" then
        n.destroy { raise_destroy = true }
      elseif mode == "ghost" then
        if not n.to_be_deconstructed() then n.order_deconstruction(force) end
      end
    end
  end
end

---------------------------------------------------------------------------
-- 任务
---------------------------------------------------------------------------

local function job_of(id)
  local job = storage.jobs[tonumber(id) or id]
  if not job then error("找不到任务 " .. tostring(id)) end
  return job
end

local function ensure_active_index()
  local jobs = storage.jobs
  if not jobs then return nil, nil end
  local auto = jobs._active_auto
  local ch = jobs._active_char
  if auto == nil or ch == nil then
    auto, ch = {}, {}
    for _, id in ipairs(storage.job_order or {}) do
      local job = jobs[id]
      if job and job.state == "running" then
        if job.mode == "character" then ch[id] = true else auto[id] = true end
      end
    end
    jobs._active_auto = auto
    jobs._active_char = ch
  end
  return auto, ch
end

local function track_job_state(job)
  if not (job and storage.jobs) then return end
  local auto, ch = ensure_active_index()
  if not auto then return end
  if job.state == "running" then
    if job.mode == "character" then
      ch[job.id] = true
      auto[job.id] = nil
    else
      auto[job.id] = true
      ch[job.id] = nil
    end
  else
    auto[job.id] = nil
    ch[job.id] = nil
  end
end

local function finish(job, state)
  B.retry_gates(job)
  B.retry_circuits(job)
  B.apply_meters(job)
  B.apply_quotas(job)
  job.state = state
  job.finished_tick = game.tick
  job.final_counts = nil
  track_job_state(job)
  local summary = B.summary(job)
  local etype = "job_done"
  if state == "blocked" then etype = "job_blocked" elseif state == "failed" then etype = "job_failed" end
  Q.push(etype, summary, { prio = Q.PRIO_NORMAL })
end

function B.fail_job(job, reason)
  if not job or job.state ~= "running" then return end
  if reason and #job.conflicts < 40 then
    job.conflicts[#job.conflicts + 1] = { name = job.label or "job", x = 0, y = 0, reason = tostring(reason) }
  end
  finish(job, "failed")
end

function B.summary(job, verbose)
  local counts = {}
  if job.state ~= "running" and job.final_counts then
    for k, v in pairs(job.final_counts) do counts[k] = v end
  else
    for _, e in ipairs(job.entities) do counts[e.status] = (counts[e.status] or 0) + 1 end
    if job.state ~= "running" then
      local saved = {}
      for k, v in pairs(counts) do saved[k] = v end
      job.final_counts = saved
    end
  end
  local s = {
    id = job.id, label = job.label, mode = job.mode, state = job.state, agent = job.agent_id,
    total = #job.entities, counts = counts,
    missing = next(job.missing) and job.missing or nil,
    module_requests = job.module_requests,
    conflicts = #job.conflicts > 0 and #job.conflicts or nil,
    gate_failed = job.gate_failed,
    circuit_failed = job.circuit_failed,
    meter_failed = job.meter_failed,
    meters_reconfigured = job.meters_reconfigured,
    inserters_reconfigured = job.inserters_reconfigured,
    quota_failed = job.quota_failed,
  }
  if verbose then
    s.conflict_list = job.conflicts
    s.created_tick = job.created_tick
    s.finished_tick = job.finished_tick
  end
  return s
end

--- 预检：统计每个实体的可放置性，不建造
--- 角色模式免材料（Mod 设置 fai-free-materials）：缺的物品直接补进角色背包，角色照样走过去亲手放
local function free_materials()
  return storage.config and storage.config.free_materials == true
end

local function free_stock(c, item, n, quality)
  if not free_materials() or not (c and c.valid) or not prototypes.item[item] then return end
  local have = c.get_item_count(quality and { name = item, quality = quality } or item)
  if have < n then pcall(function() c.insert { name = item, count = n - have, quality = quality } end) end
end
B.free_materials = free_materials

local function preflight(surf, force, entities, mode, margin, agent_entity, remove_ai, agent_units, verify_owned)
  local stat = { ok = 0, exists = 0, clearable = 0, conflict = 0, self_block = 0, player_block = 0 }
  if verify_owned then stat.owned_exists = 0 end
  local conflicts = {}
  local need = {}
  local existed = {}
  for i, ent in ipairs(entities) do
    local st, info
    local todo = nil
    if ent.fill then
      local e2
      st, e2, todo = B.classify_fill(surf, force, ent)
      if st == "conflict" then info = e2 end
    elseif ent.up then
      st, info = B.classify_upgrade(surf, force, ent, mode)
    else
      st, info = B.classify(surf, force, ent, mode, margin, remove_ai, agent_units)
    end
    stat[st] = (stat[st] or 0) + 1
    if st == "conflict" then
      if #conflicts < 40 then
        conflicts[#conflicts + 1] = { i = i, name = ent.name, x = ent.pos.x, y = ent.pos.y, reason = info.reason, what = info.what, at = info.at, dir = info.dir }
      end
    elseif st == "exists" then
      existed[i] = true
      if verify_owned and info and info.valid and B.is_ai_built(info) then
        stat.owned_exists = stat.owned_exists + 1
      end
    else
      for item, n in pairs(B.items_for(ent, todo)) do need[item] = (need[item] or 0) + n end
    end
  end
  local missing = nil
  if agent_entity and agent_entity.valid and not free_materials() then
    for item, n in pairs(need) do
      local have = agent_entity.get_item_count(item)
      if have < n then
        missing = missing or {}
        missing[item] = n - have
      end
    end
  end
  return stat, conflicts, need, missing, existed
end

--- 大批量在位升级的分片预检：每 tick 只分类 budget 个实体，全部无冲突后才进入施工阶段，
--- 既保持 atomic 语义（有冲突则一个也不换），又避免一次同步预检造成长时间 game stop。
local function preflight_upgrade_chunk(surf, force, job, budget)
  local st = job.preflight_state
  local n = #job.entities
  while budget > 0 and job.cursor <= n do
    local i = job.cursor
    local ent = job.entities[i]
    job.cursor = i + 1
    budget = budget - 1
    local res, info = B.classify_upgrade(surf, force, ent, job.mode)
    st.stat[res] = (st.stat[res] or 0) + 1
    if res == "conflict" then
      if #st.conflicts < 40 then
        st.conflicts[#st.conflicts + 1] = {
          i = i, name = ent.name, x = ent.pos.x, y = ent.pos.y,
          reason = info and info.reason, what = info and info.what,
          at = info and info.at, dir = info and info.dir,
        }
      end
    elseif res ~= "exists" then
      for item, cnt in pairs(B.items_for(ent, nil)) do
        st.need[item] = (st.need[item] or 0) + cnt
      end
    end
  end
  if job.cursor > n then
    local conflicts = st.conflicts
    local stat = st.stat
    job.preflight = { stat = stat, conflicts = conflicts, need = st.need }
    job.preflight_state = nil
    job.phase = "run"
    job.cursor = 1
    if (stat.conflict or 0) > 0 then
      for _, row in ipairs(conflicts) do
        if #job.conflicts < 40 then job.conflicts[#job.conflicts + 1] = row end
      end
      finish(job, "failed")
    end
  end
  return budget
end

--- 提交建造任务（纯数据入参 opts={agent_entity, agent_units}，character 模式返回待派发任务表给协调层）
--- args: entities, mode, label, agent, atomic, dry_run, margin, surface, remove_ai, reconfigure_existing_meters
function B.submit(args, opts)
  opts = opts or {}
  local mode = args.mode or storage.config.build_mode
  if mode ~= "instant" and mode ~= "ghost" and mode ~= "character" then error("未知建造模式 " .. tostring(mode)) end
  local list = args.entities or {}
  local remove_ai = type(args.remove_ai) == "table" and #args.remove_ai > 0 and args.remove_ai or nil
  if #list == 0 and not remove_ai then error("实体列表为空") end
  local max_entities = math.max(tonumber(storage.config.max_job_entities) or 0, util.DEFAULT_CONFIG.max_job_entities or 32000)
  if #list > max_entities then error("单个任务实体过多: " .. #list) end
  local surf = util.surface(args.surface)
  local force = util.force()
  local margin = tonumber(args.margin) or storage.config.human_margin
  local entities = {}
  local restore = args.restore_from_job
  if restore ~= nil and (type(restore) ~= "number" or restore < 1 or restore ~= math.floor(restore)
      or mode ~= "instant" or remove_ai) then error("invalid original job for physical rebuild") end
  for i, spec in ipairs(list) do
    local ent = B.normalize(spec, i)
    if not restore or rebuild_origin(surf.find_entity("entity-ghost", ent.pos), force, ent, prototypes.entity[ent.name]) == restore then
      entities[#entities + 1] = ent
    end
  end
  if restore and #entities == 0 then
    return { accepted = false, no_owned_rebuild_ghosts = true }
  end

  local all_up = #entities > 0
  if all_up then
    for _, ent in ipairs(entities) do
      if not ent.up then all_up = false; break end
    end
  end
  if args.defer_preflight and mode == "instant" and not remove_ai and all_up then
    local id = storage.next_job_id
    storage.next_job_id = id + 1
    local stat = { ok = 0, exists = 0, clearable = 0, conflict = 0, self_block = 0, player_block = 0 }
    local job = {
      id = id, label = args.label or ("job" .. id), mode = mode,
      surface = surf.index, force = force.name, entities = entities,
      cursor = 1, margin = margin, state = "running",
      created_tick = game.tick, missing = {}, conflicts = {}, placed = 0,
      phase = "preflight", preflight_state = { stat = stat, conflicts = {}, need = {} },
    }
    storage.jobs[id] = job
    table.insert(storage.job_order, id)
    track_job_state(job)
    return {
      accepted = true, job = id, state = "running", deferred_preflight = true,
      preflight = stat, conflicts = {}, need = {},
    }
  end

  local agent_id, agent_entity = nil, nil
  if mode == "character" then
    agent_id = args.agent or "main"
    agent_entity = opts.agent_entity
    if not (agent_entity and agent_entity.valid) then error("character 模式需要先生成 AI 工程师（spawn_ai_engineer）") end
  end

  local stat, conflicts, need, missing, existed = preflight(
    surf, force, entities, mode, margin, agent_entity, remove_ai, opts.agent_units,
    args.dry_run and args.verify_owned == true)
  local result = { preflight = stat, conflicts = conflicts, need = need, missing = missing }
  if args.dry_run then
    result.accepted = false
    return result
  end
  if args.atomic ~= false and stat.conflict > 0 then
    result.accepted = false
    result.reason = "存在冲突，未施工（atomic）"
    return result
  end

  local id = storage.next_job_id
  storage.next_job_id = id + 1
  local job = {
    id = id, label = args.label or ("job" .. id), mode = mode, surface = surf.index, force = force.name,
    agent_id = agent_id, entities = entities, cursor = 1, margin = margin, remove_ai = remove_ai,
    state = "running", created_tick = game.tick, missing = {}, conflicts = {}, placed = 0,
  }
  if args.reconfigure_existing_meters == true then job.meters_reconfigured = 0 end
  for _, ent in ipairs(entities) do
    if ent.reconfigure then job.inserters_reconfigured = 0; break end
  end
  storage.jobs[id] = job
  table.insert(storage.job_order, id)
  track_job_state(job)
  local agent_tasks = nil
  if mode == "character" then
    agent_tasks = {}
    local pending = 0
    for i, ent in ipairs(entities) do
      if existed[i] then
        ent.status = "exists"
        if ent.reconfigure then
          local proto = prototypes.entity[ent.name]
          if proto and proto.type == "inserter" then
            local existing = surf.find_entity(ent.name, ent.pos)
            local ok, why = reconfigure_inserter(job, ent, existing, force)
            if not ok then
              ent.status = "conflict"
              if #job.conflicts < 40 then
                job.conflicts[#job.conflicts + 1] = {
                  name = ent.name, x = ent.pos.x, y = ent.pos.y,
                  reason = why.reason, what = why.what, at = why.at,
                }
              end
            end
          end
        elseif job.meters_reconfigured and ent.meter then
          queue_meter(job, ent, true)
        end
      else
        pending = pending + 1
      end
    end
    if remove_ai and #entities > 0 then
      agent_tasks[#agent_tasks + 1] = { kind = "mine_ai", boxes = remove_ai, surface = surf.index }
    end
    if pending > 0 or #entities == 0 then
      agent_tasks[#agent_tasks + 1] = { kind = "build", job = id }
    else
      B.character_finished(job)
    end
  elseif remove_ai then
    -- instant / ghost 模式也落盘执行 remove_ai，只拆 AI 登记建筑，绝不碰人类建筑
    for _, box in ipairs(remove_ai) do
      local ar = util.area(box)
      for _, e in pairs(surf.find_entities_filtered { area = ar, force = force }) do
        if e.valid then
          local ty = e.type
          if not IGNORE_TYPES[ty] and ty ~= "character" then
            if ty == "entity-ghost" then
              local tags = e.tags
              if tags and tags.fai_job then e.destroy() end
            elseif B.is_ai_built(e) then
              if mode == "instant" then
                B.forget(e)
                e.destroy { raise_destroy = true }
              else
                if not e.to_be_deconstructed() then e.order_deconstruction(force) end
              end
            end
          end
        end
      end
    end
  end
  result.accepted = true
  result.job = id
  return result, agent_id, agent_tasks
end

--- instant / ghost 任务的逐 tick 推进；返回剩余预算（如需挪开挡路 AI 角色则写入 displaced 请求列表）
local function step_auto(job, budget, agent_units, displaced)
  local surf = game.get_surface(job.surface)
  local force = game.forces[job.force]
  if not (surf and force) then
    finish(job, "failed")
    return budget
  end
  local n = #job.entities
  if job.phase == "preflight" then
    budget = preflight_upgrade_chunk(surf, force, job, budget)
    if job.state ~= "running" or job.cursor > n then
      if job.state ~= "running" then return budget end
    end
    if job.phase == "preflight" or budget <= 0 then return budget end
  end
  while job.cursor <= n do
    local ent = job.entities[job.cursor]
    local pair_follow = ent.pair ~= nil and job.cursor > 1
      and job.entities[job.cursor - 1].pair == ent.pair
    if budget <= 0 and not pair_follow then break end
    if not pair_follow then budget = budget - 1 end
    job.cursor = job.cursor + 1
    if ent.status == "pending" and ent.fill then
      local st, e, todo = B.classify_fill(surf, force, ent)
      if st == "exists" then
        ent.status = "exists"
      elseif st == "ok" then
        local ok
        if job.mode == "ghost" then
          ok = B.request_modules(surf, force, e, ent.mo, todo) ~= nil
        else
          ok = not next(B.apply_modules(e, ent.mo, todo))
        end
        if ok then
          ent.status = "done"
          job.placed = job.placed + 1
        else
          ent.status = "failed"
          if #job.conflicts < 40 then job.conflicts[#job.conflicts + 1] = { name = ent.name, x = ent.pos.x, y = ent.pos.y, reason = "modules_failed" } end
        end
      else
        ent.status = "conflict"
        if #job.conflicts < 40 then
          job.conflicts[#job.conflicts + 1] = { name = ent.name, x = ent.pos.x, y = ent.pos.y, reason = e and e.reason, what = e and e.what }
        end
      end
    elseif ent.status == "pending" and ent.up then
      local st, info = B.classify_upgrade(surf, force, ent, job.mode)
      if st == "exists" then
        ent.status = "exists"
      elseif st == "ok" then
        if B.upgrade_one(surf, force, ent, info, job.mode, job.id) then
          ent.status = "done"
          job.placed = job.placed + 1
        else
          ent.status = "failed"
          if #job.conflicts < 40 then job.conflicts[#job.conflicts + 1] = { name = ent.name, x = ent.pos.x, y = ent.pos.y, reason = "upgrade_failed" } end
        end
      else
        ent.status = "conflict"
        if #job.conflicts < 40 then
          job.conflicts[#job.conflicts + 1] = { name = ent.name, x = ent.pos.x, y = ent.pos.y, reason = info and info.reason, what = info and info.what }
        end
      end
    elseif ent.status == "pending" then
      local st, info, self_block = B.classify(surf, force, ent, job.mode, job.margin, job.remove_ai, agent_units, job.id)
      if ent.reconfigure then
        local proto = prototypes.entity[ent.name]
        if st == "exists" and proto and proto.type == "inserter" then
          local ok, why = reconfigure_inserter(job, ent, info, force)
          if not ok then
            ent.status = "conflict"
            if #job.conflicts < 40 then
              job.conflicts[#job.conflicts + 1] = {
                name = ent.name, x = ent.pos.x, y = ent.pos.y,
                reason = why.reason, what = why.what, at = why.at,
              }
            end
          end
        else
          ent.status = "conflict"
          if #job.conflicts < 40 then
            job.conflicts[#job.conflicts + 1] = {
              name = ent.name, x = ent.pos.x, y = ent.pos.y,
              reason = st == "conflict" and info and info.reason or "reconfigure_target_missing",
              what = info and info.what, at = info and info.at,
            }
          end
        end
      elseif st == "exists" then
        ent.status = "exists"
        if job.meters_reconfigured and ent.meter then queue_meter(job, ent, true) end
      elseif st == "ok" or st == "clearable" or st == "self_block" or st == "player_block" then
        if st == "clearable" then B.clear_naturals(info, job.mode, force) end
        if (st == "self_block" or self_block) and job.mode == "instant" then
          ent.sb_wait = (ent.sb_wait or 0) + 1
          if ent.sb_wait <= 2 then
            if displaced then
              displaced[#displaced + 1] = {
                surface = surf.index,
                box = util.box_expand(util.entity_box(prototypes.entity[ent.name], ent.pos, ent.dir), 0.5),
                pos = ent.pos,
              }
            end
            job.cursor = job.cursor - 1
            budget = budget + 1
            break
          end
        end
        if st == "player_block" and job.mode == "instant" then
          -- 有玩家站在原地：最多等 10 秒，之后记为冲突，不把人挤走
          ent.wait = (ent.wait or 0) + 1
          if ent.wait < 600 then
            job.cursor = job.cursor - 1
            return 0
          end
          ent.status = "conflict"
          if #job.conflicts < 40 then job.conflicts[#job.conflicts + 1] = { name = ent.name, x = ent.pos.x, y = ent.pos.y, reason = "player_standing" } end
          goto continue
        end
        local e = B.create(surf, force, ent, job.mode, job.id)
        if e then
          ent.status = "done"
          job.placed = job.placed + 1
        else
          ent.status = "failed"
          if #job.conflicts < 40 then job.conflicts[#job.conflicts + 1] = { name = ent.name, x = ent.pos.x, y = ent.pos.y, reason = "create_failed" } end
        end
      else
        ent.status = "conflict"
        if #job.conflicts < 40 then
          job.conflicts[#job.conflicts + 1] = { name = ent.name, x = ent.pos.x, y = ent.pos.y, reason = info and info.reason, what = info and info.what }
        end
      end
    end
    ::continue::
  end
  if job.cursor > n then
    finish(job, #job.conflicts > 0 and "done_with_conflicts" or "done")
  end
  return budget
end

function B.has_active_auto_jobs()
  local auto = ensure_active_index()
  return auto ~= nil and next(auto) ~= nil
end

function B.tick(agent_units, budget_override)
  local auto = ensure_active_index()
  if not auto or next(auto) == nil then return nil, 0 end
  local budget = budget_override or (storage.config and storage.config.build_budget_per_tick) or 40
  local displaced = {}
  for _, id in ipairs(util.sorted_keys(auto)) do
    local job = storage.jobs[id]
    if job and job.state == "running" and job.mode ~= "character" then
      budget = step_auto(job, budget, agent_units, displaced)
      if budget <= 0 then break end
    else
      auto[id] = nil
    end
  end
  if #displaced > 0 then return displaced, budget end
  return nil, budget
end

--- 清理已结束的任务，只保留最近 keep 个
function B.gc(keep)
  keep = keep or 32
  local auto, ch = ensure_active_index()
  local active, ended = {}, {}
  for _, id in ipairs(storage.job_order) do
    local job = storage.jobs[id]
    if job then
      if job.state == "running" or job.state == "blocked" then active[#active + 1] = id else ended[#ended + 1] = id end
    end
  end
  while #ended > keep do
    local id = table.remove(ended, 1)
    storage.jobs[id] = nil
    if auto then auto[id] = nil end
    if ch then ch[id] = nil end
  end
  local order = {}
  for _, id in ipairs(ended) do order[#order + 1] = id end
  for _, id in ipairs(active) do order[#order + 1] = id end
  table.sort(order)
  storage.job_order = order
end

---------------------------------------------------------------------------
-- 供 AI 工程师（character 模式）调用（storage.jobs / storage.job_order 唯一归属 builder）
---------------------------------------------------------------------------

function B.get_job(id)
  if id == nil or not storage.jobs then return nil end
  if id == "_active_auto" or id == "_active_char" then return nil end
  return storage.jobs[tonumber(id) or id]
end

function B.cancel_for_agent(agent_id)
  if not (storage.jobs and storage.job_order) then return 0 end
  local cancelled = 0
  for _, jid in ipairs(storage.job_order) do
    local job = storage.jobs[jid]
    if job and job.mode == "character" and job.agent_id == agent_id
      and (job.state == "running" or job.state == "blocked") then
      local ok = pcall(B.cancel, jid)
      if ok then cancelled = cancelled + 1 end
    end
  end
  return cancelled
end

function B.blocked_jobs_for_agent(agent_id)
  local out = {}
  if not (storage.jobs and storage.job_order) then return out end
  for _, id in ipairs(storage.job_order) do
    local job = storage.jobs[id]
    if job and job.state == "blocked" and job.agent_id == agent_id then
      out[#out + 1] = job
    end
  end
  return out
end

function B.mark_conflict(job, ent, info)
  if not (job and ent) then return end
  ent.status = "conflict"
  if #job.conflicts < 40 then
    local reason = type(info) == "table" and info.reason or info
    local rec = { name = ent.name, x = ent.pos.x, y = ent.pos.y, reason = reason }
    if type(info) == "table" and info.what ~= nil then rec.what = info.what end
    job.conflicts[#job.conflicts + 1] = rec
  end
end

function B.touch_supply_tick(job, tick)
  if job then job.supply_tick = tick end
end

function B.mark_opt_tried(ent)
  if ent then ent.opt_tried = true end
end

function B.mark_skip_opt(ent)
  if ent then ent.skip_opt = true end
end

--- 最近的待放置实体下标
function B.nearest_pending(job, from)
  local best, best_d = nil, nil
  for i, ent in ipairs(job.entities) do
    if ent.status == "pending" then
      local d = util.dist2(ent.pos, from)
      if not best_d or d < best_d then best, best_d = i, d end
    end
  end
  return best
end

--- 角色尝试放置第 i 个实体。返回: placed / exists / clear(list) / self_block / player_block / missing / conflict / far
function B.character_try(job, i, c, agent_units)
  local ent = job.entities[i]
  local surf = game.get_surface(job.surface)
  local force = game.forces[job.force]
  if not (surf and force) then
    B.mark_conflict(job, ent, { reason = "surface_missing" })
    return "conflict", { reason = "surface_missing" }
  end
  if not (c and c.valid and c.surface == surf) then
    B.mark_conflict(job, ent, { reason = "surface_mismatch" })
    return "conflict", { reason = "surface_mismatch" }
  end
  if ent.reconfigure then
    local proto = prototypes.entity[ent.name]
    local ex = surf.find_entity(ent.name, ent.pos)
    if ex and ex.valid and ex.force == force and matching_direction(proto, ex.direction, ent.dir) then
      local ok, why = reconfigure_inserter(job, ent, ex, force)
      if ok then return "exists" end
      ent.status = "conflict"
      if #job.conflicts < 40 then
        job.conflicts[#job.conflicts + 1] = {
          name = ent.name, x = ent.pos.x, y = ent.pos.y,
          reason = why.reason, what = why.what, at = why.at,
        }
      end
      return "conflict", why
    end
    B.mark_conflict(job, ent, { reason = "reconfigure_target_missing" })
    return "conflict", { reason = "reconfigure_target_missing" }
  end
  if not ent.fill and not ent.up then
    local proto = prototypes.entity[ent.name]
    local ex = surf.find_entity(ent.name, ent.pos)
    if ex and ex.valid and ex.force == force and matching_direction(proto, ex.direction, ent.dir) then
      ent.status = "exists"
      return "exists"
    end
  end
  local reach = c.build_distance
  if util.dist(c.position, ent.pos) > reach - 0.5 then return "far" end
  if ent.fill then return B.character_fill(job, ent, c, surf, force) end
  if ent.up then return B.character_upgrade(job, ent, c, surf, force) end
  if agent_units == nil then agent_units = { [c.unit_number] = true } end
  local st, info, self_block = B.classify(surf, force, ent, "character", job.margin, nil, agent_units, job.id)
  if st == "exists" then
    ent.status = "exists"
    return "exists"
  end
  if st == "conflict" then
    ent.status = "conflict"
    if #job.conflicts < 40 then
      job.conflicts[#job.conflicts + 1] = { name = ent.name, x = ent.pos.x, y = ent.pos.y, reason = info.reason, what = info.what }
    end
    return "conflict", info
  end
  if st == "clearable" then return "clear", info end
  if st == "self_block" then return "self_block" end
  if st == "player_block" then return "player_block" end
  local item, count = util.item_to_place(ent.name)
  if not item then
    ent.status = "conflict"
    return "conflict", { reason = "no_item_to_place" }
  end
  free_stock(c, item, count)
  if c.get_item_count(item) < count then
    return "missing", { item = item, count = count }
  end
  if ent.ammo then free_stock(c, ent.ammo.i, ent.ammo.n) end
  if ent.mo then
    local need_free = {}
    for _, m in ipairs(ent.mo) do need_free[m] = (need_free[m] or 0) + 1 end
    for _, m in ipairs(util.sorted_keys(need_free)) do free_stock(c, m, need_free[m], ent.module_quality) end
  end
  -- 可选附带物资（炮塔弹匣 / 机器插件）：先让角色尝试去材料箱取，取不到再照常放置建筑
  if not ent.skip_opt then
    if ent.ammo and c.get_item_count(ent.ammo.i) < ent.ammo.n then
      return "missing_opt", { item = ent.ammo.i, count = ent.ammo.n }
    end
    if ent.mo and not ent.module_quality then
      local need_m = {}
      for _, m in ipairs(ent.mo) do need_m[m] = (need_m[m] or 0) + 1 end
      for _, m in ipairs(util.sorted_keys(need_m)) do
        local n = need_m[m]
        if c.get_item_count(m) < n then
          return "missing_opt", { item = m, count = n }
        end
      end
    end
  end
  c.remove_item { name = item, count = count }
  local e = B.create(surf, force, ent, "character", job.id)
  if not e then
    c.insert { name = item, count = count }
    ent.status = "failed"
    return "conflict", { reason = "create_failed" }
  end
  if ent.mo then
    -- 背包里有的插件直接装；不够的下物品请求（玩家或机器人补）
    local miss = B.apply_modules(e, ent.mo, all_slots(ent.mo), c, ent.module_quality)
    if next(miss) then
      local todo = B.module_diff(e, ent.mo, ent.module_quality)
      if type(todo) == "table" then B.request_modules(surf, force, e, ent.mo, todo, ent.module_quality) end
      job.module_requests = (job.module_requests or 0) + 1
    end
  end
  if ent.ammo then B.load_ammo(e, ent.ammo, "character", c) end
  ent.status = "done"
  job.placed = job.placed + 1
  return "placed"
end

--- 角色补装插件：背包里要有插件，换下来的低档插件回到背包
function B.character_fill(job, ent, c, surf, force)
  local st, e, todo = B.classify_fill(surf, force, ent)
  if st == "exists" then
    ent.status = "exists"
    return "exists"
  end
  if st == "conflict" then
    ent.status = "conflict"
    if #job.conflicts < 40 then
      job.conflicts[#job.conflicts + 1] = { name = ent.name, x = ent.pos.x, y = ent.pos.y, reason = e.reason, what = e.what }
    end
    return "conflict", e
  end
  local req = B.items_for(ent, todo)
  for _, item in ipairs(util.sorted_keys(req)) do
    local n = req[item]
    free_stock(c, item, n)
    if c.get_item_count(item) < n then return "missing", { item = item, count = n } end
  end
  if next(B.apply_modules(e, ent.mo, todo, c)) then
    ent.status = "failed"
    return "conflict", { reason = "modules_failed" }
  end
  ent.status = "done"
  job.placed = job.placed + 1
  return "placed"
end

--- 角色在位升级：背包里要有新档物品，换下来的旧档物品自动回到背包
function B.character_upgrade(job, ent, c, surf, force)
  local st, info = B.classify_upgrade(surf, force, ent, "character")
  if st == "exists" then
    ent.status = "exists"
    return "exists"
  end
  if st == "conflict" then
    ent.status = "conflict"
    if #job.conflicts < 40 then
      job.conflicts[#job.conflicts + 1] = { name = ent.name, x = ent.pos.x, y = ent.pos.y, reason = info.reason, what = info.what }
    end
    return "conflict", info
  end
  local item, count = util.item_to_place(ent.name)
  if not item then
    ent.status = "conflict"
    return "conflict", { reason = "no_item_to_place" }
  end
  free_stock(c, item, count)
  if c.get_item_count(item) < count then return "missing", { item = item, count = count } end
  -- 2.1.24 实测：create_entity{character=...} 会把旧物品放回背包，但不扣新物品，要自己扣
  if not B.upgrade_one(surf, force, ent, info, "character", job.id, c) then
    ent.status = "failed"
    return "conflict", { reason = "upgrade_failed" }
  end
  c.remove_item { name = item, count = count }
  ent.status = "done"
  job.placed = job.placed + 1
  return "placed"
end

function B.mark_missing(job, i, item, count)
  local ent = job.entities[i]
  ent.status = "missing"
  job.missing[item] = (job.missing[item] or 0) + count
end

function B.character_finished(job)
  if next(job.missing) then
    finish(job, "blocked")
  else
    finish(job, #job.conflicts > 0 and "done_with_conflicts" or "done")
  end
end

--- 缺料补齐后恢复任务：missing 的实体重新排队（character 模式返回待派发任务给调用方）
--- 角色模式、状态为 running 的施工任务（只读，给孤儿任务看门狗用）
function B.running_character_jobs()
  local out = {}
  local _, ch = ensure_active_index()
  if not ch or next(ch) == nil then return out end
  for _, jid in ipairs(util.sorted_keys(ch)) do
    local job = storage.jobs[jid]
    if job and job.mode == "character" and job.state == "running" then
      out[#out + 1] = { id = job.id, agent = job.agent_id or "main" }
    else
      ch[jid] = nil
    end
  end
  return out
end

function B.resume(id)
  local job = job_of(id)
  if job.state ~= "blocked" and job.state ~= "cancelled" then return B.summary(job) end
  for _, ent in ipairs(job.entities) do
    if ent.status == "missing" then ent.status = "pending" end
  end
  job.missing = {}
  job.final_counts = nil
  job.state = "running"
  job.cursor = 1
  track_job_state(job)
  if job.mode == "character" then
    return B.summary(job), job.agent_id, { kind = "build", job = job.id }
  end
  return B.summary(job)
end

function B.cancel(id)
  local job = job_of(id)
  if job.state == "running" or job.state == "blocked" then
    job.state = "cancelled"
    job.finished_tick = game.tick
    job.final_counts = nil
    track_job_state(job)
  end
  return B.summary(job)
end

function B.status(id)
  if id then return B.summary(job_of(id), true) end
  local out = {}
  for _, jid in ipairs(storage.job_order) do
    local job = storage.jobs[jid]
    if job then out[#out + 1] = B.summary(job) end
  end
  return out
end

--- 只读：查询尚未被工程机器人建完的 AI 虚影与待送插件/弹药代理
function B.ghost_status(args)
  local surf = util.surface(args.surface)
  local force = util.force()
  local job_set = nil
  if type(args.jobs) == "table" then
    job_set = {}
    for _, jid in ipairs(args.jobs) do job_set[tonumber(jid) or jid] = true end
  end
  local flt_g = { type = "entity-ghost", force = force }
  local flt_p = { type = "item-request-proxy", force = force }
  if args.area then
    local area = util.area(args.area)
    flt_g.area = area
    flt_p.area = area
  end
  local ghosts, by_name = 0, {}
  for _, g in pairs(surf.find_entities_filtered(flt_g)) do
    local tags = g.tags
    if tags and tags.fai_job and (not job_set or job_set[tags.fai_job]) then
      ghosts = ghosts + 1
      local gn = g.ghost_name
      by_name[gn] = (by_name[gn] or 0) + 1
    end
  end
  local proxies, proxy_items = 0, {}
  for _, pr in pairs(surf.find_entities_filtered(flt_p)) do
    local tgt = pr.proxy_target
    if tgt and tgt.valid and B.is_ai_built(tgt) then
      local jid = storage.ai_built[tgt.unit_number]
      if not job_set or (jid and job_set[jid]) then
        proxies = proxies + 1
        for _, entry in ipairs(pr.insert_plan or {}) do
          local name = entry.id and entry.id.name
          if name then
            local cnt = 0
            for _, inv in ipairs((entry.items and entry.items.in_inventory) or {}) do
              cnt = cnt + (inv.count or 1)
            end
            if cnt > 0 then proxy_items[name] = (proxy_items[name] or 0) + cnt end
          end
        end
      end
    end
  end
  return { ghosts = ghosts, by_name = by_name, proxies = proxies, proxy_items = proxy_items }
end

--- 只读：区域里各实体是不是 AI 登记的（核对认领、排查用）
function B.ai_owned(args)
  local surf = util.surface(args.surface)
  local force = util.force()
  local ai, human = {}, {}
  for _, e in pairs(surf.find_entities_filtered { area = util.area(args.area), force = force }) do
    local ty = e.type
    if not IGNORE_TYPES[ty] and ty ~= "character" and ty ~= "entity-ghost" then
      local t = B.is_ai_built(e) and ai or human
      t[e.name] = (t[e.name] or 0) + 1
    end
  end
  return { ai = ai, human = human }
end

--- 拆除：只允许拆 AI 自己登记过的建筑（人类建筑一律不碰；character 模式返回待派发任务给协调层）
function B.deconstruct_ai(args)
  local surf = util.surface(args.surface)
  local force = util.force()
  local area = util.area(args.area)
  local mode = args.mode or "ghost"
  if mode == "character" then
    local task = { kind = "mine_ai", boxes = { args.area }, surface = surf.index }
    return { removed = 0, mode = "character" }, args.agent or "main", task
  end
  local n, skipped = 0, 0
  for _, e in pairs(surf.find_entities_filtered { area = area, force = force }) do
    local ty = e.type
    if not IGNORE_TYPES[ty] and ty ~= "character" then
      if ty == "entity-ghost" then
        local tags = e.tags
        if tags and tags.fai_job then e.destroy(); n = n + 1 else skipped = skipped + 1 end
      elseif B.is_ai_built(e) then
        if mode == "instant" then
          B.forget(e)
          e.destroy { raise_destroy = true }
        else
          e.order_deconstruction(force)
        end
        n = n + 1
      else
        skipped = skipped + 1
      end
    end
  end
  return { removed = n, protected_human = skipped }
end

return B
