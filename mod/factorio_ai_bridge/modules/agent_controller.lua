-- AI 工程师：脚本生成的独立角色实体（Puppet Character），不接管任何玩家。
-- on_tick 中以 60 UPS 运行状态机：IDLE / WALKING / CLEARING / MINING / BUILDING / REFUELING /
-- SUPPLYING / CRAFTING / REPAIRING / COMBAT / FLEEING / DEAD。
-- 所有可变状态都在 storage.agents 与 storage.path_requests 中；主角色同时写入 storage.ai_character。

local util = require("modules.util")
local Q = require("modules.event_queue")
local B = require("modules.builder")

local A = {}

local NATURAL_TYPES = { "tree", "plant", "simple-entity" }
local CONTAINER_TYPES = { "container", "logistic-container", "infinity-container" }
-- 纯原型派生缓存：键为 entity_type，再按 until_item 缓存可挖出该物品的原型名列表。
-- 只在首次查询时读取 prototypes.entity 一次；所有客户端原型一致，不保存游戏实体/任务状态。
local MINEABLE_NAMES_CACHE = {}

function A.init()
  storage.agents = storage.agents or {}
  storage.path_requests = storage.path_requests or {}
  storage.agent_claims = storage.agent_claims or {}
end

local function cfg() return storage.config end

local function non_empty(v)
  if v == nil then return nil end
  local s = tostring(v)
  if s == "" then return nil end
  return s
end

local function claims_table()
  storage.agent_claims = storage.agent_claims or {}
  return storage.agent_claims
end

local function release_agent_claim(a)
  if not a then return nil end
  local prev = a.claimed_job
  if prev ~= nil then
    local claims = claims_table()
    if claims[prev] == a.id then claims[prev] = nil end
    a.claimed_job = nil
    a.claimed_tick = nil
  end
  return prev
end

local function cancel_agent_jobs(agent_id)
  return B.cancel_for_agent(agent_id)
end

local function extract_task_desc(args)
  if type(args) ~= "table" then return nil end
  if args.task_desc ~= nil then return tostring(args.task_desc) end
  if type(args.task) == "string" then return args.task end
  return nil
end

local function apply_assignment_fields(a, args)
  if type(args) ~= "table" then return false end
  local changed = false
  if args.role ~= nil then
    a.role = tostring(args.role)
    changed = true
  end
  local td = extract_task_desc(args)
  if td ~= nil then
    a.task_desc = td
    changed = true
  end
  if args.zone ~= nil then
    a.zone = tostring(args.zone)
    changed = true
  end
  if args.clear_area then
    a.area = nil
    changed = true
  elseif args.area ~= nil then
    a.area = args.area
    changed = true
  end
  if args.active ~= nil then
    a.active = (args.active ~= false)
    changed = true
  end
  if args.name ~= nil and args.name ~= "" then
    a.name = tostring(args.name)
    changed = true
  end
  return changed
end

local function sync_main()
  local a = storage.agents.main
  storage.ai_character = (a and a.entity and a.entity.valid) and a.entity or nil
end

---------------------------------------------------------------------------
-- 生成 / 查询
---------------------------------------------------------------------------

function A.exists(id)
  return storage.agents ~= nil and storage.agents[id or "main"] ~= nil
end

function A.has_agents()
  return storage.agents ~= nil and next(storage.agents) ~= nil
end

--- 施工派给谁：没指定工程师时，在所有活着、没停用、职责能施工（未设职责 / builder / custom / main）的工程师里
--- 挑手上活最少的（当前任务 + 排队任务），一样多时按名字排序取第一个。玩家开了多名工程师时，几份施工同时开工
--- （2026-11-29 玩家实测：所有施工排成一队，一个接一个）。
local BUILDER_ROLES = { [""] = true, builder = true, custom = true, main = true }
function A.pick_builder()
  local best, best_load = nil, nil
  for _, id in ipairs(util.sorted_keys(storage.agents or {})) do
    local a = storage.agents[id]
    if a and a.entity and a.entity.valid and a.active ~= false and BUILDER_ROLES[a.role or ""] then
      local load = #(a.tasks or {}) + (a.task and 1 or 0)
      if best_load == nil or load < best_load or (load == best_load and id == "main") then
        best, best_load = id, load
      end
    end
  end
  return best or "main"
end

function A.entity_of(id)
  local a = storage.agents and storage.agents[id or "main"]
  if a and a.entity and a.entity.valid then return a.entity end
  return nil
end

--- 返回所有存活 AI 工程师角色实体的 unit_number 集合（纯数据快照，供 builder 判定 self_block）
function A.entity_unit_set()
  local set = {}
  if not storage.agents then return set end
  for _, id in ipairs(util.sorted_keys(storage.agents)) do
    local a = storage.agents[id]
    if a and a.entity and a.entity.valid and a.entity.unit_number ~= nil then
      set[a.entity.unit_number] = true
    end
  end
  return set
end

--- 返回实体对应的 AI 工程师 id（非角色或非 AI 实体返回 nil）
function A.id_of_entity(ent)
  if not (ent and ent.valid and ent.type == "character" and storage.agents) then return nil end
  for _, id in ipairs(util.sorted_keys(storage.agents)) do
    local a = storage.agents[id]
    if a and a.entity == ent then return id end
  end
  return nil
end

--- instant 模式施工目标与 AI 角色重叠时，由协调层调用将同地表挡路角色挪到安全空位
function A.step_aside(surface_index, box, near_pos)
  local surf = game.get_surface(surface_index)
  if not (surf and storage.agents and box) then return 0 end
  local cx = (box.left_top.x + box.right_bottom.x) / 2
  local cy = (box.left_top.y + box.right_bottom.y) / 2
  local base_x = (near_pos and near_pos.x) or cx
  local base_y = (near_pos and near_pos.y) or cy
  local probes = {
    { x = base_x, y = math.max(base_y + 4, box.right_bottom.y + 1.5) },
    { x = base_x, y = math.min(base_y - 4, box.left_top.y - 1.5) },
    { x = math.max(base_x + 4, box.right_bottom.x + 1.5), y = base_y },
    { x = math.min(base_x - 4, box.left_top.x - 1.5), y = base_y },
  }
  local moved = 0
  for _, aid in ipairs(util.sorted_keys(storage.agents)) do
    local a = storage.agents[aid]
    local c = a and a.entity
    if c and c.valid and c.surface == surf and util.box_contains(box, c.position) then
      local dest = nil
      for _, probe in ipairs(probes) do
        local p = surf.find_non_colliding_position("character", probe, 16, 0.5)
        if p and not util.box_contains(box, p) then
          dest = p
          break
        end
      end
      if dest then
        c.teleport(dest)
        moved = moved + 1
      end
    end
  end
  return moved
end

--- 清理过期寻路请求映射（on_nth_tick 由 control.lua 调度）
function A.gc()
  if not storage.path_requests then return end
  for _, id in ipairs(util.sorted_keys(storage.path_requests)) do
    local a = storage.agents and storage.agents[storage.path_requests[id]]
    if not a or a.path_req ~= id then storage.path_requests[id] = nil end
  end
end

local function get(id)
  local a = storage.agents[id or "main"]
  if not a then error("AI 工程师不存在: " .. tostring(id or "main") .. "（先调用 spawn_ai_engineer）") end
  return a
end

local function draw_tag(a)
  if a.tag and a.tag.valid then pcall(function() a.tag.destroy() end) end
  a.tag = nil
  local c = a.entity
  if not (c and c.valid) then return end
  local label = cfg().chat_prefix .. " " .. a.name
  if a.role and a.role ~= "" then
    label = label .. " [" .. a.role .. "]"
  end
  local ok, obj = pcall(function()
    return rendering.draw_text {
      text = label,
      surface = c.surface,
      target = { entity = c, offset = { 0, -2.7 } },
      color = cfg().agent_color,
      scale = 1.15,
      alignment = "center",
      use_rich_text = false,
    }
  end)
  if ok then a.tag = obj end
end

--- 运行期 Mod 设置变更联动：即时刷新角色头顶标签，或调整已阵亡角色的重生倒计时
function A.on_setting_changed(setting_name)
  if not storage.agents then return end
  if setting_name == "fai-chat-prefix" then
    for _, id in ipairs(util.sorted_keys(storage.agents)) do
      local a = storage.agents[id]
      if a and a.entity and a.entity.valid then draw_tag(a) end
    end
  elseif setting_name == "fai-auto-respawn-seconds" then
    local delay = cfg().auto_respawn_ticks
    if delay == nil then delay = 600 end
    for _, id in ipairs(util.sorted_keys(storage.agents)) do
      local a = storage.agents[id]
      if a and a.state == "DEAD" then
        if delay <= 0 then
          a.respawn_tick = nil
        else
          local want = game.tick + delay
          if not a.respawn_tick or a.respawn_tick > want then a.respawn_tick = want end
        end
      end
    end
  end
end

local function stop_motion(a)
  local c = a.entity
  if c and c.valid then
    c.walking_state = { walking = false, direction = defines.direction.north }
    c.shooting_state = { state = defines.shooting.not_shooting, position = c.position }
  end
end

local function clear_walk(a)
  if a.path_req and storage.path_requests then
    storage.path_requests[a.path_req] = nil
  end
  a.goal, a.goal_r, a.path, a.path_i, a.path_req, a.path_req_tick, a.direct, a.path_retry_tick = nil, nil, nil, nil, nil, nil, nil, nil
  a.obstacle, a.tp_count, a.best_d, a.best_tick = nil, nil, nil, nil
end

local function reset_task_on_respawn(t)
  if not t then return end
  t.walking, t.idx, t.idx_tp0, t.no_supply, t.no_supply_full, t.last_supply = nil, nil, nil, nil, nil, nil
  t.away, t.clear, t.crafted, t.opt_no_supply = nil, nil, nil, nil
  t.asked_pack, t.crafted_pack, t.asked, t.cur, t.from, t.started = nil, nil, nil, nil, nil, nil
end

local function reset_agent_on_respawn(a, c, p)
  a.entity = c
  a.state = "IDLE"
  a.respawn_tick = nil
  a.mining, a.flee_to, a.saved_state, a.combat_until = nil, nil, nil, nil
  a.stuck = { x = p.x, y = p.y, tick = game.tick, count = 0 }
  clear_walk(a)
  reset_task_on_respawn(a.task)
  for _, qt in ipairs(a.tasks) do reset_task_on_respawn(qt) end
end

--- spawn_ai_engineer(x, y, name, role, task, zone)：在 (x, y) 附近生成独立角色；若原角色已阵亡则原地/基地重生并保留未完成任务队列
--- 与 freeplay 玩家对等的开局初始物品：手枪 1 + 普通弹匣 10。
--- 合规硬门禁：当 allow_cheats=false 且 free_materials=false 时，严禁在非初始 Nauvis 开局、
--- 外星地表、显式 no_starter_kit=true 或重生时白送手枪与弹匣。
local function give_starter_kit(c, surf, allow_starter_kit)
  if not (c and c.valid) then return false end
  if not allow_starter_kit then return false end
  local gcfg = cfg() or {}
  if not gcfg.allow_cheats and not gcfg.free_materials then
    if not (surf and surf.name == "nauvis") then return false end
  end
  local guns = c.get_inventory(defines.inventory.character_guns)
  local ammo = c.get_inventory(defines.inventory.character_ammo)
  local given = false
  if guns and guns.is_empty() and prototypes.item["pistol"] then
    guns.insert { name = "pistol", count = 1 }
    given = true
  end
  if ammo and ammo.is_empty() and prototypes.item["firearm-magazine"] then
    ammo.insert { name = "firearm-magazine", count = 10 }
    given = true
  end
  return given
end

function A.spawn(args)
  args = args or {}
  local id = non_empty(args.id) or "main"
  local req_surf = non_empty(args.surface)
  local old = storage.agents[id]
  if old then
    local old_surf = (old.entity and old.entity.valid and old.entity.surface.name) or old.surface
    if req_surf and old_surf and old_surf ~= req_surf then
      error("AI 工程师 " .. tostring(id) .. " 已存在于地表 " .. tostring(old_surf) .. "，不能跨地表复用同一 ID")
    end
  end
  if old and old.entity and old.entity.valid then
    if apply_assignment_fields(old, args) then
      draw_tag(old)
      sync_main()
    end
    return {
      id = id,
      existed = true,
      surface = old.entity.surface.name,
      pos = old.entity.position,
      name = old.name,
      role = old.role,
      task_desc = old.task_desc or "",
      zone = old.zone or "",
      active = (old.active ~= false),
      claimed_job = old.claimed_job,
    }
  end
  local surf = util.surface(req_surf or (old and old.surface))
  local force = util.force()
  local has_explicit_pos = (args.position ~= nil) or (args.x ~= nil) or (args.y ~= nil)
  local want = util.pos(args.position or (has_explicit_pos and { args.x or 0, args.y or 0 }) or (old and old.home) or { 0, 0 })
  local p = surf.find_non_colliding_position("character", want, 32, 0.5)
  if not p then error("附近找不到可站立的位置") end
  local c = surf.create_entity { name = "character", position = p, force = force }
  if not c then error("生成角色失败") end
  c.color = cfg().agent_color
  local gcfg = cfg() or {}
  local strict_nocheat = (not gcfg.allow_cheats) and (not gcfg.free_materials)
  local no_kit = (args.no_starter_kit == true) or (old ~= nil and old.no_starter_kit == true)
  local is_initial_nauvis = (surf.name == "nauvis") and (id == "main") and (old == nil) and (next(storage.agents) == nil)
  local allow_kit = (not no_kit) and ((not strict_nocheat) or is_initial_nauvis)
  local starter_kit_given = give_starter_kit(c, surf, allow_kit)
  if old then
    old.surface = surf.name
    old.no_starter_kit = no_kit or (strict_nocheat and (surf.name ~= "nauvis"))
    if has_explicit_pos or not old.home then
      old.home = { x = p.x, y = p.y }
    end
    release_agent_claim(old)
    apply_assignment_fields(old, args)
    reset_agent_on_respawn(old, c, p)
    draw_tag(old)
    sync_main()
    return {
      id = id,
      respawned = true,
      surface = surf.name,
      pos = p,
      name = old.name,
      role = old.role,
      task_desc = old.task_desc or "",
      zone = old.zone or "",
      active = (old.active ~= false),
      claimed_job = old.claimed_job,
      starter_kit_given = starter_kit_given,
    }
  end
  local task_desc = extract_task_desc(args) or ""
  local a = {
    id = id,
    name = args.name or "AI 工程师",
    entity = c,
    home = { x = p.x, y = p.y },
    surface = surf.name,
    state = "IDLE",
    tasks = {},
    task = nil,
    role = args.role ~= nil and tostring(args.role) or nil,
    task_desc = task_desc,
    zone = args.zone ~= nil and tostring(args.zone) or "",
    area = args.area,
    active = (args.active ~= false),
    no_starter_kit = no_kit or (strict_nocheat and not is_initial_nauvis),
    claimed_job = nil,
    claimed_tick = nil,
    stuck = { x = p.x, y = p.y, tick = game.tick, count = 0 },
    spawned_tick = game.tick,
    had_work = false,
  }
  storage.agents[id] = a
  draw_tag(a)
  sync_main()
  -- 起始物品只在明确允许作弊时发放（拟真模式下 AI 从零开始）
  if args.items and cfg().allow_cheats then
    for _, name in ipairs(util.sorted_keys(args.items)) do
      c.insert { name = name, count = args.items[name] }
    end
  end
  return {
    id = id,
    surface = surf.name,
    pos = p,
    name = a.name,
    role = a.role,
    task_desc = a.task_desc,
    zone = a.zone,
    active = a.active,
    claimed_job = a.claimed_job,
    starter_kit_given = starter_kit_given,
  }
end

---------------------------------------------------------------------------
-- 任务队列
---------------------------------------------------------------------------

