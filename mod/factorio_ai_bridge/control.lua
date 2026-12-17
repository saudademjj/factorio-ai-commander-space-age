-- factorio_ai_bridge 入口：注册 remote 接口、/fai 命令、事件与 on_tick 调度。
--
-- 外部（RCON）调用方式：
--   /silent-command remote.call("factorio_ai_bridge", "dispatch", [==[{"rid":"..","cmd":"..","args":{..}}]==])
--   或  /fai {"rid":"..","cmd":"..","args":{..}}   （Mod 自带命令，不触发“Lua 命令禁用成就”）
-- Lua 端处理后用 rcon.print(helpers.table_to_json(resp)) 同步返回。
--
-- 多人联机：RCON 命令会作为输入动作在所有联机端确定性执行；本 Mod 不使用 math.random、
-- 不在模块局部保存跨 tick 状态，不读 game.player（RCON 下为 nil），所有状态都在 storage。

local util = require("modules.util")
local Q = require("modules.event_queue")
local S = require("modules.scanner")
local B = require("modules.builder")
local A = require("modules.agent_controller")
local PF = require("modules.platform")
local FL = require("modules.fluid_network")
local TR = require("modules.terrain")
local DF = require("modules.defense")
local TN = require("modules.train")
local RT = require("modules.research_trigger")

local MOD_NAME = "factorio_ai_bridge"
local PROTOCOL = 1

---------------------------------------------------------------------------
-- 初始化与迁移（storage.config 归属 L0 util，storage.rpc / storage.welcomed 归属 control）
---------------------------------------------------------------------------

local function init_storage(is_fresh_init)
  util.init_config(is_fresh_init)
  storage.welcomed = storage.welcomed or {}
  storage.rpc = storage.rpc or {}
  storage.rpc.cache = storage.rpc.cache or {}
  storage.rpc.cache_order = storage.rpc.cache_order or {}
  storage.rpc.inbox = storage.rpc.inbox or {}
  storage.rpc.outbox = storage.rpc.outbox or {}
  storage.rpc.next_out = storage.rpc.next_out or 1
  storage.rpc.has_agents = nil
  Q.init()
  B.init()
  A.init()
end

script.on_init(function() init_storage(true) end)
script.on_configuration_changed(function() init_storage(false) end)
script.on_event(defines.events.on_runtime_mod_setting_changed, function(e)
  if e and e.setting then
    local prev_mode = (e.setting == "fai-build-mode") and util.effective_build_mode() or nil
    util.apply_mod_settings(e.setting, false)
    if e.setting == "fai-build-mode" then util.on_build_mode_setting_changed() end
    if e.setting == "fai-build-mode" then
      local cur_mode = util.effective_build_mode()
      if cur_mode ~= prev_mode then
        local cfg = util.cfg() or util.DEFAULT_CONFIG
        game.print(
          (cfg.chat_prefix or "[AI 工程师]") .. " 建造模式已切换为 " .. cur_mode .. "（新下发施工立即生效）",
          { color = cfg.chat_color or { r = 0.35, g = 0.85, b = 1, a = 1 } }
        )
      end
    end
    if A.on_setting_changed then A.on_setting_changed(e.setting) end
  end
end)

---------------------------------------------------------------------------
-- 命令处理
---------------------------------------------------------------------------

local function chat_reply(message)
  if type(message) ~= "string" or message == "" then error("消息为空") end
  if #message > 1000 then message = string.sub(message, 1, 1000) .. "…" end
  local cfg = util.cfg()
  for line in string.gmatch(message, "[^\n]+") do
    game.print(cfg.chat_prefix .. " " .. line, { color = cfg.chat_color, skip = defines.print_skip.never })
  end
  return { sent = true }
end