--- 有没有哪位工程师的队列（当前任务 + 排队任务）里挂着这个施工任务（只读，给孤儿任务看门狗用）
function A.job_has_worker(job_id)
  for _, a in pairs(storage.agents or {}) do
    if a.task and a.task.kind == "build" and a.task.job == job_id then return true end
    for _, t in ipairs(a.tasks or {}) do
      if t.kind == "build" and t.job == job_id then return true end
    end
  end
  return false
end

function A.enqueue(id, task, front)
  local a = get(id)
  if front then
    if a.task then
      -- 被插队的任务回来时要重新设走路目标（插队任务结束会清掉 a.goal；2.1.24 实机：带着旧的 walking 标记
      -- 回来走向空目标，util.dist 报错、施工任务被丢掉，任务永远停在 running）
      a.task.walking = nil
      table.insert(a.tasks, 1, a.task)
    end
    a.task = nil
    table.insert(a.tasks, 1, task)
  else
    a.tasks[#a.tasks + 1] = task
  end
  if not task.auto then a.had_work = true end
  return #a.tasks + (a.task and 1 or 0)
end

function A.clear(id)
  local a = get(id)
  a.tasks = {}
  a.task = nil
  a.mining = nil
  clear_walk(a)
  stop_motion(a)
  a.state = "IDLE"
end

---------------------------------------------------------------------------
-- 寻路与行走
---------------------------------------------------------------------------

local function request_path(a)
  local c = a.entity
  local proto = c.prototype
  local id = c.surface.request_path {
    bounding_box = proto.collision_box,
    collision_mask = proto.collision_mask,
    start = c.position,
    goal = a.goal,
    force = c.force,
    radius = math.max(0.5, (a.goal_r or 1) - 0.5),
    entity_to_ignore = c,
    pathfind_flags = { cache = false, prefer_straight_paths = true, no_break = true },
    path_resolution_modifier = 0,
  }
  a.path_req = id
  a.path_req_tick = game.tick
  a.path = nil
  a.path_i = nil
  storage.path_requests[id] = a.id
end

local function set_goal(a, pos, radius)
  local c = a.entity
  clear_walk(a)
  a.goal = { x = pos.x, y = pos.y }
  a.goal_r = radius or 1
  a.stuck = { x = c.position.x, y = c.position.y, tick = game.tick, count = 0 }
  a.best_d = util.dist(c.position, a.goal)
  a.best_tick = game.tick
  a.path_fail = 0
  if util.dist(c.position, a.goal) > a.goal_r then request_path(a) end
end

function A.on_path_finished(e)
  local aid = storage.path_requests[e.id]
  if not aid then return end
  storage.path_requests[e.id] = nil
  local a = storage.agents[aid]
  if not a or a.path_req ~= e.id then return end
  a.path_req = nil
  if e.path then
    local pts = {}
    for i, wp in ipairs(e.path) do pts[i] = { x = wp.position.x, y = wp.position.y } end
    a.path = pts
    a.path_i = 1
    a.direct = false
  elseif e.try_again_later then
    a.path_retry_tick = game.tick + 30
  else
    a.path_fail = (a.path_fail or 0) + 1
    a.direct = true -- 寻路失败：直线走，交给卡住检测和清障
  end
end

local function mining_ticks(c, target)
  local mp = target.prototype.mineable_properties
  local base = prototypes.entity[c.name].mining_speed or 0.5
  local speed = base * (1 + c.force.manual_mining_speed_modifier + c.character_mining_speed_modifier)
  if speed <= 0 then speed = 0.5 end
  return math.max(1, math.ceil((mp.mining_time or 1) / speed * 60))
end

--- 完成一次挖掘：资源按原型产物入包并扣储量；树和石头用 mine_entity
local function finish_mine(c, target)
  if not (target and target.valid) then return false end
  if target.type == "resource" then
    local mp = target.prototype.mineable_properties
    for _, pr in ipairs(mp.products or {}) do
      if pr.type == "item" then
        local n = pr.amount or math.floor(((pr.amount_min or 1) + (pr.amount_max or 1)) / 2)
        if n > 0 then c.insert { name = pr.name, count = n } end
      end
    end
    if not target.prototype.infinite_resource then
      if target.amount > 1 then target.amount = target.amount - 1 else target.deplete() end
    end
    return true
  end
  return c.mine_entity(target, false)
end

--- 行走一步。返回 "arrived" / "walking" / "failed"
local function walk_step(a)
  local c = a.entity
  local p = c.position
  local tick = game.tick

  -- 清理挡路的树石
  if a.obstacle then
    local ob = a.obstacle
    if not (ob.target and ob.target.valid) then
      a.obstacle = nil
    else
      c.walking_state = { walking = false, direction = defines.direction.north }
      a.state = "CLEARING"
      ob.left = ob.left - 1
      if ob.left <= 0 then
        finish_mine(c, ob.target)
        a.obstacle = nil
        request_path(a)
      end
      return "walking"
    end
  end

  if util.dist(p, a.goal) <= a.goal_r then
    c.walking_state = { walking = false, direction = defines.direction.north }
    clear_walk(a)
    return "arrived"
  end
  a.state = "WALKING"
  if a.path_retry_tick and tick >= a.path_retry_tick then
    a.path_retry_tick = nil
    request_path(a)
  end
  local target = nil
  if a.path then
    local speed = c.character_running_speed
    local eps = math.max(0.3, speed * 1.5)
    local wp = a.path[a.path_i]
    while wp and util.dist(p, wp) < eps do
      a.path_i = a.path_i + 1
      wp = a.path[a.path_i]
    end
    target = wp or a.goal
  elseif a.direct then
    target = a.goal
  else
    -- 等待寻路结果（读档会丢弃旧寻路请求，超时 120 tick 立刻切直线兜底并触发卡住脱困，避免永久停在 WALKING）
    c.walking_state = { walking = false, direction = defines.direction.north }
    if a.path_req and tick - (a.path_req_tick or 0) > 120 then
      storage.path_requests[a.path_req] = nil
      a.path_req = nil
      a.path_req_tick = nil
      a.direct = true
    elseif not a.path_req and not a.path_retry_tick then
      request_path(a)
    end
    return "walking"
  end
  local dx, dy = target.x - p.x, target.y - p.y
  c.walking_state = { walking = true, direction = util.walk_direction(dx, dy) }

  -- 净推进检测：防止在障碍外沿来回折返抽搐（每 30 tick 位移 > 0.3 但 8 秒内离目标距离零缩小）
  local cur_d = util.dist(p, a.goal)
  if not a.best_d or cur_d < a.best_d - 0.5 then
    a.best_d = cur_d
    a.best_tick = tick
  end

  -- 卡住检测：每 30 tick 比较位移或净推进停滞
  local st = a.stuck
  if tick - st.tick >= 30 then
    local moved = util.dist(p, st)
    local stalled = tick - (a.best_tick or tick) >= 480
    if moved < 0.3 or stalled then
      if stalled then
        a.best_tick = tick
        st.count = math.max(st.count, 3)
      end
      st.count = st.count + 1
      -- 1) 前方有树石就清掉
      local ahead = { x = p.x + (dx ~= 0 and dx / math.abs(dx) or 0), y = p.y + (dy ~= 0 and dy / math.abs(dy) or 0) }
      local blockers = c.surface.find_entities_filtered { position = ahead, radius = 2, type = NATURAL_TYPES, limit = 4 }
      local nb = nil
      for _, b in pairs(blockers) do
        if b.prototype.mineable_properties.minable
            and (b.type ~= "plant" or (b.force and b.force.name == "neutral")) then
          nb = b; break
        end
      end
      if nb then
        a.obstacle = { target = nb, left = mining_ticks(c, nb) }
        st.count = 0
      elseif st.count == 2 then
        request_path(a)
      elseif st.count >= 4 then
        if cfg().allow_unstuck_teleport then
          a.tp_count = (a.tp_count or 0) + 1
          a.total_tp = (a.total_tp or 0) + 1
          if a.tp_count > 4 then
            st.count = 0
            return "failed"
          end
          -- 第 1 次脱困跳向下一个路点；第 2 次起跳向目标附近空位（突破密集阵列外墙）。
          -- 若 goal_r >= 2.5（施工/采矿/补给），优先落在距目标 1.8..goal_r 的外侧空位，避免一脚踩进目标实体占地引发 far↔self_block 乒乓。
          local np = nil
          if a.tp_count == 1 and a.path and a.path[math.min(#a.path, (a.path_i or 1) + 1)] then
            local wp = a.path[math.min(#a.path, (a.path_i or 1) + 1)]
            np = c.surface.find_non_colliding_position("character", wp, 6, 0.5)
          end
          if not np and (a.goal_r or 1) >= 2.5 then
            local ring = math.min(math.max(2.5, (a.goal_r or 2.5) - 1.5), 5.5)
            for _, dv in ipairs({ { 1, 0 }, { -1, 0 }, { 0, 1 }, { 0, -1 }, { 1, 1 }, { -1, 1 }, { 1, -1 }, { -1, -1 } }) do
              local probe = { x = a.goal.x + dv[1] * ring, y = a.goal.y + dv[2] * ring }
              local cand = c.surface.find_non_colliding_position("character", probe, 3, 0.5)
              if cand then
                local dc = util.dist(cand, a.goal)
                if dc >= 1.8 and dc <= a.goal_r then np = cand; break end
              end
            end
          end
          if not np then
            np = c.surface.find_non_colliding_position("character", a.goal, 12, 0.5)
          end
          if np then
            c.teleport(np)
          elseif a.tp_count >= 2 then
            st.count = 0
            return "failed"
          end
          Q.push("agent_stuck", { agent = a.id, pos = { x = util.round(p.x, 1), y = util.round(p.y, 1) }, action = "teleport" },
            { key = "stuck:" .. a.id, cooldown = 1800, prio = Q.PRIO_LOW })
          st.count = 0
          request_path(a)
        else
          return "failed"
        end
      end
    else
      st.count = 0
    end
    st.x, st.y, st.tick = p.x, p.y, tick
  end
  return "walking"
end

--- 让角色走到 pos 的 radius 范围内；首次调用设定目标，之后每 tick 推进
local function go(a, t, pos, radius)
  if not t.walking or not a.goal then
    set_goal(a, pos, radius)
    t.walking = true
  end
  local r = walk_step(a)
  if r ~= "walking" then t.walking = nil end
  return r
end

---------------------------------------------------------------------------
-- 战斗与逃跑
---------------------------------------------------------------------------

local GUN_ORDER = { "submachine-gun", "pistol" }
local AMMO_ORDER = { "uranium-rounds-magazine", "piercing-rounds-magazine", "firearm-magazine" }
local ARMOR_ORDER = { "power-armor-mk2", "power-armor", "modular-armor", "heavy-armor", "light-armor" }

local function rank_of(list, name)
  if not name then return 999 end
  for i, v in ipairs(list) do if v == name then return i end end
  return 999
end

--- 自动从主背包穿戴/升级武器、弹匣与护甲（旧件放回主背包，不丢东西）
local function auto_equip(c)
  local main = c.get_main_inventory()
  if not main then return end
  -- 1) 护甲
  local arm = c.get_inventory(defines.inventory.character_armor)
  if arm and #arm >= 1 then
    local cur = arm[1].valid_for_read and arm[1].name or nil
    local cur_r = rank_of(ARMOR_ORDER, cur)
    for r, name in ipairs(ARMOR_ORDER) do
      if r < cur_r and main.get_item_count(name) > 0 then
        local st = main.find_item_stack(name)
        if st then
          if arm[1].valid_for_read then
            if main.insert { name = arm[1].name, count = 1, quality = arm[1].quality } > 0 then arm[1].clear() else break end
          end
          if arm[1].set_stack { name = st.name, count = 1, quality = st.quality } then
            st.count = st.count - 1
          end
          break
        end
      end
    end
  end
  -- 2) 武器（第一格）
  local guns = c.get_inventory(defines.inventory.character_guns)
  if guns and #guns >= 1 then
    local cur = guns[1].valid_for_read and guns[1].name or nil
    local cur_r = rank_of(GUN_ORDER, cur)
    for r, name in ipairs(GUN_ORDER) do
      if r < cur_r and main.get_item_count(name) > 0 then
        local st = main.find_item_stack(name)
        if st then
          if guns[1].valid_for_read then
            if main.insert { name = guns[1].name, count = 1, quality = guns[1].quality } > 0 then guns[1].clear() else break end
          end
          if guns[1].set_stack { name = st.name, count = 1, quality = st.quality } then
            st.count = st.count - 1
          end
          break
        end
      end
    end
  end
  -- 3) 弹匣（补满或换更高级弹匣）
  local ammo = c.get_inventory(defines.inventory.character_ammo)
  if ammo and #ammo >= 1 then
    local cur = ammo[1].valid_for_read and ammo[1].name or nil
    local cur_r = rank_of(AMMO_ORDER, cur)
    local cur_n = ammo[1].valid_for_read and ammo[1].count or 0
    for r, name in ipairs(AMMO_ORDER) do
      if main.get_item_count(name) > 0 then
        if r < cur_r then
          if ammo[1].valid_for_read then
            local mv = main.insert { name = ammo[1].name, count = ammo[1].count, quality = ammo[1].quality }
            if mv == ammo[1].count then
              ammo[1].clear(); cur, cur_n = nil, 0
            else
              if mv > 0 then ammo[1].count = ammo[1].count - mv end
              break
            end
          end
          local take = math.min(50, main.get_item_count(name))
          if take > 0 and ammo[1].set_stack { name = name, count = take } then
            main.remove { name = name, count = take }
          end
          break
        elseif name == cur and cur_n < 40 then
          local want = math.min(50 - cur_n, main.get_item_count(name))
          if want > 0 then
            local added = ammo.insert { name = name, count = want }
            if added > 0 then main.remove { name = name, count = added } end
          end
          break
        elseif cur == nil then
          local take = math.min(50, main.get_item_count(name))
          if take > 0 and ammo[1].set_stack { name = name, count = take } then
            main.remove { name = name, count = take }
          end
          break
        end
      end
    end
  end
end

local function armed(c)
  local guns = c.get_inventory(defines.inventory.character_guns)
  local ammo = c.get_inventory(defines.inventory.character_ammo)
  return guns and ammo and not guns.is_empty() and not ammo.is_empty()
end

--- 探测 Vulcanus 毁灭者（Factorio 2.0/2.1 中 LuaSegmentedUnit 需经 surf.get_segmented_units() 或 segment 实体反查）
local function seg_head_pos(u)
  local ok_n, nodes = pcall(function() return u.get_body_nodes and u.get_body_nodes() or nil end)
  if ok_n and type(nodes) == "table" and nodes[1] then
    local n1 = nodes[1]
    local nx, ny = n1.x or n1[1], n1.y or n1[2]
    if type(nx) == "number" and type(ny) == "number" then return { x = nx, y = ny } end
  end
  local ok_p, pos = pcall(function() return u.position end)
  if ok_p and pos and type(pos.x) == "number" and type(pos.y) == "number" then return pos end
  local ok_s, segs = pcall(function() return u.segments end)
  if ok_s and type(segs) == "table" and segs[1] and segs[1].valid then return segs[1].position end
  return nil
end

local function find_nearby_demolisher(surf, p, demo_r)
  local r2 = demo_r * demo_r
  local best, bd = nil, nil
  -- 1) 标准 2.0/2.1 API：surf.get_segmented_units()
  local ok_su, su_list = pcall(function() return surf.get_segmented_units and surf.get_segmented_units() or nil end)
  if ok_su and type(su_list) == "table" then
    for _, u in pairs(su_list) do
      if u and u.valid then
        local ok_f, uf = pcall(function() return u.force end)
        if not ok_f or not uf or uf.name == "enemy" then
          local up = seg_head_pos(u)
          if up then
            local d = util.dist2(up, p)
            if d <= r2 and (not bd or d < bd) then
              local ok_pr, pr = pcall(function() return u.prototype end)
              local name = (ok_pr and pr and util.try_get(pr, "name")) or util.try_get(u, "name") or "demolisher"
              local mhp = util.try_get(u, "max_health") or (ok_pr and pr and util.try_get(pr, "max_health")) or 30000
              best, bd = { name = name, type = "segmented-unit", position = up, max_health = mhp, valid = true }, d
            end
          end
        end
      end
    end
  end
  if best then return best end
  -- 2) 回退：查找邻近 segment 实体并关联父 segmented_unit
  local oks, segs = pcall(function()
    return surf.find_entities_filtered { position = p, radius = demo_r, force = "enemy", type = "segment", limit = 4 }
  end)
  if oks and type(segs) == "table" then
    for _, seg in pairs(segs) do
      if seg and seg.valid then
        local ok_u, parent = pcall(function() return seg.segmented_unit end)
        local up = (ok_u and parent and parent.valid and seg_head_pos(parent)) or seg.position
        local d = util.dist2(seg.position, p)
        if not bd or d < bd then
          local ok_pr, pr = pcall(function() return parent and parent.valid and parent.prototype or nil end)
          local name = (ok_pr and pr and util.try_get(pr, "name")) or seg.name or "demolisher"
          best, bd = { name = name, type = "segmented-unit", position = up, max_health = 30000, valid = true }, d
        end
      end
    end
  end
  if best then return best end
  -- 3) 兼容旧版或测试替身中的 type="segmented-unit"
  local okd, demos = pcall(function()
    return surf.find_entities_filtered {
      position = p, radius = demo_r, force = "enemy", type = "segmented-unit", limit = 1,
    }
  end)
  if okd and demos and demos[1] and demos[1].valid then return demos[1] end
  return nil
end

local function find_hostile_threat(c, p, ignore_egg_raft)
  -- 1) 优先探测 Vulcanus 毁灭者（segmented-unit，射程与喷发范围可达 ~36 格）
  local demo_r = math.max(cfg().threat_radius or 18, 36)
  local demo = find_nearby_demolisher(c.surface, p, demo_r)
  if demo then return demo end
  -- 2) 常规敌对威胁（含 Nauvis 虫族/虫塔、Gleba spider-unit 五足兽）；find_nearest_enemy 天然排除 neutral（如 fulgoran-ruin-attractor）
  local enemy = c.surface.find_nearest_enemy { position = p, max_distance = cfg().threat_radius, force = c.force }
  if enemy and enemy.valid and enemy.force.name ~= "neutral" and enemy.name ~= "fulgoran-ruin-attractor" then
    if ignore_egg_raft and (enemy.name == "gleba-spawner-small" or enemy.name == "gleba-spawner") then
      local mobs = c.surface.find_entities_filtered {
        position = p, radius = cfg().threat_radius, force = "enemy",
        type = { "unit", "spider-unit", "turret", "segmented-unit" }, limit = 1,
      }
      if mobs and mobs[1] and mobs[1].valid then return mobs[1] end
      return nil
    end
    return enemy
  end
  return nil
end