--- 即时完成研究（连同未研究的前置，触发式科技也算）：纵深防御门禁，
--- 仅在 Mod 配置显式开启 allow_cheats 或 instant_research 时放行（不再凭 build_mode=instant 或参数放行）。
local function research_now(args)
  local cfg = util.cfg() or {}
  if not (cfg.allow_cheats == true or cfg.instant_research == true) then
    error("即时研究已关闭（需开启 allow_cheats 或 config.instant_research=true）")
  end
  local force = util.force()
  local done = {}
  local function visit(name, depth)
    local t = force.technologies[name]
    if not t or t.researched or depth > 64 then return end
    for _, pname in ipairs(util.sorted_keys(t.prerequisites)) do visit(pname, depth + 1) end
    t.researched = true
    done[#done + 1] = name
  end
  for _, n in ipairs(args.techs or {}) do visit(tostring(n), 0) end
  return { researched = done }
end

local RESEARCH_QUEUE_MAX = 7

-- 拓扑序收集 name 未完成的前置（不含 name 本身）；触发型/禁用前置单独列出
local function research_chain(force, name)
  local visited, chain, trigger_prereqs, disabled_prereqs = {}, {}, {}, {}
  local function collect(t)
    if visited[t.name] or t.researched then return end
    visited[t.name] = true
    local pnames = {}
    for pn, _ in pairs(t.prerequisites or {}) do pnames[#pnames + 1] = pn end
    table.sort(pnames)
    for _, pn in ipairs(pnames) do
      local pt = force.technologies[pn]
      if pt and not pt.researched then collect(pt) end
    end
    if t.name ~= name then
      if not t.enabled then
        disabled_prereqs[#disabled_prereqs + 1] = t.name
      else
        local ptrig = util.try_get(t.prototype, "research_trigger")
        if ptrig then
          trigger_prereqs[#trigger_prereqs + 1] = t.name .. "(" .. tostring(ptrig.type) .. ")"
        else
          chain[#chain + 1] = t.name
        end
      end
    end
  end
  collect(force.technologies[name])
  return chain, trigger_prereqs, disabled_prereqs
end

-- 研究目标：队列（上限 7）放不下整条前置链时记下目标，每完成一项科技再按依赖顺序补队
local function remember_research_goal(name, first)
  local goals = {}
  if first then goals[1] = name end
  for _, g in ipairs(storage.research_goals or {}) do
    if g ~= name then goals[#goals + 1] = g end
  end
  if not first then goals[#goals + 1] = name end
  storage.research_goals = goals
end

local function top_up_research_goals(force)
  local goals = storage.research_goals
  if not goals or #goals == 0 then return end
  local queued, n = {}, 0
  for _, t in pairs(force.research_queue or {}) do
    if not t.researched then
      queued[t.name] = true
      n = n + 1
    end
  end
  local keep = {}
  for _, name in ipairs(goals) do
    local tech = force.technologies[name]
    if tech and tech.enabled and not tech.researched then
      local chain, trig, disabled = research_chain(force, name)
      if #trig == 0 and #disabled == 0 then
        keep[#keep + 1] = name
        chain[#chain + 1] = name
        for _, tn in ipairs(chain) do
          if n >= RESEARCH_QUEUE_MAX then break end
          if not queued[tn] and force.add_research(tn) then
            queued[tn] = true
            n = n + 1
          end
        end
      end
    end
  end
  storage.research_goals = keep
end

-- 研究状态附带尚未排进队列的研究目标（研究目标由本文件独占读写）
local function research_state()
  local state = S.research()
  local goals = storage.research_goals
  if goals and #goals > 0 then
    local copy = {}
    for i, g in ipairs(goals) do copy[i] = g end
    state.goals = copy
  end
  return state
end

local function set_research(args)
  local force = util.force()
  local name = args.tech
  local tech = force.technologies[name]
  if not tech then error("不存在的科技 " .. tostring(name)) end
  if tech.researched then
    -- 已完成的科技不是错误：计划生成后科技可能已研究完，直接返回当前研究状态
    local state = research_state()
    state.already_researched = name
    return state
  end
  if not tech.enabled then error("科技不可研究: " .. name) end
  local trigger = util.try_get(tech.prototype, "research_trigger")
  if trigger then
    local message = "科技 " .. name .. " 需要游戏动作触发（" .. trigger.type .. "）"
    if name == "oil-processing" and trigger.type == "mine-entity" then
      message = message .. "。请规划原油产线（product=crude-oil, mine=true），建抽油机并完成首次采油。"
    end
    error(message)
  end

  local MAX_QUEUE = RESEARCH_QUEUE_MAX
  local cur_q = force.research_queue or {}
  local in_queue = {}
  for _, t in ipairs(cur_q) do in_queue[t.name] = true end

  local mode = args.mode or "replace"
  if mode == "append" and in_queue[name] then
    return research_state()
  end

  local chain, trigger_prereqs, disabled_prereqs = research_chain(force, name)

  local best_effort = args.best_effort == true
  if #disabled_prereqs > 0 then
    if best_effort then return research_state() end
    error("科技 " .. name .. " 存在不可研究的前置科技：" .. table.concat(disabled_prereqs, ", "))
  end
  if #trigger_prereqs > 0 then
    if best_effort then return research_state() end
    error("科技 " .. name .. " 的前置科技需要先完成游戏动作触发：" .. table.concat(trigger_prereqs, ", "))
  end

  -- 放不下的部分记成研究目标，研究完成事件里自动补队，不再报队列已满
  local auto_prereqs, deferred = {}, false
  if mode == "replace" then
    -- 换掉整个队列时，之前记下的研究目标也一并作废
    storage.research_goals = {}
    local q = {}
    for _, pn in ipairs(chain) do
      q[#q + 1] = pn
      auto_prereqs[#auto_prereqs + 1] = pn
    end
    q[#q + 1] = name
    if #q > MAX_QUEUE then
      deferred = true
      for i = #q, MAX_QUEUE + 1, -1 do q[i] = nil end
    end
    force.research_queue = q
  elseif mode == "front" then
    local front, front_set = {}, {}
    for _, pn in ipairs(chain) do
      front[#front + 1] = pn
      front_set[pn] = true
      if not in_queue[pn] then auto_prereqs[#auto_prereqs + 1] = pn end
    end
    front[#front + 1] = name
    front_set[name] = true
    if #front > MAX_QUEUE then
      deferred = true
      for i = #front, MAX_QUEUE + 1, -1 do front[i] = nil end
    end
    local pushed_out = {}
    for _, t in ipairs(cur_q) do
      if not front_set[t.name] then
        if #front < MAX_QUEUE then
          front[#front + 1] = t.name
        else
          pushed_out[#pushed_out + 1] = t.name
        end
      end
    end
    force.research_queue = front
    -- 被挤出队列的科技记成研究目标，之后补回队列，不会丢
    for _, tn in ipairs(pushed_out) do remember_research_goal(tn, false) end
  else
    local to_add = {}
    for _, pn in ipairs(chain) do
      if not in_queue[pn] then
        to_add[#to_add + 1] = pn
        auto_prereqs[#auto_prereqs + 1] = pn
      end
    end
    to_add[#to_add + 1] = name
    local room = MAX_QUEUE - #cur_q
    if #to_add > room then deferred = true end
    for i, tn in ipairs(to_add) do
      if i > room then break end
      force.add_research(tn)
    end
  end
  if deferred then
    remember_research_goal(name, mode ~= "append")
    -- 只报这次真正排进队列的前置，其余的留给研究目标补队
    local now, kept = {}, {}
    for _, t in pairs(force.research_queue or {}) do now[t.name] = true end
    for _, pn in ipairs(auto_prereqs) do
      if now[pn] then kept[#kept + 1] = pn end
    end
    auto_prereqs = kept
  end
  local state = research_state()
  if #auto_prereqs > 0 then
    state.auto_queued_prerequisites = auto_prereqs
  end
  if deferred then
    state.goal_pending = name
  end
  return state
end

local function build_opts(a)
  local cfg = util.cfg()
  local mode = a.mode or (cfg and cfg.build_mode)
  local opts = { agent_units = A.entity_unit_set() }
  if mode == "character" then
    opts.agent_entity = A.entity_of(a.agent or "main")
  end
  return opts
end

local function lab_supply(surf, force, areas)
  local tech = force.current_research
  if not tech then return nil end
  local required = tech.research_unit_ingredients or {}
  if #required == 0 then return nil end
  local groups = {}
  for i = 1, math.min(#areas, 16) do
    local group = areas[i]
    local row = { district = group.district, plan = group.plan, count = 0, ready = 0, missing = {} }
    for _, lab in pairs(surf.find_entities_filtered{force = force, type = "lab", area = util.area(group.area)}) do
      local inv = lab.get_inventory(defines.inventory.lab_input)
      if inv then
        row.count = row.count + 1
        local stock = util.contents_to_map(inv.get_contents())
        local ready = true
        for _, item in ipairs(required) do
          if (stock[item.name] or 0) == 0 then
            row.missing[item.name] = (row.missing[item.name] or 0) + 1
            ready = false
          end
        end
        if ready then row.ready = row.ready + 1 end
      end
    end
    if row.count > 0 then groups[#groups + 1] = row end
  end
  return groups
end

local function get_state(args)
  args = args or {}
  local surf = util.surface(args.surface)
  local force = util.force()
  local res = S.research()
  local players = 0
  for _, p in pairs(game.connected_players) do players = players + 1 end
  local out = {
    tick = game.tick,
    surface = surf.name,
    players = players,
    research = { current = res.current, progress = res.progress, queue = res.queue, researched = res.researched },
    power = S.power(args),
    agents = A.list(),
    jobs = B.status(),
    events = Q.summary(),
  }
  if args.items then out.production = S.production({ items = args.items, surface = args.surface }) end
  if args.lanes then out.belts = S.belt_saturation({ lanes = args.lanes, surface = args.surface }) end
  if type(args.lab_areas) == "table" then out.lab_supply = lab_supply(surf, force, args.lab_areas) end
  out.force = force.name
  return out
end

local handlers = {
  ping = function()
    return {
      protocol = PROTOCOL,
      mod = script.active_mods[MOD_NAME],
      base = script.active_mods["base"],
      space_age = script.active_mods["space-age"] ~= nil,
      tick = game.tick,
      players = #game.connected_players,
    }
  end,
  get_state = get_state,
  events_summary = function() return Q.summary() end,
  poll_events = function(a) return Q.pull(a.max) end,
  peek_events = function(a) return Q.pull(a.max, true) end,
  scan_resources = S.resources,
  scan_water = S.water,
  scan_fluid_shores = S.fluid_shores,
  fluid_segments = FL.segments,
  fluid_route_occupancy = FL.route_occupancy,
  scan_area = S.area_grid,
  list_surfaces = S.list_surfaces,
  surfaces_info = S.list_surfaces,
  resource_grid = S.resource_grid,
  resource_entities = S.resource_entities,
  generate_chunks = S.generate_chunks,
  kickstart_fuel = S.kickstart_fuel,
  power = S.power,
  power_flow = S.power_flow,
  pole_networks = S.pole_networks,
  mine_power_status = S.mine_power_status,
  power_budget = S.power_budget,
  module_targets = S.module_targets,
  machine_flow = S.machine_flow,
  byproduct_scan = S.byproduct_scan,
  spoilage_drain_probe = S.spoilage_drain_probe,
  production = S.production,
  belt_saturation = function(a) return S.belt_saturation(a) end,
  research_status = function() return research_state() end,
  research_supply = S.research_supply,
  satisfy_research_trigger = RT.mine_with_robots,
  harvest_rocks = RT.harvest_rocks,
  set_research = set_research,
  research_now = research_now,
  export_prototypes = S.export_prototypes,
  audit_existing_factory = S.audit_existing_factory,
  inspect_entities = S.inspect_entities,
  share_bus_splitters = B.share_bus_splitters,
  find_supply_points = S.find_supply_points,
  read_map_tags = S.read_map_tags,
  chat_reply = function(a) return chat_reply(a.message) end,
  build = function(a)
    if not a.agent and not a.dry_run and (a.mode or (util.cfg() or {}).build_mode) == "character" then
      a.agent = A.pick_builder()
    end
    local res, agent_id, tasks = B.submit(a, build_opts(a))
    if agent_id and tasks then
      for _, task in ipairs(tasks) do A.enqueue(agent_id, task) end
      if type(res) == "table" then res.agent = agent_id end
    end
    return res
  end,
  check_placement = function(a)
    a.dry_run = true
    local res = B.submit(a, build_opts(a))
    return res
  end,
  job_status = function(a) return B.status(a.id) end,
  job_cancel = function(a) return B.cancel(a.id) end,
  job_resume = function(a)
    local job = B.get_job(a.id)
    if job and job.mode == "character" and (job.state == "blocked" or job.state == "cancelled") then
      local aid = job.agent_id or "main"
      if not A.exists(aid) then
        error("AI 工程师不存在: " .. tostring(aid) .. "（先调用 spawn_ai_engineer）")
      end
    end
    local res, agent_id, task = B.resume(a.id)
    if agent_id and task then A.enqueue(agent_id, task) end
    return res
  end,
  deconstruct_ai = function(a)
    local res, agent_id, task = B.deconstruct_ai(a)
    if agent_id and task then res.queued = A.enqueue(agent_id, task) end
    return res
  end,
  ai_owned = B.ai_owned,
  ghost_status = B.ghost_status,
  spawn_ai_engineer = function(a)
    local res = A.spawn(a)
    if storage.rpc then storage.rpc.has_agents = true end
    return res
  end,
  control_agent = function(a)
    local res = A.command(a)
    if storage.rpc and a and (a.action == "spawn" or a.action == "remove" or a.action == "dismiss") then
      storage.rpc.has_agents = A.has_agents()
    end
    return res
  end,
  agent_status = function(a) if a.id then return A.status(a.id) end return A.list() end,
  agent_assign = A.assign,
  agent_claim = A.claim,
  agent_release = A.release,
  agent_remove = function(a)
    local res = A.remove(a)
    if storage.rpc then storage.rpc.has_agents = A.has_agents() end
    return res
  end,
  agent_claims = A.claims,
  set_config = util.set_config,
  get_config = util.cfg,
  enemy_mode = function(a)
    return { no_enemies = util.surface(a.surface).map_gen_settings.no_enemies_mode == true }
  end,
  platform_create = PF.create,
  platform_ghosts = PF.ghosts,
  platform_status = PF.status,
  platform_create_owned = PF.create_owned,
  platform_ghosts_owned = PF.ghosts_owned,
  platform_status_owned = PF.status_owned,
  platform_network = PF.network,
  source_robot_feeder = PF.raise_source_robot_feeder,
  platform_schedule = function(a) return (PF.set_schedule or PF.schedule)(a) end,
  platform_requests = PF.set_requests,
  platform_retire_stranded = PF.retire_stranded,
  platform_tail_sync = PF.sync_construction_tail,
  landing_pads = PF.landing_pads,
  landing_request = PF.landing_request,
  ensure_planet_surface = PF.ensure_planet_surface,
  quota_add = B.quota_add,
  quota_cas = B.quota_cas,
  quota_status = B.quota_status,
  terrain_detail = TR.detail,
  terraform = TR.apply,
  enemy_bases = DF.enemies,
  ai_sites = DF.sites,
  turret_status = DF.turrets,
  rearm_turrets = DF.rearm,
  repair_defense = DF.repair,
  demolisher_territories = function(a) return DF.demolisher_territories(a) end,
  lightning_coverage = function(a) return DF.lightning_coverage(a) end,
  thermal_status = function(a) return DF.thermal_status(a) end,
  setup_train = TN.setup_train,
  trains_status = TN.trains_status,
  rail_network_summary = TN.rail_network_summary,
}

---------------------------------------------------------------------------
-- 分发：JSON 进，JSON 出；rid 幂等缓存；大请求分片上传、大响应分片下载
---------------------------------------------------------------------------

local dispatch_raw

local function cache_put(rid, out)
  if not rid then return end
  local rpc = storage.rpc
  if rpc.cache[rid] == nil then rpc.cache_order[#rpc.cache_order + 1] = rid end
  rpc.cache[rid] = out
  while #rpc.cache_order > util.cfg().rid_cache do
    local old = table.remove(rpc.cache_order, 1)
    rpc.cache[old] = nil
  end
end

local function encode(t)
  return helpers.table_to_json(t)
end

local function json_str(s)
  return '"' .. string.gsub(string.gsub(tostring(s), '\\', '\\\\'), '"', '\\"') .. '"'
end

local function special(req)
  local a = req.args or {}
  local rpc = storage.rpc
  if req.cmd == "chunk_put" then
    local box = rpc.inbox[a.uid]
    if not box then
      box = { parts = {}, n = a.n, tick = game.tick, got = 0 }
      rpc.inbox[a.uid] = box
    end
    if box.parts[a.i] == nil then box.got = box.got + 1 end
    box.parts[a.i] = a.data
    return encode { ok = true, rid = req.rid, tick = game.tick, data = { got = box.got, n = box.n } }
  end
  if req.cmd == "chunk_commit" then
    local box = rpc.inbox[a.uid]
    if not box then
      -- 已提交过：rid 缓存里有内层响应时直接返回
      return encode { ok = false, rid = req.rid, tick = game.tick, err = "分片不存在或已提交: " .. tostring(a.uid) }
    end
    if box.got ~= box.n then
      return encode { ok = false, rid = req.rid, tick = game.tick, err = "分片不完整 " .. box.got .. "/" .. box.n }
    end
    rpc.inbox[a.uid] = nil
    local out = dispatch_raw(table.concat(box.parts))
    cache_put(req.rid, out)
    return out
  end
  if req.cmd == "chunk_get" then
    local ob = rpc.outbox[a.id]
    if not ob then error("响应分片不存在: " .. tostring(a.id)) end
    local part = ob.parts[a.i]
    if not part then error("响应分片序号越界: " .. tostring(a.i) .. "/" .. #ob.parts) end
    if a.i == #ob.parts then rpc.outbox[a.id] = nil end
    cache_put(req.rid, part) -- 最后一片删除后重试也能拿到
    return part -- 原样文本，不再包 JSON
  end
  return nil
end

dispatch_raw = function(json)
  local okp, req = pcall(helpers.json_to_table, json or "")
  if not okp or type(req) ~= "table" then
    return encode { ok = false, err = "JSON 解析失败", tick = game.tick }
  end
  local rid = req.rid
  if rid and storage.rpc.cache[rid] then return storage.rpc.cache[rid] end

  local okx, sp = pcall(special, req)
  if not okx then return encode { ok = false, rid = rid, tick = game.tick, err = tostring(sp) } end
  if sp then return sp end

  local h = handlers[req.cmd]
  local out
  if not h then
    out = encode { ok = false, rid = rid, tick = game.tick, err = "未知命令 " .. tostring(req.cmd) }
  else
    local call_args = req.args or {}
    if req.cmd == "scan_area" and not call_args.belt_items then
      call_args._fast_json = true
    end
    local ok, data = pcall(h, call_args)
    if ok and type(data) == "table" and type(data.__raw_json) == "string" then
      if rid ~= nil then
        out = '{"ok":true,"rid":' .. json_str(rid) .. ',"tick":' .. game.tick .. ',"data":' .. data.__raw_json .. '}'
      else
        out = '{"ok":true,"tick":' .. game.tick .. ',"data":' .. data.__raw_json .. '}'
      end
    else
      local resp = { ok = ok, rid = rid, tick = game.tick }
      if ok then resp.data = data else resp.err = tostring(data) end
      out = encode(resp)
    end
  end
  local limit = util.cfg().out_chunk_size
  if #out > limit then
    local id = "o" .. storage.rpc.next_out
    storage.rpc.next_out = storage.rpc.next_out + 1
    local parts, i, n = {}, 1, #out
    while i <= n do
      local j = math.min(i + limit - 1, n)
      -- 不在 UTF-8 多字节字符中间切开：下一字节是续字节（0x80-0xBF）就往前退
      while j < n and j > i do
        local b = string.byte(out, j + 1)
        if b < 0x80 or b >= 0xC0 then break end
        j = j - 1
      end
      parts[#parts + 1] = string.sub(out, i, j)
      i = j + 1
    end
    storage.rpc.outbox[id] = { parts = parts, tick = game.tick }
    out = encode { ok = true, rid = rid, tick = game.tick, chunked = { id = id, parts = #parts, bytes = #out } }
  end
  if req.cmd ~= "scan_area" and req.cmd ~= "export_prototypes" then
    cache_put(rid, out)
  end
  return out
end

---------------------------------------------------------------------------
-- remote 接口与命令
---------------------------------------------------------------------------

remote.add_interface(MOD_NAME, {
  dispatch = function(json)
    local out = dispatch_raw(json)
    rcon.print(out)
    return out
  end,
  spawn_ai_engineer = function(x, y, name)
    local spawned = A.spawn { x = x, y = y, name = name }
    if storage.rpc then storage.rpc.has_agents = true end
    local out = encode { ok = true, tick = game.tick, data = spawned }
    rcon.print(out)
    return out
  end,
  chat_reply = function(message)
    local out = encode { ok = true, tick = game.tick, data = chat_reply(message) }
    rcon.print(out)
    return out
  end,
  version = function()
    return PROTOCOL
  end,
  trip_reports = function()
    return PF.trip_reports()
  end,
})

commands.add_command("fai", "Factorio AI Bridge：/fai <JSON 请求>（仅管理员 / RCON）", function(cmd)
  if cmd.player_index then
    local pl = game.get_player(cmd.player_index)
    if not (pl and pl.admin) then
      if pl then pl.print("只有管理员可以使用 /fai") end
      return
    end
    local out = dispatch_raw(cmd.parameter)
    if #out > 600 then out = string.sub(out, 1, 600) .. "…" end
    pl.print(out)
    return
  end
  rcon.print(dispatch_raw(cmd.parameter))
end)

local function print_to_caller(cmd, msg)
  local cfg = util.cfg()
  local prefix = (cfg and cfg.chat_prefix) or "[AI 工程师]"
  local color = (cfg and cfg.chat_color) or { r = 0.35, g = 0.85, b = 1, a = 1 }
  if cmd.player_index then
    local pl = game.get_player(cmd.player_index)
    if pl then pl.print(prefix .. " " .. msg, { color = color }) end
  else
    rcon.print(prefix .. " " .. msg)
  end
end

commands.add_command("fai-status", "查看 Factorio AI Bridge 运行状态、AI 角色与施工任务", function(cmd)
  local mod_v = script.active_mods[MOD_NAME] or "?"
  local sa_tag = script.active_mods["space-age"] and "Space Age" or "Vanilla"
  local cfg = util.cfg() or util.DEFAULT_CONFIG
  local agents = A.list()
  local jobs = B.status()
  local running, blocked = 0, 0
  for _, j in ipairs(jobs or {}) do
    if j.state == "running" then running = running + 1
    elseif j.state == "blocked" then blocked = blocked + 1 end
  end
  local a_desc = "未生成"
  if #agents > 0 then
    local parts = {}
    for _, a in ipairs(agents) do
      local pos = a.pos and string.format("(%.0f,%.0f)", a.pos.x, a.pos.y) or "?"
      parts[#parts + 1] = string.format("%s[%s@%s %s]", a.name or a.id, a.state or "?", a.surface or "?", pos)
    end
    a_desc = table.concat(parts, ", ")
  end
  print_to_caller(cmd, string.format(
    "Mod %s (%s) | 模式=%s | 安全边距=%d格 | 角色=%s | 施工中=%d 缺料=%d | 待取事件=%d",
    mod_v, sa_tag, util.effective_build_mode(), tonumber(cfg.human_margin) or 2,
    a_desc, running, blocked, (Q.summary().pending or 0)
  ))
end)

commands.add_command("fai-mode", "查看或切换 AI 建造模式：/fai-mode [ghost|character|character_free|instant]", function(cmd)
  local param = cmd.parameter and string.match(cmd.parameter, "^%s*(.-)%s*$") or ""
  if param == "" then
    local cfg = util.cfg() or util.DEFAULT_CONFIG
    local src = cfg.build_mode_from_game and "游戏内设置" or "启动器 / config.toml"
    print_to_caller(cmd, "当前建造模式=" .. util.effective_build_mode() .. "（来源：" .. src .. "）。切换用法：/fai-mode ghost | character | character_free | instant")
    return
  end
  if cmd.player_index then
    local pl = game.get_player(cmd.player_index)
    if pl and not pl.admin then
      print_to_caller(cmd, "仅服务器管理员可以切换建造模式。")
      return
    end
  end
  local ok, res = pcall(util.set_build_mode, string.lower(param), true)
  if not ok then
    print_to_caller(cmd, tostring(res))
    return
  end
  local cfg = util.cfg() or util.DEFAULT_CONFIG
  game.print(
    (cfg.chat_prefix or "[AI 工程师]") .. " 建造模式已切换为 " .. res.effective_build_mode .. "（新下发施工立即生效）",
    { color = cfg.chat_color or { r = 0.35, g = 0.85, b = 1, a = 1 } }
  )
end)

commands.add_command("fai-help", "查看 Factorio AI Bridge 快速上手指引与地图标记用法", function(cmd)
  print_to_caller(cmd, "快速上手：Windows 双击 fai-launcher.exe，或在终端运行 `fai setup` / `fai doctor`。")
  print_to_caller(cmd, "常用命令：/fai-status 查看状态；/fai-mode [ghost|character|character_free|instant] 实时切换建造模式；也可在 设置 → Mod 设置 → 地图 调整。")
  print_to_caller(cmd, "地图标记：[AI_ZONE] 指定 AI 建厂区 | [NO_AI] 划出禁建区 | [TAP:iron-plate] 分享玩家产线给 AI 复用。")
end)

script.on_event(defines.events.on_player_joined_game, function(e)
  if not (e and e.player_index) then return end
  local show = true
  if settings and settings.global and settings.global["fai-welcome-message"] then
    show = settings.global["fai-welcome-message"].value == true
  end
  if not show then return end
  storage.welcomed = storage.welcomed or {}
  if storage.welcomed[e.player_index] then return end
  storage.welcomed[e.player_index] = true
  local pl = game.get_player(e.player_index)
  if pl and pl.valid then
    local mod_v = script.active_mods[MOD_NAME] or "0.2.0"
    local cfg = util.cfg()
    local prefix = (cfg and cfg.chat_prefix) or "[AI 工程师]"
    local color = (cfg and cfg.chat_color) or { r = 0.35, g = 0.85, b = 1, a = 1 }
    pl.print(prefix .. " Mod " .. mod_v .. " 已就绪 — 输入 /fai-help 查看上手指引，/fai-status 查看状态（地图标记支持 [AI_ZONE] / [NO_AI] / [TAP:物品]）", { color = color })
  end
end)

---------------------------------------------------------------------------
-- 事件
---------------------------------------------------------------------------

script.on_event(defines.events.on_tick, function()
  local rpc = storage.rpc
  if rpc then
    local ha = rpc.has_agents
    if ha == nil then
      ha = A.has_agents()
      rpc.has_agents = ha
    end
    if ha then A.tick() end
  else
    A.tick()
  end
  if B.has_active_auto_jobs() then
    local budget = nil
    for _ = 1, 4 do
      local displaced, rem = B.tick(A.entity_unit_set(), budget)
      if not displaced then break end
      local moved = 0
      for _, req in ipairs(displaced) do
        moved = moved + A.step_aside(req.surface, req.box, req.pos)
      end
      if moved == 0 or not rem or rem <= 0 then break end
      budget = rem
    end
  end
end)

local POWER_INVALIDATE_TYPES = {
  ["electric-pole"] = true,
  generator = true,
  ["solar-panel"] = true,
  ["burner-generator"] = true,
  ["fusion-generator"] = true,
  ["lightning-attractor"] = true,
}

local function invalidate_power_entity(ent, built)
  if not (ent and ent.valid and ent.surface) then return end
  local sidx = ent.surface.index
  if ent.name == "boiler" or POWER_INVALIDATE_TYPES[ent.type] then
    S.invalidate_power_sample(sidx)
  elseif built then
    S.invalidate_power_sample_if_empty(sidx)
  end
end

local function invalidate_lab_nolab(ent)
  if ent and ent.valid and ent.type == "lab" and ent.surface then
    Q.invalidate_research_idle_nolab(ent.surface.index)
  end
end

script.on_event(defines.events.on_space_platform_built_entity, function(e)
  invalidate_power_entity(e.entity, true)
  invalidate_lab_nolab(e.entity)
end)

script.on_nth_tick(1800, function(e)
  local rpc = storage.rpc
  local last_dmg = rpc and rpc.last_damage_tick
  -- 平时与 DF.tick 内部 7200 tick 事件冷却对齐（每 2 游戏分钟巡检一次），近期受袭时立即恢复每 1800 tick 巡检
  if e.tick % 7200 == 0 or (last_dmg and e.tick - last_dmg <= 7200) then
    DF.tick()
  end
end)

script.on_nth_tick(60, function(e)
  pcall(PF.maintain_platform_store_holds)
  pcall(PF.maintain_platform_propellant_holds)
  pcall(PF.migrate_home_store_conditions)
  local cfg = util.cfg()
  local interval = tonumber(cfg and cfg.power_check_interval) or 0
  if interval > 0 and e.tick % interval == 0 then
    local ok, power = pcall(S.power, { skip_boilers = true })
    if ok then Q.check_power(power) end
    pcall(Q.check_research_idle)
  end
  -- 孤儿施工任务看门狗（每 10 秒）：任务还是 running，但没有任何工程师的队列挂着它（被 control_agent clear 清掉、
  -- 读档或其他中断），就重新排回登记的工程师队尾；否则 execute_plan 会永远等下去
  -- （2026-11-27 实机第 4 局：5 个任务 running 0 进度、角色 IDLE 停了 10 个小时）
  if e.tick % 600 == 0 and (not storage.rpc or storage.rpc.has_agents ~= false) then
    pcall(function()
      for _, j in ipairs(B.running_character_jobs()) do
        if A.exists(j.agent) and not A.job_has_worker(j.id) then
          A.enqueue(j.agent, { kind = "build", job = j.id })
        end
      end
    end)
  end
end)

script.on_nth_tick(3600, function(e)
  Q.gc()
  B.gc()
  A.gc()
  local rpc = storage.rpc
  if not rpc then return end
  rpc.has_agents = A.has_agents()
  for _, id in ipairs(util.sorted_keys(rpc.outbox)) do
    local ob = rpc.outbox[id]
    if ob and e.tick - ob.tick > 7200 then rpc.outbox[id] = nil end
  end
  for _, uid in ipairs(util.sorted_keys(rpc.inbox)) do
    local box = rpc.inbox[uid]
    if box and e.tick - box.tick > 7200 then rpc.inbox[uid] = nil end
  end
end)

local damage_filters = {
  { filter = "type", type = "unit", invert = true },
  { filter = "type", type = "unit-spawner", invert = true, mode = "and" },
  { filter = "type", type = "tree", invert = true, mode = "and" },
  { filter = "type", type = "simple-entity", invert = true, mode = "and" },
  { filter = "final-damage-amount", comparison = ">", value = 0, mode = "and" },
}
if script.active_mods["space-age"] then
  damage_filters[#damage_filters + 1] = { filter = "type", type = "asteroid", invert = true, mode = "and" }
end

script.on_event(defines.events.on_research_finished, function(e)
  -- 先补队，事件里报的就是补队后的队列
  if e.research and e.research.valid and e.research.force.name == util.cfg().force then
    top_up_research_goals(e.research.force)
  end
  Q.on_research_finished(e)
end)
script.on_event(defines.events.on_entity_damaged, function(e)
  local ent = e.entity
  if not (ent and ent.valid) then return end
  local cfg = util.cfg()
  if cfg and ent.force.name ~= cfg.force then return end
  if storage.rpc then storage.rpc.last_damage_tick = game.tick end
  Q.on_entity_damaged(e, A.id_of_entity(e.entity))
end, damage_filters)
script.on_event(defines.events.on_entity_died, function(e)
  local ent = e.entity
  local cfg = util.cfg()
  if storage.rpc and ent and ent.valid and cfg and ent.force.name == cfg.force then
    storage.rpc.last_damage_tick = game.tick
  end
  invalidate_power_entity(ent, false)
  Q.on_entity_died(e)
  B.note_ai_death(ent)
  B.forget(ent)
end)
script.on_event(defines.events.on_post_entity_died, B.tag_death_ghost)
script.on_event(defines.events.on_console_chat, Q.on_console_chat)
script.on_event(defines.events.on_script_path_request_finished, A.on_path_finished)
script.on_event(defines.events.on_robot_built_entity, function(e)
  invalidate_power_entity(e.entity, true)
  invalidate_lab_nolab(e.entity)
  B.on_built_from_ghost(e)
end)
script.on_event(defines.events.on_built_entity, function(e)
  invalidate_power_entity(e.entity, true)
  invalidate_lab_nolab(e.entity)
  B.on_built_from_ghost(e)
end)
local raised_built_filters = {
  { filter = "name", name = "boiler" },
  { filter = "type", type = "electric-pole", mode = "or" },
  { filter = "type", type = "generator", mode = "or" },
  { filter = "type", type = "solar-panel", mode = "or" },
  { filter = "type", type = "burner-generator", mode = "or" },
  { filter = "type", type = "lab", mode = "or" },
}
if script.active_mods["space-age"] then
  raised_built_filters[#raised_built_filters + 1] = { filter = "type", type = "fusion-generator", mode = "or" }
  raised_built_filters[#raised_built_filters + 1] = { filter = "type", type = "lightning-attractor", mode = "or" }
  if defines.events.on_space_platform_changed_state then
    script.on_event(defines.events.on_space_platform_changed_state, PF.on_platform_state_changed)
  end
end
script.on_event(defines.events.script_raised_built, function(e)
  invalidate_power_entity(e.entity, true)
  invalidate_lab_nolab(e.entity)
end, raised_built_filters)
script.on_event({ defines.events.on_player_mined_entity, defines.events.on_robot_mined_entity, defines.events.script_raised_destroy }, function(e)
  if e.name == defines.events.on_robot_mined_entity then RT.on_robot_mined(e) end
  invalidate_power_entity(e.entity, false)
  B.forget(e.entity)
end)