local function combat_check(a)
  local c = a.entity
  local p = c.position
  local ignore_raft = (a.task and a.task.kind == "harvest_egg_raft")
    or (c.surface.map_gen_settings and c.surface.map_gen_settings.no_enemies_mode == true)
  local enemy = find_hostile_threat(c, p, ignore_raft)
  if enemy then
    auto_equip(c)
    local ratio = c.health / c.max_health
    if a.state ~= "COMBAT" and a.state ~= "FLEEING" then
      a.saved_state = a.state
      Q.push("agent_threat", { agent = a.id, enemy = enemy.name, surface = c.surface.name, pos = { x = util.round(p.x, 1), y = util.round(p.y, 1) }, health = util.round(ratio, 2) },
        { key = "threat:" .. a.id, cooldown = cfg().damage_cooldown_ticks, prio = Q.PRIO_HIGH })
    end
    a.combat_until = game.tick + 120
    local nearby = c.surface.count_entities_filtered { position = p, radius = cfg().threat_radius, force = "enemy", limit = 4 }
    -- 毁灭者（segmented-unit / segment）、虫巢（unit-spawner）与重型五足兽（巨步者等 max_health >= 1000）一律立即撤离，不拿冲锋枪硬拼
    local heavy_sa = enemy.type == "segmented-unit" or enemy.type == "segment"
      or (enemy.type == "spider-unit" and (enemy.max_health or 0) >= 1000)
    local stand_and_fight = cfg().defend and armed(c) and ratio > math.max(cfg().flee_health, 0.50)
      and nearby <= 3 and enemy.type ~= "unit-spawner" and not heavy_sa
    if stand_and_fight then
      a.state = "COMBAT"
      a.flee_to = nil
      c.walking_state = { walking = false, direction = defines.direction.north }
      c.shooting_state = { state = defines.shooting.shooting_enemies, position = enemy.position }
    else
      local was_flee = (a.state == "FLEEING")
      a.state = "FLEEING"
      if not was_flee and a.task and a.task.kind == "build" and a.task.idx then
        local job = B.get_job(a.task.job)
        local ent = job and job.entities and job.entities[a.task.idx]
        if ent then
          if util.dist(enemy.position, ent.pos) <= 32 or util.dist(p, ent.pos) <= 32 then
            -- 敌人就在建造目标附近（32 格内）：累计目标撤退次数
            a.task.flee_tries = (a.task.flee_tries or 0) + 1
          else
            -- 赶路途中撞见拦路虫巢：给一个越绕越宽（70~145 格）且往前越过虫巢的侧翼绕行点（左右交替），避免直线反复撞回同一个虫巢
            a.task.transit_flees = (a.task.transit_flees or 0) + 1
            local gx, gy = ent.pos.x - p.x, ent.pos.y - p.y
            local gl = math.sqrt(gx * gx + gy * gy)
            if gl > 1 then
              local side = (a.task.transit_flees % 2 == 1) and 1 or -1
              local px, py = -gy / gl * side, gx / gl * side
              local lateral = 70 + 25 * math.min(3, math.floor((a.task.transit_flees - 1) / 2))
              local step_fwd = math.min(75, gl * 0.45)
              local cand = {
                x = enemy.position.x + px * lateral + gx / gl * step_fwd * 0.5,
                y = enemy.position.y + py * lateral + gy / gl * step_fwd * 0.5,
              }
              local det = c.surface.find_non_colliding_position("character", cand, 24, 0.5)
              if det then
                a.task.away = det
                a.task.away_tol = 6.0
              end
            end
          end
        end
      end
      local ep = enemy.position
      local dx, dy = p.x - ep.x, p.y - ep.y
      local len = math.sqrt(dx * dx + dy * dy)
      if len < 0.01 then dx, dy, len = 0, 1, 1 end
      -- 撤退方向偏向基地 home（靠近己方炮塔），并落到可站立位置
      local vx, vy = dx / len, dy / len
      if a.home then
        local hx, hy = a.home.x - p.x, a.home.y - p.y
        local hl = math.sqrt(hx * hx + hy * hy)
        if hl > 4 then vx, vy = vx * 0.55 + hx / hl * 0.45, vy * 0.55 + hy / hl * 0.45 end
      end
      local vl = math.sqrt(vx * vx + vy * vy)
      if vl < 0.01 then vx, vy, vl = 0, 1, 1 end
      local ux, uy = vx / vl, vy / vl
      -- 优先选眼前 2~5 格真正可通行的撤退方向（避开湖岸/悬崖/围墙，绝不面朝湖水死顶着跑不掉）
      local surf = c.surface
      local function can_walk_dir(rx, ry)
        return surf.can_place_entity { name = "character", position = { x = p.x + rx * 2, y = p.y + ry * 2 } }
          and surf.can_place_entity { name = "character", position = { x = p.x + rx * 4.5, y = p.y + ry * 4.5 } }
      end
      local angles = { 0, 0.7854, -0.7854, 1.5708, -1.5708, 2.3562, -2.3562, 3.1416 }
      local bx, by = ux, uy
      -- 若刚才撤退卡过，把偏转顺序偏移，避免 15 tick 后又把方向重置回死角
      local shift = (a.flee_stuck or 0) % #angles
      for k = 0, #angles - 1 do
        local ang = angles[(k + shift) % #angles + 1]
        local ca, sa = math.cos(ang), math.sin(ang)
        local rx, ry = ux * ca - uy * sa, ux * sa + uy * ca
        if can_walk_dir(rx, ry) then
          bx, by = rx, ry
          break
        end
      end
      local want = { x = p.x + bx * 24, y = p.y + by * 24 }
      local safe = surf.find_non_colliding_position("character", want, 12, 0.5)
      if not was_flee or not a.flee_to or (a.flee_stuck or 0) > 0 or util.dist(p, a.flee_to) < 3 then
        a.flee_to = safe or want
      end
      c.shooting_state = { state = defines.shooting.not_shooting, position = p }
    end
    if ratio < 0.5 then
      Q.push("agent_low_health", { agent = a.id, health = util.round(ratio, 2) }, { key = "lowhp:" .. a.id, cooldown = 3600, prio = Q.PRIO_HIGH })
    end
    return true
  end
  if (a.state == "COMBAT" or a.state == "FLEEING") and game.tick >= (a.combat_until or 0) then
    stop_motion(a)
    a.state = a.saved_state or "IDLE"
    a.saved_state = nil
    a.flee_to = nil
    a.flee_stuck = 0
    a.flee_last_pos = nil
    a.flee_check_tick = nil
    if a.task then a.task.walking = nil end
    if a.goal then request_path(a) end
  end
  return a.state == "COMBAT" or a.state == "FLEEING"
end

---------------------------------------------------------------------------
-- 任务步骤：每个返回 "running" / "done" / "failed", 原因
---------------------------------------------------------------------------

--- 统一表面比对：支持 nil（任意）、整数 surface.index（builder.lua job.surface）、字符串 surface.name（defense/terrain）、以及 LuaSurface 对象
local function same_surface(c, s)
  if s == nil then return true end
  local tp = type(s)
  if tp == "number" then return c.surface.index == s end
  if tp == "userdata" then return c.surface == s end
  return c.surface.name == s
end

local steps = {}

steps["goto"] = function(a, t)
  local r = go(a, t, util.pos(t.position), t.radius or 1.5)
  if r == "arrived" then return "done" end
  if r == "failed" then return "failed", "unreachable" end
  return "running"
end

function steps.patrol(a, t)
  t.i = t.i or 1
  t.loop = t.loop or 1
  local pts = t.points
  if not pts or #pts == 0 then return "done" end
  local r = go(a, t, util.pos(pts[t.i]), t.radius or 2)
  if r == "arrived" then
    t.i = t.i + 1
    if t.i > #pts then
      t.i = 1
      t.loop = t.loop + 1
      if t.loops and t.loop > t.loops then return "done" end
    end
  elseif r == "failed" then
    return "failed", "unreachable"
  end
  return "running"
end

function steps.wait(a, t)
  t.until_tick = t.until_tick or (game.tick + (t.ticks or 60))
  a.state = "IDLE"
  if game.tick >= t.until_tick then return "done" end
  return "running"
end

function steps.follow(a, t)
  local pl = game.get_player(t.player)
  if not pl or not pl.connected then return "failed", "player_offline" end
  t.until_tick = t.until_tick or (game.tick + (t.ticks or 18000))
  if game.tick >= t.until_tick then return "done" end
  local c = a.entity
  if pl.surface ~= c.surface then return "failed", "surface_mismatch" end
  local d = t.distance or 4
  if util.dist(c.position, pl.position) > d + 2 or t.walking then
    if t.walking and a.goal and util.dist(a.goal, pl.position) > 3 then t.walking = nil end
    go(a, t, pl.position, d)
  else
    a.state = "IDLE"
  end
  return "running"
end

--- 挖掘：资源 / 树 / 石，count 次
local function do_mining(a, t, target)
  local c = a.entity
  local reach = target.type == "resource" and c.resource_reach_distance or c.reach_distance
  if util.dist(c.position, target.position) > reach - 0.5 then
    local r = go(a, t, target.position, math.max(1, reach - 1.5))
    if r == "failed" then return "failed" end
    return "walking"
  end
  t.walking = nil
  c.walking_state = { walking = false, direction = defines.direction.north }
  if not a.mining or a.mining.target ~= target then
    a.mining = { target = target, left = mining_ticks(c, target) }
  end
  a.state = target.type == "resource" and "MINING" or "CLEARING"
  a.mining.left = a.mining.left - 1
  if a.mining.left <= 0 then
    finish_mine(c, target)
    a.mining = nil
    return "mined"
  end
  return "mining"
end

local function ent_pos_key(e)
  return tostring(e.unit_number or (util.round(e.position.x, 1) .. ":" .. util.round(e.position.y, 1)))
end

local function mineable_names_for(etype, item)
  local by_item = MINEABLE_NAMES_CACHE[etype]
  if not by_item then
    by_item = {}
    MINEABLE_NAMES_CACHE[etype] = by_item
  end
  local key = item or ""
  local names = by_item[key]
  if names then return names end
  names = {}
  for _, name in ipairs(util.sorted_keys(prototypes.entity)) do
    local proto = prototypes.entity[name]
    if proto and proto.type == etype then
      local mp = proto.mineable_properties
      if mp and mp.minable then
        local ok = not item
        if item then
          for _, pr in ipairs(mp.products or {}) do
            if pr.name == item then
              ok = true
              break
            end
          end
        end
        if ok then names[#names + 1] = name end
      end
    end
  end
  by_item[key] = names
  return names
end

-- 以 origin 为圆心从小到大扩半径搜索；只把真正落在当前半径内的实体交给回调筛选。
-- 第一个出现合格目标的环里的最近者，就是整个 max_radius 内的最近者。
local function find_in_growing_radius(surface, origin, max_radius, filter, accept)
  local r = math.min(16, max_radius)
  while true do
    filter.position = origin
    filter.radius = r
    local found = surface.find_entities_filtered(filter)
    local r2 = r * r
    local cands = {}
    for _, e in pairs(found or {}) do
      if util.dist2(e.position, origin) <= r2 and accept(e) then
        cands[#cands + 1] = e
      end
    end
    if #cands > 0 or r >= max_radius then return cands end
    r = math.min(max_radius, r * 2)
  end
end

function steps.mine(a, t)
  local c = a.entity
  if t.until_item and t.until_count and c.get_item_count(t.until_item) >= t.until_count then
    return "done"
  end
  t.left = t.left or (t.count or 10)
  if t.left <= 0 then return "done" end
  t.skip_units = t.skip_units or {}
  if not (t.target and t.target.valid) then
    local center = t.position and util.pos(t.position) or c.position
    local names
    if t.resource then
      names = { t.resource }
    else
      names = mineable_names_for(t.entity_type or "resource", t.until_item)
    end
    local cands = {}
    if #names > 0 then
      local filter = { name = names }
      if not t.resource then filter.type = t.entity_type or "resource" end
      local domain_r = t.radius or 12
      local domain_r2 = domain_r * domain_r
      local max_r = util.dist(c.position, center) + domain_r
      cands = find_in_growing_radius(c.surface, c.position, max_r, filter, function(e)
        if util.dist2(e.position, center) > domain_r2 then return false end
        for _, area in ipairs(t.exclude_areas or {}) do
          local p = e.position
          if p.x >= area[1] and p.y >= area[2] and p.x <= area[3] and p.y <= area[4] then
            return false
          end
        end
        return not t.skip_units[ent_pos_key(e)]
      end)
    end
    if #cands == 0 then return (t.count and t.left < t.count) and "done" or "failed", "no_target" end
    t.target = c.surface.get_closest(c.position, cands)
    t.walking = nil
  end
  local r = do_mining(a, t, t.target)
  if r == "failed" then
    if t.target and t.target.valid then t.skip_units[ent_pos_key(t.target)] = true end
    t.target = nil
    t.fails = (t.fails or 0) + 1
    if t.fails >= 6 then return (t.count and t.left < t.count) and "done" or "failed", "unreachable" end
    return "running"
  end
  if r == "mined" then
    t.left = t.left - 1
    if not t.target.valid then t.target = nil end
    if t.until_item and t.until_count and c.get_item_count(t.until_item) >= t.until_count then
      return "done"
    end
  end
  return "running"
end

function steps.harvest_egg_raft(a, t)
  local c = a.entity
  local want = t.until_count or 3
  if c.get_item_count("pentapod-egg") >= want then
    c.shooting_state = { state = defines.shooting.not_shooting, position = c.position }
    return "done"
  end
  t.skip_units = t.skip_units or {}
  -- 1) Pick up any dropped pentapod-egg item-entity nearby first.
  local drops = c.surface.find_entities_filtered { position = c.position, radius = 32, type = "item-entity" }
  local egg_drops = {}
  for _, d in pairs(drops) do
    if d.valid and d.stack and d.stack.valid_for_read and d.stack.name == "pentapod-egg"
        and not t.skip_units[ent_pos_key(d)] then
      egg_drops[#egg_drops + 1] = d
    end
  end
  if #egg_drops > 0 then
    c.shooting_state = { state = defines.shooting.not_shooting, position = c.position }
    local drop = c.surface.get_closest(c.position, egg_drops)
    if util.dist(c.position, drop.position) > c.reach_distance - 1 then
      local r = go(a, t, drop.position, math.max(1.5, c.reach_distance - 2))
      if r == "failed" then
        t.skip_units[ent_pos_key(drop)] = true
      end
      return "running"
    end
    t.walking = nil
    c.walking_state = { walking = false, direction = defines.direction.north }
    c.mine_entity(drop, true)
    if c.get_item_count("pentapod-egg") >= want then return "done" end
    return "running"
  end
  -- 2) Locate nearest egg raft and break it (vanilla bare-handed melee when unarmed — zero free weapons/ammo).
  auto_equip(c)
  local has_weapon = armed(c)
  if not (t.target and t.target.valid) then
    t.target = nil
    c.shooting_state = { state = defines.shooting.not_shooting, position = c.position }
    local center = t.position and util.pos(t.position) or c.position
    local radius = t.radius or 512
    local cands = {}
    for _, name in ipairs({ "gleba-spawner-small", "gleba-spawner" }) do
      for _, e in pairs(c.surface.find_entities_filtered { position = center, radius = radius, name = name }) do
        if e.valid and not t.skip_units[ent_pos_key(e)] then
          cands[#cands + 1] = e
        end
      end
      if #cands > 0 then break end
    end
    if #cands == 0 then
      return (c.get_item_count("pentapod-egg") > 0) and "done" or "failed", "no_egg_raft"
    end
    t.target = c.surface.get_closest(c.position, cands)
    t.walking = nil
    t.shoot_ticks = 0
    t.start_hp = t.target.health
  end
  local raft = t.target
  local d = util.dist(c.position, raft.position)
  local bb = raft.bounding_box
  local rad = bb and math.max(bb.right_bottom.x - bb.left_top.x, bb.right_bottom.y - bb.left_top.y) * 0.5 or 1.4
  local engage_d = has_weapon and 12.5 or (rad + 1.5)
  local walk_r = has_weapon and 10.5 or math.max(1.8, rad + 0.8)
  if d > engage_d then
    c.shooting_state = { state = defines.shooting.not_shooting, position = c.position }
    local r = go(a, t, raft.position, walk_r)
    if r == "failed" or (r == "done" and util.dist(c.position, raft.position) > engage_d + 0.25) then
      t.skip_units[ent_pos_key(raft)] = true
      t.target = nil
      t.fails = (t.fails or 0) + 1
      if t.fails >= 4 then return "failed", "unreachable" end
    end
    return "running"
  end
  t.walking = nil
  c.walking_state = { walking = false, direction = defines.direction.north }
  a.state = "MINING"
  if has_weapon then
    c.selected_gun_index = 1
  end
  c.selected = raft
  c.shooting_state = { state = defines.shooting.shooting_enemies, position = raft.position }
  t.shoot_ticks = (t.shoot_ticks or 0) + 1
  if (not has_weapon and t.shoot_ticks == 120 and raft.health >= (t.start_hp or raft.health) - 1.0)
      or t.shoot_ticks > 2400 then
    c.shooting_state = { state = defines.shooting.not_shooting, position = c.position }
    t.skip_units[ent_pos_key(raft)] = true
    t.target = nil
    t.shoot_ticks = 0
    t.start_hp = nil
  end
  return "running"
end

local function natural_mineable_names()
  local names = {}
  for _, etype in ipairs(NATURAL_TYPES) do
    for _, name in ipairs(mineable_names_for(etype, nil)) do
      names[#names + 1] = name
    end
  end
  return names
end

function steps.clear_area(a, t)
  local c = a.entity
  if not (t.target and t.target.valid) then
    local area = util.area(t.area)
    local names = natural_mineable_names()
    local list = {}
    if #names > 0 then
      local lt, rb = area.left_top, area.right_bottom
      local max_r = 0
      for _, x in ipairs({ lt.x, rb.x }) do
        for _, y in ipairs({ lt.y, rb.y }) do
          local d2 = (x - c.position.x) ^ 2 + (y - c.position.y) ^ 2
          if d2 > max_r then max_r = d2 end
        end
      end
      max_r = math.sqrt(max_r)
      if max_r > 0 then
        list = find_in_growing_radius(c.surface, c.position, max_r,
          { type = NATURAL_TYPES, name = names }, function(e)
            local p = e.position
            return p.x >= lt.x and p.y >= lt.y and p.x <= rb.x and p.y <= rb.y
          end)
      end
    end
    if #list == 0 then return "done" end
    t.target = c.surface.get_closest(c.position, list)
    t.walking = nil
  end
  local r = do_mining(a, t, t.target)
  if r == "failed" then t.target = nil; t.fails = (t.fails or 0) + 1 end
  if (t.fails or 0) > 8 then return "failed", "unreachable" end
  return "running"
end

--- 从附近箱子补给物品（人类箱子也可取，但从不往里乱放）
local function find_container_with(c, item, center, radius)
  local best, best_d = nil, nil
  for _, e in pairs(c.surface.find_entities_filtered { position = center, radius = radius, force = c.force, type = CONTAINER_TYPES }) do
    local inv = e.get_inventory(defines.inventory.chest)
    if inv and inv.get_item_count(item) > 0 then
      local d = util.dist2(e.position, c.position)
      if not best_d or d < best_d then best, best_d = e, d end
    end
  end
  return best
end

--- 先在附近 supply_radius 里找，找不到再到 supply_far_radius（至少 1200 格）里找
local function find_supply(c, item, center)
  local far = math.max(cfg().supply_far_radius or 1200, 1200)
  return find_container_with(c, item, center, cfg().supply_radius)
    or find_container_with(c, item, center, far)
end

local JUNK_ITEMS = { "wood", "stone", "coal", "iron-ore", "copper-ore" }

--- 背包快满时，把砍树/挖石攒下的非需求杂物放进身边的 AI 箱子（绝不往人类箱子里放）
local function dump_junk_into(c, chest, keep)
  if not (chest and chest.valid and B.is_ai_built(chest)) then return 0 end
  local inv = chest.get_inventory(defines.inventory.chest)
  if not inv then return 0 end
  local dumped = 0
  for _, name in ipairs(JUNK_ITEMS) do
    if not (keep and keep[name]) then
      local have = c.get_item_count(name)
      if have > 0 then
        local mv = inv.insert { name = name, count = have }
        if mv > 0 then
          c.remove_item { name = name, count = mv }
          dumped = dumped + mv
        end
      end
    end
  end
  return dumped
end

--- 这个任务还缺、而且箱子里能找到的物品：{物品 = 目标总件数}
local function job_shortfall(c, job)
  local want = {}
  for item, n in pairs(B.pending_needs(job)) do
    if c.get_item_count(item) < n and find_supply(c, item, c.position) then want[item] = n end
  end
  return want
end

function steps.supply(a, t)
  local c = a.entity
  t.items = t.items or {}
  t.moved_total = t.moved_total or 0
  local item, need = nil, 0
  for _, name in ipairs(util.sorted_keys(t.items)) do
    local n = t.items[name]
    local have = c.get_item_count(name)
    if have < n then item, need = name, n - have; break end
  end
  if not item then
    auto_equip(c)
    return "done"
  end
  if not (t.from and t.from.valid) then
    local center = t.position and util.pos(t.position) or c.position
    t.from = t.radius and find_container_with(c, item, center, t.radius) or find_supply(c, item, center)
    t.walking = nil
    if not t.from then
      t.items[item] = nil
      t.unavailable = t.unavailable or {}
      t.unavailable[item] = need
      if not next(t.items) then
        if t.moved_total > 0 then auto_equip(c); return "done" end
        return "failed", "not_found"
      end
      return "running"
    end
  end
  a.state = "SUPPLYING"
  if util.dist(c.position, t.from.position) > c.reach_distance - 1 then
    local r = go(a, t, t.from.position, c.reach_distance - 2)
    if r == "failed" then t.from = nil end
    return "running"
  end
  local main = c.get_main_inventory()
  if main and main.count_empty_stacks() < 4 then
    dump_junk_into(c, t.from, t.items)
  end
  local inv = t.from.get_inventory(defines.inventory.chest)
  local take = math.min(need, inv.get_item_count(item))
  if take > 0 then
    local moved = c.insert { name = item, count = take }
    if moved > 0 then
      inv.remove { name = item, count = moved }
      t.moved_total = t.moved_total + moved
    end
    if moved < take then
      -- 背包已满：如果这趟已经拿到部分材料就先回去建，建完腾出格子后再跑下一趟
      if t.moved_total > 0 then
        auto_equip(c)
        return "done"
      end
      return "failed", "inventory_full"
    end
  end
  t.from = nil
  return "running"
end

function steps.take(a, t)
  t.position = t.position or a.entity.position
  return steps.supply(a, t)
end

local function name_set(list)
  if not list then return nil end
  local s = {}
  if type(list) == "string" then
    s[list] = true
    return s
  end
  for k, v in pairs(list) do
    if type(k) == "number" and type(v) == "string" then s[v] = true
    elseif type(k) == "string" and v then s[k] = true end
  end
  return next(s) and s or nil
end

local function put_inventory(target, slot)
  if slot == "fuel" then return target.get_fuel_inventory() end
  if slot == "chest" then return target.get_inventory(defines.inventory.chest) end
  if slot == "input" then
    return target.get_inventory(defines.inventory.crafter_input)
      or target.get_inventory(defines.inventory.lab_input)
      or target.get_inventory(defines.inventory.chest)
  end
  return target.get_inventory(defines.inventory.chest)
end

local function collect_inventory(target, slot)
  if slot == "fuel" then return target.get_fuel_inventory() end
  if slot == "input" then
    return target.get_inventory(defines.inventory.crafter_input)
      or target.get_inventory(defines.inventory.lab_input)
  end
  return target.get_inventory(defines.inventory.crafter_output)
    or target.get_inventory(defines.inventory.chest)
end

local function put_into_entity(c, target, items, slot, fill_to)
  local inv = put_inventory(target, slot)
  local moved_any = 0
  for _, name in ipairs(util.sorted_keys(items or {})) do
    local want = items[name]
    if fill_to then
      local cur = inv and inv.get_item_count(name) or target.get_item_count(name)
      want = math.max(0, want - cur)
    end
    local have = math.min(want, c.get_item_count(name))
    if have > 0 then
      local moved = 0
      if inv then
        moved = inv.insert { name = name, count = have }
      else
        moved = target.insert { name = name, count = have }
      end
      if moved > 0 then
        c.remove_item { name = name, count = moved }
        moved_any = moved_any + moved
      end
    end
  end
  return moved_any
end

local function has_any_put_item(c, items)
  for name, n in pairs(items or {}) do
    if n > 0 and c.get_item_count(name) > 0 then return true end
  end
  return false
end

function steps.put(a, t)
  local c = a.entity
  local multi = (t.targets ~= nil) or (t.radius ~= nil)
  if not multi then
    local pos = util.pos(t.position)
    local target = nil
    local flt = { position = pos, radius = t.search_radius or 1.5, force = c.force }
    if t.entity_name then
      flt.name = t.entity_name
      target = c.surface.find_entities_filtered(flt)[1]
    elseif t.entity_type then
      flt.type = t.entity_type
      target = c.surface.find_entities_filtered(flt)[1]
    else
      if not t.slot or t.slot == "chest" then
        target = c.surface.find_entities_filtered { position = pos, radius = t.search_radius or 1.5, force = c.force, type = CONTAINER_TYPES, limit = 1 }[1]
      end
      if not target then
        for _, e in pairs(c.surface.find_entities_filtered(flt)) do
          if e ~= c and e.type ~= "character" and e.type ~= "entity-ghost" then target = e; break end
        end
      end
    end
    if not target then return "failed", "no_container" end
    if util.dist(c.position, target.position) > c.reach_distance - 1 then
      local r = go(a, t, target.position, c.reach_distance - 2)
      if r == "failed" then return "failed", "unreachable" end
      return "running"
    end
    put_into_entity(c, target, t.items, t.slot, t.fill_to)
    return "done"
  end

  -- 多目标投放：按位置清单或半径内同类建筑逐个投放（支持 fill_to 均匀喂矿/喂红瓶）
  if not has_any_put_item(c, t.items) then return "done" end
  t.done_keys = t.done_keys or {}
  if not (t.target and t.target.valid) then
    t.target = nil
    local best, best_d = nil, nil
    if t.targets then
      for i, p in pairs(t.targets) do
        local k = "idx:" .. tostring(i)
        if not t.done_keys[k] then
          local flt = { position = { p[1], p[2] }, radius = 1.5, force = c.force }
          if p[3] then flt.name = p[3] elseif t.entity_name then flt.name = t.entity_name end
          local pick = nil
          for _, e in pairs(c.surface.find_entities_filtered(flt)) do
            if e ~= c and e.type ~= "character" and e.type ~= "entity-ghost" then pick = e; break end
          end
          if not pick then
            t.done_keys[k] = true
          else
            local d = util.dist2(pick.position, c.position)
            if not best_d or d < best_d then best, best_d, t.cur_key = pick, d, k end
          end
        end
      end
    else
      local center = t.position and util.pos(t.position) or c.position
      local flt = { force = c.force }
      if t.entity_name then flt.name = t.entity_name end
      if t.entity_type then flt.type = t.entity_type end
      local nset = name_set(t.entity_names)
      local domain_r = t.radius or 32
      local domain_r2 = domain_r * domain_r
      local max_r = util.dist(c.position, center) + domain_r
      best = c.surface.get_closest(c.position, find_in_growing_radius(
        c.surface, c.position, max_r, flt, function(e)
          if util.dist2(e.position, center) > domain_r2 then return false end
          local k = ent_pos_key(e)
          return e ~= c and e.type ~= "character" and e.type ~= "entity-ghost" and not t.done_keys[k]
            and (not nset or nset[e.name]) and (not t.ai_only or B.is_ai_built(e))
        end))
      if best then t.cur_key = ent_pos_key(best) end
    end
    if not best then return "done" end
    t.target = best
    t.walking = nil
  end
  if util.dist(c.position, t.target.position) > c.reach_distance - 1 then
    local r = go(a, t, t.target.position, c.reach_distance - 2)
    if r == "failed" then
      if t.cur_key then t.done_keys[t.cur_key] = true end
      t.target = nil
      return "running"
    end
    return "running"
  end
  put_into_entity(c, t.target, t.items, t.slot, t.fill_to)
  if t.cur_key then t.done_keys[t.cur_key] = true end
  t.target = nil
  return "running"
end

local COLLECT_TYPES = { "furnace", "assembling-machine", "container", "logistic-container", "mining-drill" }

--- 从周围熔炉/组装机/热矿机/箱子收集成品或燃料（如从热矿机煤圈掏煤时留 keep_min 块防熄火）
function steps.collect(a, t)
  local c = a.entity
  local main = c.get_main_inventory()
  if main and main.count_empty_stacks() == 0 then return "done" end
  local slot = t.slot or "output"
  local keep_min = (slot == "fuel") and (t.keep_min or 5) or (t.keep_min or 0)
  local want_map = (type(t.items) == "table" and next(t.items) ~= nil) and t.items or nil
  local function need_of(name)
    if not want_map then return 1000000 end
    local cap = want_map[name]
    if not cap then return 0 end
    if type(cap) == "boolean" then return 1000000 end
    return math.max(0, cap - c.get_item_count(name))
  end
  if want_map then
    local any_need = false
    for name, _ in pairs(want_map) do
      if need_of(name) > 0 then any_need = true; break end
    end
    if not any_need then return "done" end
  end
  t.done_keys = t.done_keys or {}
  if not (t.target and t.target.valid) then
    t.target = nil
    local center = t.position and util.pos(t.position) or c.position
    local flt = { force = c.force }
    if t.entity_name then flt.name = t.entity_name
    elseif t.entity_types then flt.type = t.entity_types
    elseif not t.entity_names then flt.type = COLLECT_TYPES end
    local nset = name_set(t.entity_names)
    local domain_r = t.radius or 32
    local domain_r2 = domain_r * domain_r
    local max_r = util.dist(c.position, center) + domain_r
    local best = c.surface.get_closest(c.position, find_in_growing_radius(
      c.surface, c.position, max_r, flt, function(e)
        if util.dist2(e.position, center) > domain_r2 then return false end
        local k = ent_pos_key(e)
        if e ~= c and not t.done_keys[k] and (not nset or nset[e.name]) and (not t.ai_only or B.is_ai_built(e)) then
          local inv = collect_inventory(e, slot)
          if inv and #inv > 0 then
            local avail = 0
            local total_in_slot = inv.get_item_count()
            if total_in_slot > keep_min then
              local cmap = util.contents_to_map(inv.get_contents())
              for item_name, cnt in pairs(cmap) do
                if need_of(item_name) > 0 then
                  avail = avail + math.min(cnt, total_in_slot - keep_min)
                end
              end
            end
            if avail > 0 then return true end
          end
        end
        return false
      end))
    if not best then return "done" end
    t.target = best
    t.cur_key = ent_pos_key(best)
    t.walking = nil
  end
  a.state = "SUPPLYING"
  if util.dist(c.position, t.target.position) > c.reach_distance - 1 then
    local r = go(a, t, t.target.position, c.reach_distance - 2)
    if r == "failed" then
      if t.cur_key then t.done_keys[t.cur_key] = true end
      t.target = nil
      return "running"
    end
    return "running"
  end
  local inv = collect_inventory(t.target, slot)
  local full = false
  if inv and #inv > 0 then
    local cmap = util.contents_to_map(inv.get_contents())
    for _, item_name in ipairs(util.sorted_keys(cmap)) do
      local total_now = inv.get_item_count()
      local slack = math.max(0, total_now - keep_min)
      local want = math.min(cmap[item_name], slack, need_of(item_name))
      if want > 0 then
        local moved = c.insert { name = item_name, count = want }
        if moved > 0 then
          inv.remove { name = item_name, count = moved }
        end
        if moved < want then full = true; break end
      end
    end
  end
  if t.cur_key then t.done_keys[t.cur_key] = true end
  t.target = nil
  if full then return "done" end
  return "running"
end

local function credit_puppet_craft(c, recipe_name, crafts)
  local rp = prototypes.recipe[recipe_name]
  if not (rp and crafts and crafts > 0) then return end
  local stats = nil
  pcall(function() stats = c.force.get_item_production_statistics(c.surface) end)
  local produced = {}
  for _, pr in ipairs(rp.products or {}) do
    if pr.type == "item" then
      local amt = pr.amount or math.floor(((pr.amount_min or 1) + (pr.amount_max or 1)) / 2)
      local qty = math.floor(amt * crafts)
      if qty > 0 then
        produced[pr.name] = (produced[pr.name] or 0) + qty
        if stats then pcall(function() stats.on_flow(pr.name, qty) end) end
      end
    end
  end
  if not next(produced) then return end
  -- 独立角色（无 LuaPlayer）手搓不会触发引擎自带的 craft-item 科技触发器；这里按真实搓出的产物与前置补齐等价判定
  for _, tech in pairs(c.force.technologies) do
    if tech.enabled and not tech.researched then
      local tr = util.try_get(tech.prototype, "research_trigger")
      if tr and tr.type == "craft-item" then
        local item_name = (type(tr.item) == "table") and tr.item.name or tr.item
        if item_name and produced[item_name] then
          local prereqs_ok = true
          for _, pre in pairs(tech.prerequisites) do
            if not pre.researched then prereqs_ok = false; break end
          end
          if prereqs_ok then
            local total = produced[item_name]
            if stats then
              local okc, cnt = pcall(function() return stats.get_input_count(item_name) end)
              if okc and cnt and cnt > total then total = cnt end
            end
            if total >= (tr.count or 1) then
              tech.researched = true
              Q.push("research_finished", { tech = tech.name, trigger = "craft-item" }, { prio = Q.PRIO_HIGH })
            end
          end
        end
      end
    end
  end
end

function steps.craft(a, t)
  local c = a.entity
  if not t.started then
    local ok, n = pcall(function() return c.get_craftable_count(t.recipe) end)
    local want = t.count or 1
    if not ok or n <= 0 or (not t.allow_partial and n < want) then return "failed", "cannot_craft" end
    local to_craft = math.min(n, want)
    local ok2, started = pcall(function() return c.begin_crafting { count = to_craft, recipe = t.recipe, silent = true } end)
    if not ok2 or started == 0 then return "failed", "cannot_craft" end
    t.started = true
    t.started_count = started
  end
  a.state = "CRAFTING"
  if c.crafting_queue_size == 0 then
    credit_puppet_craft(c, t.recipe, t.started_count or t.count or 1)
    return "done"
  end
  -- 背包满了游戏会暂停手搓：10 秒没空位就取消手搓、报失败，免得整个队列（含存箱子腾地方的任务）卡死
  -- （2026-11-27 实机第 5 局：石头/铜板塞满背包，角色卡在 CRAFTING 几十分钟，所有施工停摆）
  local main = c.get_main_inventory()
  if main and main.count_empty_stacks() == 0 then
    t.full_since = t.full_since or game.tick
    if game.tick - t.full_since > 600 then
      pcall(function()
        for _ = 1, 20 do
          if c.crafting_queue_size == 0 then break end
          local q = c.crafting_queue
          if not (q and q[1]) then break end
          c.cancel_crafting { index = 1, count = q[1].count }
        end
      end)
      return "failed", "inventory_full"
    end
  else
    t.full_since = nil
  end
  return "running"
end

local FUELS = { "solid-fuel", "coal", "wood", "carbon" }

local function pick_fuel(c, preferred)
  if preferred and c.get_item_count(preferred) > 0 then return preferred end
  for _, f in ipairs(FUELS) do
    if prototypes.item[f] and c.get_item_count(f) > 0 then return f end
  end
  return nil
end

function steps.refuel(a, t)
  local c = a.entity
  local minc = t.min or 5
  local fuel = pick_fuel(c, t.fuel)
  local probe_fuel = fuel or t.fuel or "coal"
  t.skip_units = t.skip_units or {}
  local nset = name_set(t.entity_names)
  if not (t.target and t.target.valid) then
    local center = t.position and util.pos(t.position) or a.home
    local domain_r = t.radius or 32
    local domain_r2 = domain_r * domain_r
    local max_r = util.dist(c.position, center) + domain_r
    local best = c.surface.get_closest(c.position, find_in_growing_radius(
      c.surface, c.position, max_r, { force = c.force }, function(e)
        if util.dist2(e.position, center) > domain_r2 then return false end
        if e.type ~= "character" and e.burner and (not nset or nset[e.name])
            and (not t.ai_only or B.is_ai_built(e)) and not (e.unit_number and t.skip_units[e.unit_number]) then
          local inv = e.get_fuel_inventory()
          if inv and #inv > 0 and inv.get_item_count() < minc and inv.can_insert({ name = probe_fuel, count = 1 }) then
            return true
          end
        end
        return false
      end))
    if not best then return "done" end
    t.target = best
    t.walking = nil
  end
  if not fuel then
    Q.push("agent_missing", { agent = a.id, items = { fuel = t.fuel or "coal" } }, { key = "nofuel:" .. a.id, cooldown = 3600 })
    return "failed", "no_fuel"
  end
  a.state = "REFUELING"
  if util.dist(c.position, t.target.position) > c.reach_distance - 1 then
    local r = go(a, t, t.target.position, c.reach_distance - 2)
    if r == "failed" then t.target = nil; t.fails = (t.fails or 0) + 1 end
    if (t.fails or 0) > 5 then return "failed", "unreachable" end
    return "running"
  end
  local inv = t.target.get_fuel_inventory()
  local want = (t.amount or 10) - inv.get_item_count()
  if want > 0 then
    local n = math.min(want, c.get_item_count(fuel))
    local moved = inv.insert { name = fuel, count = n }
    if moved > 0 then
      c.remove_item { name = fuel, count = moved }
    elseif t.target.unit_number then
      t.skip_units[t.target.unit_number] = true
    end
  end
  t.target = nil
  return "running"
end

--- 维修受损建筑：支持两种模式——① 半径模式（t.position + t.radius）；② 全厂多点清单模式（t.targets = {{x, y, name}...}）。
--- 背包里没有维修包时自动去材料箱取或手搓。
function steps.repair(a, t)
  local c = a.entity
  if not same_surface(c, t.surface) then return "failed", "surface_mismatch" end
  local main = c.get_main_inventory()
  local pack = prototypes.item["repair-pack"] and main and main.find_item_stack("repair-pack") or nil
  if not pack then
    if cfg().auto_supply and not t.asked_pack and find_supply(c, "repair-pack", c.position) then
      t.asked_pack = true
      A.enqueue(a.id, { kind = "supply", items = { ["repair-pack"] = 10 } }, true)
      return "running"
    end
    if cfg().auto_craft and not t.crafted_pack and prototypes.recipe["repair-pack"] then
      t.crafted_pack = true
      local ok, n = pcall(function() return c.get_craftable_count("repair-pack") end)
      if ok and n > 0 then
        A.enqueue(a.id, { kind = "craft", recipe = "repair-pack", count = math.min(n, 5) }, true)
        return "running"
      end
    end
    Q.push("agent_missing", { agent = a.id, items = { ["repair-pack"] = 5 } }, { key = "rep:" .. a.id, cooldown = 3600 })
    return "failed", "no_repair_pack"
  end
  t.asked_pack, t.crafted_pack = nil, nil
  if not (t.target and t.target.valid and t.target.health < t.target.max_health) then
    t.target = nil
    if t.targets then
      -- 多点清单：挑离自己最近的受损目标
      while not t.target do
        local best, bd = nil, nil
        for _, i in ipairs(util.sorted_keys(t.targets)) do
          local p = t.targets[i]
          local d = (p[1] - c.position.x) ^ 2 + (p[2] - c.position.y) ^ 2
          if not bd or d < bd then best, bd = i, d end
        end
        if not best then return "done" end
        local p = t.targets[best]
        local flt = { position = { p[1], p[2] }, radius = 1.0, force = c.force }
        if p[3] then flt.name = p[3] end
        local found = c.surface.find_entities_filtered(flt)
        local pick = nil
        for _, e in pairs(found) do
          if e ~= c and e.is_entity_with_health and e.health and e.health < e.max_health then pick = e; break end
        end
        t.targets[best] = nil
        if pick then
          t.target = pick
          t.walking = nil
        end
      end
    else
      local center = t.position and util.pos(t.position) or c.position
      local domain_r = t.radius or 24
      local domain_r2 = domain_r * domain_r
      local max_r = util.dist(c.position, center) + domain_r
      local best = c.surface.get_closest(c.position, find_in_growing_radius(
        c.surface, c.position, max_r, { force = c.force }, function(e)
          return util.dist2(e.position, center) <= domain_r2
            and e ~= c and e.is_entity_with_health and e.health and e.health < e.max_health
        end))
      if not best then return "done" end
      t.target = best
      t.walking = nil
    end
  end
  a.state = "REPAIRING"
  if util.dist(c.position, t.target.position) > c.reach_distance - 1 then
    local r = go(a, t, t.target.position, c.reach_distance - 2)
    if r == "failed" then
      if t.targets then t.target = nil; return "running" end
      return "failed", "unreachable"
    end
    return "running"
  end
  c.walking_state = { walking = false, direction = defines.direction.north }
  local speed = prototypes.item[pack.name].speed or 1
  local heal = math.min(speed, t.target.max_health - t.target.health)
  t.target.health = t.target.health + heal
  pack.drain_durability(heal)
  return "running"
end

function A.enqueue_repair(id, targets, surface, claim_job_id)
  local a = get(id)
  if a.task and a.task.kind == "repair" and a.task.targets then
    a.task.targets, a.task.target, a.task.walking, a.task.asked_pack, a.task.surface = targets, nil, nil, nil, surface
    if claim_job_id ~= nil then a.task.claim_job_id = claim_job_id end
    return 1
  end
  return A.enqueue(id, { kind = "repair", targets = targets, surface = surface, claim_job_id = claim_job_id })
end

--- 贴脸拆除 AI 建筑（character 模式无作弊替换传送带/分流器，拆下的建筑回角色背包）
function steps.mine_ai(a, t)
  local c = a.entity
  if not same_surface(c, t.surface) then return "failed", "surface_mismatch" end
  if t.surface == nil and a.surface ~= nil and not same_surface(c, a.surface) then
    return "failed", "surface_mismatch"
  end
  local surf = c.surface
  t.boxes = t.boxes or {}
  if not (t.target and t.target.valid) then
    t.target = nil
    local best, bd = nil, nil
    for i, box in pairs(t.boxes) do
      local ar = util.area(box)
      local found = surf.find_entities_filtered { area = ar, force = c.force }
      local any_ai = false
      for _, e in pairs(found) do
        if e.type ~= "character" and e.type ~= "entity-ghost" and B.is_ai_built(e) then
          any_ai = true
          local d = util.dist2(e.position, c.position)
          if not bd or d < bd then best, bd = e, d end
        end
      end
      if not any_ai then t.boxes[i] = nil end
    end
    if not best then return "done" end
    t.target = best
    t.walking = nil
  end
  a.state = "MINING"
  local reach = math.max(2, (c.reach_distance or 10) - 1)
  if util.dist(c.position, t.target.position) > reach then
    local r = go(a, t, t.target.position, reach - 1)
    if r == "failed" then
      t.fails = (t.fails or 0) + 1
      t.target = nil
      if t.fails > 8 then return "failed", "unreachable" end
    end
    return "running"
  end
  stop_motion(a)
  local tgt = t.target
  local un, nm, tp = tgt.unit_number, tgt.name, { x = tgt.position.x, y = tgt.position.y }
  if not c.mine_entity(tgt, false) and tgt.valid then
    c.mine_entity(tgt, true)
  end
  if not tgt.valid then
    B.forget_info(un, nm, tp, surf.index)
  end
  t.target = nil
  return "running"
end

--- 贴脸建造（character 模式任务）
function steps.build(a, t)
  local job = B.get_job(t.job)
  if not job or job.state ~= "running" then return "done" end
  local c = a.entity
  if not same_surface(c, job.surface) then return "failed", "surface_mismatch" end
  if #job.entities == 0 and job.remove_ai then
    t.surface = job.surface
    t.boxes = t.boxes or table.deepcopy(job.remove_ai)
    local state, reason = steps.mine_ai(a, t)
    if state == "done" then B.character_finished(job) end
    return state, reason
  end
  -- 先清理当前目标脚下的树石
  if t.clear and #t.clear > 0 then
    local target = t.clear[#t.clear]
    if not target.valid then
      t.clear[#t.clear] = nil
      return "running"
    end
    local r = do_mining(a, t, target)
    if r == "mined" or r == "failed" then t.clear[#t.clear] = nil end
    return "running"
  end
  -- 同一目标实体跨 far/self_block/away 累计脱困传送超过上限：跳过该格记为 conflict，绝不无限振荡
  if t.idx and t.idx_tp0 and ((a.total_tp or 0) - t.idx_tp0) >= 4 then
    local stuck_ent = job.entities[t.idx]
    if stuck_ent and stuck_ent.status == "pending" then
      B.mark_conflict(job, stuck_ent, { reason = "unreachable_loop" })
    end
    t.idx = nil
    t.idx_tp0 = nil
    t.away = nil
    t.walking = nil
    t.sb_tries = 0
    clear_walk(a)
    return "running"
  end
  -- 同一目标实体多次触发撤退（紧邻虫巢/敌群）：仅将该格及 24 格内确实有敌人守卫的 pending 实体记为 enemy_blocked，绝不误伤安全区
  if t.idx and (t.flee_tries or 0) >= 3 then
    local stuck_ent = job.entities[t.idx]
    if stuck_ent then
      local sx, sy = stuck_ent.pos.x, stuck_ent.pos.y
      local r2 = 24 * 24
      for _, pe in ipairs(job.entities) do
        if pe.status == "pending" then
          local dx, dy = pe.pos.x - sx, pe.pos.y - sy
          if pe == stuck_ent or (dx * dx + dy * dy <= r2 and c.surface.count_entities_filtered {
            position = pe.pos, radius = 24, force = "enemy", limit = 1,
          } > 0) then
            B.mark_conflict(job, pe, { reason = "enemy_blocked" })
          end
        end
      end
    end
    t.idx = nil
    t.idx_tp0 = nil
    t.flee_tries = 0
    t.away = nil
    t.walking = nil
    t.sb_tries = 0
    clear_walk(a)
    return "running"
  end
  -- 赶路两侧绕行仍多次撞虫巢（整条走廊被虫巢封死）：跳过目标及 24 格同簇 pending 实体，绝不无限死循环
  if t.idx and (t.transit_flees or 0) >= 12 then
    local stuck_ent = job.entities[t.idx]
    if stuck_ent then
      local sx, sy = stuck_ent.pos.x, stuck_ent.pos.y
      local r2 = 24 * 24
      for _, pe in ipairs(job.entities) do
        if pe.status == "pending" then
          local dx, dy = pe.pos.x - sx, pe.pos.y - sy
          if dx * dx + dy * dy <= r2 then
            B.mark_conflict(job, pe, { reason = "enemy_on_route" })
          end
        end
      end
    end
    t.idx = nil
    t.idx_tp0 = nil
    t.flee_tries = 0
    t.transit_flees = 0
    t.away = nil
    t.away_tol = nil
    t.walking = nil
    t.sb_tries = 0
    clear_walk(a)
    return "running"
  end
  if t.away then
    local r = go(a, t, t.away, t.away_tol or 0.4)
    if r ~= "walking" then
      t.away = nil
      t.away_tol = nil
    end
    return "running"
  end
  if t.cooldown and game.tick < t.cooldown then return "running" end
  if not t.idx or job.entities[t.idx].status ~= "pending" then
    t.idx = B.nearest_pending(job, c.position)
    t.walking = nil
    t.tries = 0
    t.sb_tries = 0
    t.flee_tries = 0
    t.transit_flees = 0
    t.idx_tp0 = a.total_tp or 0
  end
  if not t.idx then
    B.character_finished(job)
    return "done"
  end
  local ent = job.entities[t.idx]
  local res, info = B.character_try(job, t.idx, c, A.entity_unit_set())
  a.state = "BUILDING"
  if res == "placed" then
    t.idx = nil
    t.cooldown = game.tick + cfg().char_build_interval
    -- 放完建筑腾出了背包格子，允许之前因背包装满暂停补给的物品再次补给；同时清掉 last_supply 避免用完本趟材料后误判补给失败
    t.no_supply_full = nil
    t.last_supply = nil
  elseif res == "exists" or res == "conflict" then
    t.idx = nil
  elseif res == "far" then
    local r = go(a, t, ent.pos, math.max(2, c.build_distance - 2))
    if r == "failed" then
      B.mark_conflict(job, ent, { reason = "unreachable" })
      t.idx = nil
    end
  elseif res == "clear" then
    t.clear = info
  elseif res == "self_block" then
    -- 自己站在建筑占地里：优先挑“既在占地外侧、又仍在 build_distance 建造半径内”的空位，
    -- 防止跳出密集阵列外墙（> build_distance）导致 far ↔ self_block 无限乒乓；
    -- 建造半径内彻底无空位时（被四周建筑封死的单格孤岛），直接跳出并记为 self_trapped 跳过。
    t.sb_tries = (t.sb_tries or 0) + 1
    local box = util.entity_box(prototypes.entity[ent.name], ent.pos, ent.dir)
    local pad_box = util.box_expand(box, 0.5)
    local function outside(pt)
      return pt.x < pad_box.left_top.x or pt.x > pad_box.right_bottom.x
          or pt.y < pad_box.left_top.y or pt.y > pad_box.right_bottom.y
    end
    local reach = (c.build_distance or 10) - 0.5
    local ctr = util.box_center(box)
    local half = math.max(box.right_bottom.x - box.left_top.x, box.right_bottom.y - box.left_top.y) / 2
    local dirs = { { 1, 0 }, { -1, 0 }, { 0, 1 }, { 0, -1 }, { 1, 1 }, { -1, 1 }, { 1, -1 }, { -1, -1 } }
    local pick_in_reach, pick_escape = nil, nil
    for _, step_r in ipairs({ half + 1.2, half + 2.5, half + 4.5, half + 6.5 }) do
      for _, dv in ipairs(dirs) do
        local cand = c.surface.find_non_colliding_position(
          "character", { x = ctr.x + dv[1] * step_r, y = ctr.y + dv[2] * step_r }, 2.5, 0.5
        )
        if cand and outside(cand) then
          if util.dist(cand, ent.pos) <= reach then
            pick_in_reach = cand
            break
          elseif not pick_escape then
            pick_escape = cand
          end
        end
      end
      if pick_in_reach then break end
    end
    if not pick_in_reach and not pick_escape then
      for _, step_r in ipairs({ half + 9.0, half + 14.0 }) do
        for _, dv in ipairs(dirs) do
          local cand = c.surface.find_non_colliding_position(
            "character", { x = ctr.x + dv[1] * step_r, y = ctr.y + dv[2] * step_r }, 4, 0.5
          )
          if cand and outside(cand) then pick_escape = cand; break end
        end
        if pick_escape then break end
      end
    end
    if pick_in_reach then
      if t.sb_tries >= 3 and cfg().allow_unstuck_teleport then
        c.teleport(pick_in_reach)
        a.total_tp = (a.total_tp or 0) + 1
        t.away = nil
        -- 不清零 t.sb_tries：若传送后仍然 self_block，下一次直接记 conflict 绝不死循环
      elseif t.sb_tries >= 5 then
        B.mark_conflict(job, ent, { reason = "self_trapped" })
        t.idx = nil
        t.sb_tries = 0
      else
        t.away = pick_in_reach
      end
    else
      if pick_escape and cfg().allow_unstuck_teleport then
        c.teleport(pick_escape)
        a.total_tp = (a.total_tp or 0) + 1
      end
      B.mark_conflict(job, ent, { reason = "self_trapped" })
      t.idx = nil
      t.away = nil
      t.sb_tries = 0
    end
    t.walking = nil
  elseif res == "player_block" then
    t.tries = (t.tries or 0) + 1
    t.cooldown = game.tick + 60
    if t.tries > 10 then
      B.mark_conflict(job, ent, { reason = "player_standing" })
      t.idx = nil
    end
  elseif res == "missing_opt" then
    -- 炮塔弹匣或机器插件：先尝试去材料箱取一次；箱子里没有或取完后仍不够则跳过附带物资照常放置建筑
    local item = info.item
    t.opt_no_supply = t.opt_no_supply or {}
    if not ent.opt_tried and not t.opt_no_supply[item] and cfg().auto_supply then
      B.mark_opt_tried(ent)
      if find_supply(c, item, c.position) then
        local want = job_shortfall(c, job)
        want[item] = math.max(want[item] or 0, info.count, B.pending_need(job, item))
        A.enqueue(a.id, { kind = "supply", items = want }, true)
        return "running"
      else
        t.opt_no_supply[item] = true
      end
    end
    B.mark_skip_opt(ent)
    return "running"
  elseif res == "missing" then
    local item, count = info.item, info.count
    -- 检查上一趟针对该物品的补给是否完全没拿到（背包彻底满或箱子空），避免死循环
    t.no_supply = t.no_supply or {}
    t.no_supply_full = t.no_supply_full or {}
    if t.last_supply and t.last_supply.item == item then
      if c.get_item_count(item) <= t.last_supply.have then
        if find_supply(c, item, c.position) then
          t.no_supply_full[item] = true
        else
          t.no_supply[item] = true
        end
      end
      t.last_supply = nil
    end
    -- 1) 优先从材料箱取（支持大计划分多趟取料，不设一次性封锁）
    if cfg().auto_supply and not t.no_supply[item] and not t.no_supply_full[item] then
      if find_supply(c, item, c.position) then
        local want = job_shortfall(c, job)
        want[item] = math.max(want[item] or 0, count, B.pending_need(job, item))
        t.last_supply = { item = item, have = c.get_item_count(item) }
        A.enqueue(a.id, { kind = "supply", items = want }, true)
        return "running"
      else
        t.no_supply[item] = true
      end
    end
    -- 2) 箱子里没有时尝试手搓
    t.crafted = t.crafted or {}
    if cfg().auto_craft and not t.crafted[item] and prototypes.recipe[item] then
      t.crafted[item] = true
      local need = B.pending_need(job, item) - c.get_item_count(item)
      local ok, n = pcall(function() return c.get_craftable_count(item) end)
      if ok and n > 0 and need > 0 then
        A.enqueue(a.id, { kind = "craft", recipe = item, count = math.min(n, need) }, true)
        return "running"
      end
    end
    -- 3) 记为缺料，继续放别的
    B.mark_missing(job, t.idx, item, count)
    t.idx = nil
  end
  return "running"
end

--- 改地形（character 模式，支持全星球与 Aquilo 二阶段 ice-platform → concrete）：
---   Pass 1: t.cliffs (cliff-explosives) + t.tiles (t.tile_item，默认 landfill，支持 foundation / ice-platform / artificial-*-soil)
---   Pass 2: t.overlay_tiles (t.overlay_item，如 Aquilo concrete / refined-concrete；Pass 1 铺完的格子自动追加进 Pass 2)
local TERRA_ITEM = { tile = "landfill", cliff = "cliff-explosives" }

local function tile_can_place_item(surf, x, y, item_name)
  local it = prototypes.item[item_name]
  local pr = it and it.place_as_tile_result
  if not pr or not pr.result then return nil end
  local res_name = (type(pr.result) == "string") and pr.result or pr.result.name
  local tile = surf.get_tile(x, y)
  if not tile.valid or tile.name == "out-of-map" or tile.name == res_name then return nil end
  local tc = pr.tile_condition
  if type(tc) == "table" and next(tc) ~= nil then
    for _, cond_tile in pairs(tc) do
      local cname = (type(cond_tile) == "string") and cond_tile or ((type(cond_tile) == "table" or type(cond_tile) == "userdata") and cond_tile.name) or nil
      if cname == tile.name then return res_name end
    end
    return nil
  end
  local okm, cm = pcall(function() return tile.prototype.collision_mask end)
  local layers = (okm and type(cm) == "table" and type(cm.layers) == "table") and cm.layers or {}
  local cond = pr.condition and pr.condition.layers
  if type(cond) == "table" and next(cond) ~= nil then
    local hit = false
    for layer, _ in pairs(cond) do
      if layers[layer] then hit = true; break end
    end
    if pr.invert then
      if not hit then return nil end
    else
      if hit then return nil end
    end
  end
  return res_name
end

local function terra_next(t, c)
  local best, bk, bd = nil, nil, nil
  -- Pass 1（悬崖 + 基础填海/冰台）全部完成后再做 Pass 2（Aquilo 混凝土覆盖）
  for _, k in ipairs({ "cliffs", "tiles" }) do
    local tbl = t[k]
    if tbl then
      for _, i in ipairs(util.sorted_keys(tbl)) do
        local p = tbl[i]
        local d = (p[1] + 0.5 - c.position.x) ^ 2 + (p[2] + 0.5 - c.position.y) ^ 2
        if not bd or d < bd then best, bk, bd = i, k, d end
      end
    end
  end
  if best then return best, bk end
  local ov = t.overlay_tiles
  if ov then
    for _, i in ipairs(util.sorted_keys(ov)) do
      local p = ov[i]
      local d = (p[1] + 0.5 - c.position.x) ^ 2 + (p[2] + 0.5 - c.position.y) ^ 2
      if not bd or d < bd then best, bk, bd = i, "overlay_tiles", d end
    end
  end
  return best, bk
end

function steps.terraform(a, t)
  local c = a.entity
  if not same_surface(c, t.surface) then return "failed", "surface_mismatch" end
  local surf = c.surface
  t.tiles = t.tiles or {}
  t.overlay_tiles = t.overlay_tiles or {}
  t.cliffs = t.cliffs or {}
  if t.cooldown and game.tick < t.cooldown then return "running" end
  if not t.cur then
    local i, k = terra_next(t, c)
    if not i then return "done" end
    t.cur, t.kind_cur = i, k
    t.walking = nil
  end
  local p = t[t.kind_cur][t.cur]
  if not p then t.cur = nil; return "running" end
  local is_cliff = t.kind_cur == "cliffs"
  local is_overlay = t.kind_cur == "overlay_tiles"
  local target = is_cliff and { x = p[1], y = p[2] } or { x = p[1] + 0.5, y = p[2] + 0.5 }
  local tile_item = is_overlay and (t.overlay_item or "concrete") or (t.tile_item or TERRA_ITEM.tile)
  local item = is_cliff and TERRA_ITEM.cliff or tile_item
  local res_tile = nil
  -- 已经不用做了（别人填了 / 悬崖已经没了 / 地块不再满足铺设条件）
  if is_cliff then
    if not surf.find_entities_filtered { type = "cliff", position = target, radius = 0.6, limit = 1 }[1] then
      t[t.kind_cur][t.cur] = nil; t.cur = nil; return "running"
    end
  else
    res_tile = tile_can_place_item(surf, p[1], p[2], tile_item)
    if not res_tile then
      t[t.kind_cur][t.cur] = nil; t.cur = nil; return "running"
    end
  end
  local free = cfg().free_materials == true
  if not free and c.get_item_count(item) == 0 then
    local left = 0
    for _ in pairs(t[t.kind_cur]) do left = left + 1 end
    if cfg().auto_supply and not (t.asked and t.asked[item]) and find_supply(c, item, c.position) then
      t.asked = t.asked or {}
      t.asked[item] = true
      A.enqueue(a.id, { kind = "supply", items = { [item] = left } }, true)
      return "running"
    end
    t.unavailable = { [item] = left }
    Q.push("agent_missing", { agent = a.id, items = { [item] = left } }, { key = "terra:" .. a.id .. item, cooldown = 3600 })
    return "failed", "missing_" .. item
  end
  a.state = "TERRAFORMING"
  local reach = math.max(3, (c.build_distance or 10) - 1)
  if util.dist(c.position, target) > reach then
    local r = go(a, t, target, reach - 1.5)
    if r == "failed" then
      t.fails = (t.fails or 0) + 1
      t[t.kind_cur][t.cur] = nil
      t.cur = nil
      if t.fails > 20 then return "failed", "unreachable" end
    end
    return "running"
  end
  stop_motion(a)
  if not free then c.remove_item { name = item, count = 1 } end
  if is_cliff then
    surf.create_entity { name = "cliff-explosives", position = c.position, target = target, source = c,
      force = c.force, speed = 0.3 }
  else
    surf.set_tiles({ { name = res_tile, position = { p[1], p[2] } } }, true, true, true, true)
    -- Aquilo 二阶段：Pass 1 铺完 ice-platform 后自动追加进 Pass 2 盖 concrete
    if not is_overlay and t.overlay_item then
      t.overlay_tiles[#t.overlay_tiles + 1] = { p[1], p[2] }
    end
  end
  t[t.kind_cur][t.cur] = nil
  t.cur = nil
  t.done_n = (t.done_n or 0) + 1
  if t.asked and c.get_item_count(item) == 0 then
    t.asked[item] = nil
  end
  t.cooldown = game.tick + (cfg().char_build_interval or 6)
  return "running"
end

--- 排改地形任务；已经有没做完的 terraform 任务就换成新的清单（指挥官每次执行计划都会重新下单）
function A.enqueue_terraform(id, tiles, cliffs, tile_item, overlay_item, overlay_tiles, surface, claim_job_id, request_id)
  local a = get(id)
  local ov = overlay_tiles or {}
  local task = {
    kind = "terraform", tiles = tiles, cliffs = cliffs, tile_item = tile_item,
    overlay_item = overlay_item, overlay_tiles = ov, surface = surface,
    claim_job_id = claim_job_id, request_id = request_id,
  }
  if request_id ~= nil then
    if a.task and a.task.kind == "terraform" and a.task.request_id == request_id then return 1 end
    for _, q in ipairs(a.tasks) do
      if q.kind == "terraform" and q.request_id == request_id then return #a.tasks end
    end
    return A.enqueue(id, task)
  end
  if a.task and a.task.kind == "terraform" and a.task.request_id == nil then
    a.task.tiles, a.task.cliffs, a.task.tile_item = tiles, cliffs, tile_item
    a.task.overlay_item, a.task.overlay_tiles, a.task.surface = overlay_item, ov, surface
    a.task.cur, a.task.walking, a.task.asked = nil, nil, nil
    if claim_job_id ~= nil then a.task.claim_job_id = claim_job_id end
    return 1
  end
  for _, q in ipairs(a.tasks) do
    if q.kind == "terraform" and q.request_id == nil then
      q.tiles, q.cliffs, q.tile_item = tiles, cliffs, tile_item
      q.overlay_item, q.overlay_tiles, q.surface = overlay_item, ov, surface
      if claim_job_id ~= nil then q.claim_job_id = claim_job_id end
      return #a.tasks
    end
  end
  return A.enqueue(id, task)
end

local function turret_ammo_inv_id(tur)
  if tur.type == "artillery-turret" and defines.inventory.artillery_turret_ammo then
    return defines.inventory.artillery_turret_ammo
  end
  return defines.inventory.turret_ammo
end

local function turret_accepts_ammo(tur, item_name)
  local ip = prototypes.item[item_name]
  if not ip then return false end
  local icat = util.try_get(ip, "ammo_category")
  if type(icat) == "table" or type(icat) == "userdata" then icat = icat.name end
  if not icat then return false end
  if tur.type == "artillery-turret" then
    return icat == "artillery-shell"
  end
  local ap = util.try_get(tur.prototype, "attack_parameters")
  local cats = ap and ap.ammo_categories
  if type(cats) == "table" then
    for _, cat in pairs(cats) do
      local cname = type(cat) == "string" and cat or ((type(cat) == "table" or type(cat) == "userdata") and cat.name) or nil
      if cname == icat then return true end
    end
    return false
  end
  return true
end

--- 补弹（character 模式，支持 gun / rocket / railgun / artillery-turret 多弹种）：
--- t.item 默认弹药，t.targets = {{x, y, 要几件, 弹药名, 是否换弹}...}。
--- 挑最近的炮塔走过去塞弹药（upgrade=true 时先把旧低级弹匣收回背包），自动跳过电/火炮塔或类别不匹配的弹药。
function steps.rearm(a, t)
  local c = a.entity
  if not same_surface(c, t.surface) then return "failed", "surface_mismatch" end
  local surf = c.surface
  t.targets = t.targets or {}
  if not t.cur then
    local best, bd = nil, nil
    for _, i in ipairs(util.sorted_keys(t.targets)) do
      local p = t.targets[i]
      local d = (p[1] - c.position.x) ^ 2 + (p[2] - c.position.y) ^ 2
      if not bd or d < bd then best, bd = i, d end
    end
    if not best then return "done" end
    t.cur = best
    t.walking = nil
  end
  local p = t.targets[t.cur]
  local tur = surf.find_entities_filtered {
    type = { "ammo-turret", "artillery-turret" }, position = { p[1], p[2] }, radius = 0.6, force = c.force, limit = 1,
  }[1]
  if not tur then t.targets[t.cur] = nil; t.cur = nil; return "running" end
  local item = p[4] or t.item
  if not item or not turret_accepts_ammo(tur, item) then
    -- 弹药类别不匹配（如给火箭/磁轨/重炮传了普通弹匣）：跳过不死循环
    t.targets[t.cur] = nil
    t.cur = nil
    return "running"
  end
  if c.get_item_count(item) == 0 then
    local left = 0
    for _, q in pairs(t.targets) do if (q[4] or t.item) == item then left = left + q[3] end end
    t.no_supply = t.no_supply or {}
    t.no_supply_full = t.no_supply_full or {}
    if t.last_supply and t.last_supply.item == item then
      if c.get_item_count(item) <= t.last_supply.have then
        if find_supply(c, item, c.position) then t.no_supply_full[item] = true else t.no_supply[item] = true end
      end
      t.last_supply = nil
    end
    if cfg().auto_supply and not t.no_supply[item] and not t.no_supply_full[item] and find_supply(c, item, c.position) then
      t.last_supply = { item = item, have = c.get_item_count(item) }
      A.enqueue(a.id, { kind = "supply", items = { [item] = math.min(left, 600) } }, true)
      return "running"
    end
    if not t.no_supply_full[item] then t.no_supply[item] = true end
    -- 这种弹匣哪里都没有或背包已满：这座跳过，接着补别的
    Q.push("agent_missing", { agent = a.id, items = { [item] = left } }, { key = "ammo:" .. a.id .. item, cooldown = 3600 })
    t.targets[t.cur] = nil
    t.cur = nil
    t.missing = (t.missing or 0) + 1
    return "running"
  end
  a.state = "REARMING"
  if util.dist(c.position, tur.position) > c.reach_distance - 1 then
    local r = go(a, t, tur.position, c.reach_distance - 2)
    if r == "failed" then t.targets[t.cur] = nil; t.cur = nil end
    return "running"
  end
  stop_motion(a)
  -- 换高级弹匣时先把旧弹匣收回角色背包（按实际转入数扣减，支持 artillery_turret_ammo 与多槽弹仓）
  if p[5] then
    local inv = tur.get_inventory(turret_ammo_inv_id(tur))
    if inv and not inv.is_empty() then
      for si = 1, #inv do
        if inv[si].valid_for_read and inv[si].name ~= item then
          local old_n, old_cnt = inv[si].name, inv[si].count
          local mv = c.insert { name = old_n, count = old_cnt }
          if mv >= old_cnt then
            inv[si].clear()
          elseif mv > 0 then
            inv[si].count = old_cnt - mv
          end
        end
      end
    end
  end
  local n = math.min(p[3], c.get_item_count(item))
  local moved = tur.insert { name = item, count = n }
  if moved > 0 then
    c.remove_item { name = item, count = moved }
    t.no_supply_full = nil
    t.last_supply = nil
  end
  t.targets[t.cur] = nil
  t.cur = nil
  return "running"
end

function A.enqueue_rearm(id, item, targets, surface, claim_job_id)
  local a = get(id)
  if a.task and a.task.kind == "rearm" then
    a.task.targets, a.task.item, a.task.surface, a.task.cur, a.task.walking, a.task.no_supply, a.task.no_supply_full, a.task.last_supply =
      targets, item, surface, nil, nil, nil, nil, nil
    if claim_job_id ~= nil then a.task.claim_job_id = claim_job_id end
    return 1
  end
  return A.enqueue(id, { kind = "rearm", item = item, targets = targets, surface = surface, claim_job_id = claim_job_id })
end

---------------------------------------------------------------------------
-- 主循环
---------------------------------------------------------------------------

local function start_next(a)
  a.task = table.remove(a.tasks, 1)
  if a.task then a.task.started_tick = game.tick end
end

local function idle_behaviour(a)
  if a.active == false then return end
  local c = a.entity
  if game.tick % 300 ~= 0 then return end
  -- 缺料暂停的任务：背包里已经有了就自动恢复
  for _, job in ipairs(B.blocked_jobs_for_agent(a.id)) do
    if same_surface(c, job.surface) then
      local ok = true
      for item, n in pairs(job.missing) do
        if c.get_item_count(item) < n then ok = false; break end
      end
      if ok then
        local _, aid, task = B.resume(job.id)
        if aid and task then A.enqueue(aid, task) end
        return
      end
      -- 箱子里有缺的料：去拿（每个任务 60 秒试一次），拿回来下一轮就恢复
      if cfg().auto_supply and (job.supply_tick or 0) + 3600 <= game.tick then
        B.touch_supply_tick(job, game.tick)
        local want = {}
        for _, item in ipairs(util.sorted_keys(job.missing)) do
          local n = job.missing[item]
          if c.get_item_count(item) < n and find_supply(c, item, c.position) then want[item] = n end
        end
        if next(want) then
          A.enqueue(a.id, { kind = "supply", items = want, auto = true })
          return
        end
      end
    end
  end
  if cfg().auto_refuel and a.claimed_job == nil then
    A.enqueue(a.id, { kind = "refuel", radius = 32, auto = true })
  end
end

local function respawn_agent(a)
  local surf = game.get_surface(a.surface or storage.config.surface)
  if not surf then return false end
  local force = game.forces[storage.config.force]
  if not force then return false end
  local want = util.pos(a.home or { 0, 0 })
  local p = surf.find_non_colliding_position("character", want, 32, 0.5)
  if not p then return false end
  local c = surf.create_entity { name = "character", position = p, force = force }
  if not c then return false end
  c.color = cfg().agent_color
  local gcfg = cfg() or {}
  local strict_nocheat = (not gcfg.allow_cheats) and (not gcfg.free_materials)
  local allow_kit = (a.no_starter_kit ~= true) and (not strict_nocheat)
  give_starter_kit(c, surf, allow_kit)
  a.respawns = (a.respawns or 0) + 1
  reset_agent_on_respawn(a, c, p)
  draw_tag(a)
  sync_main()
  Q.push("agent_respawned", { agent = a.id, name = a.name, pos = { x = util.round(p.x, 1), y = util.round(p.y, 1) }, respawns = a.respawns },
    { prio = Q.PRIO_NORMAL })
  return true
end

local function agent_tick(a)
  local c = a.entity
  if not (c and c.valid) then
    if a.state ~= "DEAD" then
      a.state = "DEAD"
      release_agent_claim(a)
      if a.tag and a.tag.valid then pcall(function() a.tag.destroy() end) end
      local delay = cfg().auto_respawn_ticks
      if delay == nil then delay = 600 end
      if delay > 0 then a.respawn_tick = game.tick + delay end
      Q.push("agent_died", { agent = a.id, name = a.name, respawn_in_ticks = delay }, { prio = Q.PRIO_HIGH })
      sync_main()
    elseif a.respawn_tick and game.tick >= a.respawn_tick then
      if not respawn_agent(a) then
        a.respawn_tick = game.tick + 120
      end
    end
    return
  end

  if (game.tick + a.spawned_tick) % 120 == 0 then
    auto_equip(c)
  end
  if (game.tick + a.spawned_tick) % 15 == 0 then
    combat_check(a)
  end
  if a.state == "COMBAT" then return end
  if a.state == "FLEEING" then
    local p = c.position
    -- 撤退卡死检测：被湖岸/悬崖/围墙挡住 0.5 秒原地不动就转向绕开，连卡 4 次直接脱困传送到安全点
    if not a.flee_check_tick then
      a.flee_last_pos = { x = p.x, y = p.y }
      a.flee_check_tick = game.tick + 30
    elseif game.tick >= a.flee_check_tick then
      if a.flee_last_pos and util.dist(p, a.flee_last_pos) < 0.6 then
        a.flee_stuck = (a.flee_stuck or 0) + 1
        if a.flee_stuck >= 4 and cfg().allow_unstuck_teleport then
          local esc = c.surface.find_non_colliding_position("character", a.flee_to or a.home or p, 24, 0.5)
          if esc then
            c.teleport(esc)
            a.total_tp = (a.total_tp or 0) + 1
            p = c.position
          end
          a.flee_stuck = 0
        else
          -- 立刻切到一个眼前可走的逃生方向
          local dx, dy = (a.flee_to and a.flee_to.x or p.x) - p.x, (a.flee_to and a.flee_to.y or p.y + 1) - p.y
          local dl = math.sqrt(dx * dx + dy * dy)
          if dl < 0.01 then dx, dy, dl = 0, 1, 1 end
          local ux, uy = dx / dl, dy / dl
          local rots = { 1.5708, -1.5708, 0.7854, -0.7854, 2.3562, -2.3562, 3.1416 }
          for _, ang in ipairs(rots) do
            local ca, sa = math.cos(ang), math.sin(ang)
            local rx, ry = ux * ca - uy * sa, ux * sa + uy * ca
            if c.surface.can_place_entity { name = "character", position = { x = p.x + rx * 2.5, y = p.y + ry * 2.5 } } then
              local cand = { x = p.x + rx * 20, y = p.y + ry * 20 }
              a.flee_to = c.surface.find_non_colliding_position("character", cand, 10, 0.5) or cand
              break
            end
          end
        end
      else
        a.flee_stuck = 0
      end
      a.flee_last_pos = { x = p.x, y = p.y }
      a.flee_check_tick = game.tick + 30
    end
    if a.flee_to and util.dist(p, a.flee_to) > 1 then
      c.walking_state = { walking = true, direction = util.walk_direction(a.flee_to.x - p.x, a.flee_to.y - p.y) }
    else
      c.walking_state = { walking = false, direction = defines.direction.north }
    end
    return
  end

  if not a.task then
    start_next(a)
    if not a.task then
      if a.state ~= "IDLE" then stop_motion(a) end
      a.state = "IDLE"
      if a.had_work then
        a.had_work = false
        Q.push("agent_idle", { agent = a.id, pos = { x = util.round(c.position.x, 1), y = util.round(c.position.y, 1) } }, { prio = Q.PRIO_NORMAL })
      end
      idle_behaviour(a)
      return
    end
  end

  local t = a.task
  local fn = steps[t.kind]
  local ok, res, why = pcall(fn, a, t)
  if not ok then
    res, why = "failed", tostring(res)
  end
  if res == "done" or res == "failed" then
    stop_motion(a)
    clear_walk(a)
    a.mining = nil
    local retrying_build = false
    if res == "failed" and t.kind == "build" then
      -- 施工步骤出错不丢任务：放回队尾重试（最多 3 次）；超过 3 次明确置 failed 避免任务永远停在 running
      local job = B.get_job(t.job)
      t.fails = (t.fails or 0) + 1
      if job and job.state == "running" then
        if t.fails <= 3 then
          t.walking, t.idx, t.clear, t.away = nil, nil, nil, nil
          a.tasks[#a.tasks + 1] = t
          retrying_build = true
        else
          B.fail_job(job, why)
        end
      end
    end
    if not retrying_build and a.claimed_job ~= nil then
      if t.kind == "build" then
        local job = B.get_job(t.job)
        local terminal = (not job) or (job.state ~= "running" and job.state ~= "blocked")
        local matches = (t.job ~= nil and a.claimed_job == tostring(t.job))
          or (t.claim_job_id ~= nil and a.claimed_job == tostring(t.claim_job_id))
          or (t.job_id ~= nil and a.claimed_job == tostring(t.job_id))
        if terminal and matches then
          release_agent_claim(a)
        end
      else
        local cid = non_empty(t.claim_job_id) or non_empty(t.job_id)
        if cid and a.claimed_job == cid then
          release_agent_claim(a)
        end
      end
    end
    if res == "failed" or (t.notify ~= false and not t.auto and t.kind ~= "build" and t.kind ~= "craft" and t.kind ~= "supply") then
      Q.push("agent_task_" .. res, { agent = a.id, kind = t.kind, why = why, unavailable = t.unavailable },
        { prio = res == "failed" and Q.PRIO_NORMAL or Q.PRIO_LOW })
    end
    a.task = nil
    a.state = "IDLE"
  end
end

function A.tick()
  local agents = storage.agents
  if not agents then return end
  local id1, a1 = next(agents)
  if id1 == nil then return end
  if next(agents, id1) == nil then
    if a1 then agent_tick(a1) end
    return
  end
  for _, id in ipairs(util.sorted_keys(agents)) do
    local a = agents[id]
    if a then agent_tick(a) end
  end
end

---------------------------------------------------------------------------
-- 状态与外部命令
---------------------------------------------------------------------------

function A.status(id)
  local a = get(id)
  local c = a.entity
  local alive = (c ~= nil and c.valid == true)
  local state = alive and a.state or "DEAD"
  local claimed_job = alive and a.claimed_job or nil
  local s = {
    id = a.id,
    name = a.name,
    surface = (c and c.valid and c.surface.name) or a.surface,
    state = state,
    queue = #a.tasks,
    role = a.role,
    task_desc = a.task_desc or "",
    zone = a.zone or "",
    active = (a.active ~= false),
    claimed_job = claimed_job,
    alive = alive,
    busy = alive and ((a.task ~= nil) or (#a.tasks > 0) or (claimed_job ~= nil) or (state ~= "IDLE")),
  }
  if a.area ~= nil then s.area = a.area end
  if a.task then s.task = a.task.kind; s.job = a.task.job end
  if alive then
    s.pos = { x = util.round(c.position.x, 1), y = util.round(c.position.y, 1) }
    local ok_hp, hp = pcall(function()
      return (c.max_health and c.max_health > 0) and util.round(c.health / c.max_health, 2) or 1
    end)
    s.health = ok_hp and hp or 1
    local ok_inv, inv = pcall(function()
      local main = c.get_main_inventory()
      return main and util.top_n(util.contents_to_map(main.get_contents()), 10) or {}
    end)
    s.inv = ok_inv and inv or {}
    local ok_es, es = pcall(function()
      local main = c.get_main_inventory()
      return main and main.count_empty_stacks() or nil
    end)
    if ok_es and es ~= nil then s.empty_slots = es end   -- 背包空格：0 时清障/挖矿/手搓全会卡住
    local ok_arm, is_arm = pcall(armed, c)
    s.armed = ok_arm and is_arm or false
  end
  return s
end

function A.list(args)
  local filter_surf = (type(args) == "table" and non_empty(args.surface)) or (type(args) == "string" and non_empty(args)) or nil
  local out = {}
  for _, id in ipairs(util.sorted_keys(storage.agents)) do
    local st = A.status(id)
    if not filter_surf or st.surface == filter_surf then
      out[#out + 1] = st
    end
  end
  return out
end

--- 更新玩家为已有虚拟工程师指派的职能 / 任务描述 / 区域 / 启停状态（绝不隐式新建角色）
function A.assign(args)
  args = args or {}
  local id = non_empty(args.id) or non_empty(args.agent) or non_empty(args.agent_id) or "main"
  local a = get(id)
  local req_surf = non_empty(args.surface)
  local cur_surf = (a.entity and a.entity.valid and a.entity.surface.name) or a.surface
  if req_surf and cur_surf and cur_surf ~= req_surf then
    error("AI 工程师 " .. tostring(id) .. " 位于地表 " .. tostring(cur_surf) .. "，与请求地表 " .. tostring(req_surf) .. " 不匹配")
  end
  if apply_assignment_fields(a, args) then
    draw_tag(a)
    sync_main()
  end
  return A.status(id)
end

--- 原子抢占防重派任务锁：同一 job_id 同一时刻只能被一名存活且空闲的工程师持有
function A.claim(args)
  args = args or {}
  local id = non_empty(args.id) or non_empty(args.agent) or non_empty(args.agent_id)
  if not id then error("agent_claim 缺少工程师 id") end
  local raw_job = args.job_id
  if raw_job == nil then raw_job = args.job end
  local job_key = non_empty(raw_job)
  if not job_key then error("agent_claim 缺少 job_id") end
  local a = get(id)
  local claims = claims_table()

  -- 清理已阵亡或已被移除角色的陈旧锁，避免任务永久死锁
  local owner_id = claims[job_key]
  if owner_id ~= nil then
    local owner = storage.agents[owner_id]
    local owner_alive = owner and owner.entity and owner.entity.valid and owner.state ~= "DEAD"
    if not owner_alive or owner.claimed_job ~= job_key then
      claims[job_key] = nil
      if owner and owner.claimed_job == job_key then
        owner.claimed_job = nil
        owner.claimed_tick = nil
      end
      owner_id = nil
    end
  end

  if owner_id ~= nil then
    if owner_id == id and args.reentrant == true then
      return { claimed = true, id = id, job_id = job_key, already_owned = true, tick = a.claimed_tick or game.tick }
    end
    return { claimed = false, id = id, job_id = job_key, owner = owner_id, reason = "job_already_claimed" }
  end

  local c = a.entity
  if not (c and c.valid) or a.state == "DEAD" then
    return { claimed = false, id = id, job_id = job_key, reason = "agent_dead" }
  end
  if a.active == false then
    return { claimed = false, id = id, job_id = job_key, reason = "agent_inactive" }
  end
  if a.claimed_job ~= nil and a.claimed_job ~= job_key then
    return { claimed = false, id = id, job_id = job_key, current_job = a.claimed_job, reason = "agent_already_claimed" }
  end
  if args.require_idle ~= false and (a.task ~= nil or #a.tasks > 0 or a.state ~= "IDLE") then
    return { claimed = false, id = id, job_id = job_key, state = a.state, queue = #a.tasks, reason = "agent_busy" }
  end

  claims[job_key] = id
  a.claimed_job = job_key
  a.claimed_tick = game.tick
  return { claimed = true, id = id, job_id = job_key, tick = game.tick }
end

--- 释放工程师持有的任务锁（支持按 id、按 job_id、或两者同时校验）
function A.release(args)
  args = args or {}
  local id = non_empty(args.id) or non_empty(args.agent) or non_empty(args.agent_id)
  local raw_job = args.job_id
  if raw_job == nil then raw_job = args.job end
  local job_key = non_empty(raw_job)
  if not id and not job_key then error("agent_release 必须提供 id 或 job_id") end
  local claims = claims_table()

  if id and job_key then
    local a = storage.agents[id]
    if not a then
      if claims[job_key] == id then
        claims[job_key] = nil
        return { released = true, id = id, job_id = job_key }
      end
      return { released = false, id = id, job_id = job_key, reason = "agent_not_found" }
    end
    if a.claimed_job == nil then
      if claims[job_key] == id then claims[job_key] = nil end
      return { released = false, id = id, job_id = job_key }
    end
    if a.claimed_job ~= job_key then
      return { released = false, id = id, job_id = job_key, current_job = a.claimed_job, reason = "job_mismatch" }
    end
    release_agent_claim(a)
    return { released = true, id = id, job_id = job_key }
  elseif id then
    local a = storage.agents[id]
    if not a then
      return { released = false, id = id, job_id = nil, reason = "agent_not_found" }
    end
    local prev = release_agent_claim(a)
    return { released = (prev ~= nil), id = id, job_id = prev }
  else
    local owner_id = claims[job_key]
    if not owner_id then
      return { released = false, id = nil, job_id = job_key }
    end
    claims[job_key] = nil
    local owner = storage.agents[owner_id]
    if owner and owner.claimed_job == job_key then
      owner.claimed_job = nil
      owner.claimed_tick = nil
    end
    return { released = true, id = owner_id, job_id = job_key }
  end
end

--- 查询当前有效任务锁映射 { job_id = agent_id }
function A.claims()
  local claims = claims_table()
  local out = {}
  for _, job_key in ipairs(util.sorted_keys(claims)) do
    local aid = claims[job_key]
    local a = storage.agents[aid]
    if a and a.claimed_job == job_key and a.entity and a.entity.valid and a.state ~= "DEAD" then
      out[job_key] = aid
    else
      claims[job_key] = nil
      if a and a.claimed_job == job_key then
        a.claimed_job = nil
        a.claimed_tick = nil
      end
    end
  end
  return out
end

--- 安全解散并移除玩家指定的 AI 工程师角色（释放锁、取消孤儿施工任务、清寻路与标签、销毁实体）
function A.remove(args)
  args = args or {}
  local id = non_empty(args.id) or non_empty(args.agent) or non_empty(args.agent_id)
  if not id then error("agent_remove 缺少工程师 id") end
  local a = storage.agents[id]
  if not a then
    if args.ignore_missing then
      return { removed = false, existed = false, id = id }
    end
    error("AI 工程师不存在: " .. tostring(id))
  end
  local req_surf = non_empty(args.surface)
  local cur_surf = (a.entity and a.entity.valid and a.entity.surface.name) or a.surface
  if req_surf and cur_surf and cur_surf ~= req_surf then
    error("AI 工程师 " .. tostring(id) .. " 位于地表 " .. tostring(cur_surf) .. "，与请求地表 " .. tostring(req_surf) .. " 不匹配")
  end
  local prev_job = release_agent_claim(a)
  local cancelled_jobs = cancel_agent_jobs(id)
  if a.path_req and storage.path_requests then
    storage.path_requests[a.path_req] = nil
  end
  local name = a.name
  if a.entity and a.entity.valid then
    pcall(function() a.entity.destroy() end)
  end
  if a.tag and a.tag.valid then
    pcall(function() a.tag.destroy() end)
  end
  storage.agents[id] = nil
  sync_main()
  return {
    removed = true,
    id = id,
    name = name,
    surface = cur_surf,
    released_job = prev_job,
    cancelled_jobs = cancelled_jobs,
  }
end

function A.inventory(id)
  local a = get(id)
  local c = a.entity
  local out = { id = a.id, state = a.state, queue = #a.tasks, items = {}, empty_slots = 0, crafting_queue_size = 0 }
  if c and c.valid then
    local main = c.get_main_inventory()
    out.pos = { x = util.round(c.position.x, 1), y = util.round(c.position.y, 1) }
    out.items = main and util.contents_to_map(main.get_contents()) or {}
    local ammo = c.get_inventory(defines.inventory.character_ammo)
    out.equipped_ammo = ammo and util.contents_to_map(ammo.get_contents()) or {}
    out.empty_slots = main and main.count_empty_stacks() or 0
    out.crafting_queue_size = c.crafting_queue_size
  end
  return out
end

local TASK_KINDS = {
  ["goto"] = true, patrol = true, mine = true, clear_area = true, refuel = true, repair = true,
  supply = true, take = true, put = true, collect = true, craft = true, wait = true, follow = true, build = true,
  mine_ai = true, harvest_egg_raft = true,
}

--- control_agent(action, params)
function A.command(args)
  args = args or {}
  local id = non_empty(args.id) or "main"
  local action = args.action
  local p = args.params or {}
  if action == "spawn" then
    local cp = {}
    for k, v in pairs(p) do cp[k] = v end
    cp.id = id
    return A.spawn(cp)
  end
  if action == "assign" then
    local cp = {}
    for k, v in pairs(p) do cp[k] = v end
    cp.id = non_empty(cp.id) or non_empty(cp.agent) or non_empty(cp.agent_id) or id
    return A.assign(cp)
  end
  if action == "claim" then
    local cp = {}
    for k, v in pairs(p) do cp[k] = v end
    cp.id = non_empty(cp.id) or non_empty(cp.agent) or non_empty(cp.agent_id) or id
    return A.claim(cp)
  end
  if action == "release" then
    local cp = {}
    for k, v in pairs(p) do cp[k] = v end
    if not non_empty(cp.id) and not non_empty(cp.agent) and not non_empty(cp.agent_id) then
      local arg_id = non_empty(args.id)
      if arg_id then
        cp.id = arg_id
      elseif not non_empty(cp.job_id) and not non_empty(cp.job) then
        cp.id = id
      end
    end
    return A.release(cp)
  end
  if action == "remove" then
    local cp = {}
    for k, v in pairs(p) do cp[k] = v end
    cp.id = non_empty(cp.id) or non_empty(cp.agent) or non_empty(cp.agent_id) or id
    return A.remove(cp)
  end
  local a = get(id)
  if action == "status" then return A.status(id) end
  if action == "inventory" then return A.inventory(id) end
  if action == "stop" or action == "clear" then
    A.clear(id)
    release_agent_claim(a)
    return A.status(id)
  end
  if action == "set_home" then
    if not p.position and not (a.entity and a.entity.valid) then
      error("AI 工程师当前已阵亡，需显式传入 position")
    end
    a.home = util.pos(p.position or a.entity.position)
    return { home = a.home }
  end
  if action == "rename" then
    a.name = p.name or a.name
    draw_tag(a)
    sync_main()
    return { name = a.name }
  end
  if action == "give" or action == "teleport" then
    if not cfg().allow_cheats then error("作弊类动作已关闭（config.allow_cheats=false）") end
    if not (a.entity and a.entity.valid) then error("AI 工程师当前已阵亡，无法执行 " .. action) end
    if action == "give" then
      for _, name in ipairs(util.sorted_keys(p.items or {})) do
        a.entity.insert { name = name, count = p.items[name] }
      end
    else
      local np = a.entity.surface.find_non_colliding_position("character", util.pos(p.position), 16, 0.5)
      if np then a.entity.teleport(np) end
    end
    return A.status(id)
  end
  if action == "dismiss" then
    release_agent_claim(a)
    local cancelled_jobs = cancel_agent_jobs(id)
    if a.path_req and storage.path_requests then
      storage.path_requests[a.path_req] = nil
    end
    if a.entity and a.entity.valid then pcall(function() a.entity.destroy() end) end
    if a.tag and a.tag.valid then pcall(function() a.tag.destroy() end) end
    storage.agents[id] = nil
    sync_main()
    return { dismissed = id, cancelled_jobs = cancelled_jobs }
  end
  if TASK_KINDS[action] then
    local task = {}
    for k, v in pairs(p) do task[k] = v end
    task.kind = action
    -- craft 接受 item 作为 recipe 的别名（大模型常写 {item=..., count=...}）
    if action == "craft" and task.recipe == nil and type(task.item) == "string" then task.recipe = task.item end
    if action == "mine_ai" and task.surface == nil then
      task.surface = (a.entity and a.entity.valid and a.entity.surface.index) or a.surface
    end
    if p.now then A.clear(id) end
    local n = A.enqueue(id, task, false)
    return { queued = action, queue = n }
  end
  error("未知动作 " .. tostring(action))
end

return A
