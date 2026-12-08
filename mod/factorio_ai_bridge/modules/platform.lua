-- 太空平台（阶段 E2 + Track C 星际航行与小行星防线）：建平台、画虚影（含炮塔优先级/装弹/多过滤）、读防御与航行状态、设航线时刻表。
-- 平台的起步包和施工材料全走原生物流（发射井在机器人物流网里、自动为轨道上的平台请求物品）。

local util = require("modules.util")
local B = require("modules.builder")

local P = {}

local function inv_names(defs)
  local m = {}
  for k, v in pairs(defs) do m[v] = k end
  return m
end

local function find(name)
  for _, p in pairs(util.force().platforms) do
    if p.valid and p.name == name then return p end
  end
  return nil
end

local function state_name(p)
  return inv_names(defines.space_platform_state)[p.state] or tostring(p.state)
end

--- 打开发射井“自动为轨道上的平台请求物品”。positions 给了只改这几座（AI 建的），不给就不改
local function silo_requests(surf, force, positions)
  local out = {}
  for _, pos in ipairs(positions or {}) do
    local e = surf.find_entities_filtered { position = { pos[1], pos[2] }, type = "rocket-silo", force = force }[1]
    if e then
      e.use_transitional_requests = true
      out[#out + 1] = {
        x = e.position.x, y = e.position.y, logistic = e.logistic_network ~= nil or nil,
        target = e.transitional_request_target and e.transitional_request_target.name or nil,
      }
    end
  end
  return out
end

--- 新建平台（同名的已有就直接返回它）；顺带打开给定发射井的自动请求
function P.create(a)
  local force = util.force()
  local name = a.name
  if type(name) ~= "string" or name == "" then error("平台名不能为空") end
  local p = find(name)
  local created = false
  if not p then
    local pack = a.starter_pack or "space-platform-starter-pack"
    if not prototypes.item[pack] then error("没有起步包 " .. tostring(pack)) end
    p = force.create_space_platform { name = name, planet = a.planet or "nauvis", starter_pack = pack }
    if not p then error("新建平台失败") end
    created = true
  end
  local surf = util.surface(a.surface)
  return { index = p.index, name = p.name, state = state_name(p), created = created,
           silos = silo_requests(surf, force, a.silos) }
end

-- A native launch never adopts a player platform by display name. Remember
-- the game index in the save before any following call or ledger write.
local function owner_table(force)
  storage.fai_platform_owners = storage.fai_platform_owners or {}
  storage.fai_platform_owners[force.index] = storage.fai_platform_owners[force.index] or {}
  return storage.fai_platform_owners[force.index]
end

local function owned_platform(force, name, index)
  local owner = owner_table(force)[name]
  if not owner or (index and owner.index ~= index) then
    error("没有可核对的 AI 平台所有权")
  end
  for _, p in pairs(force.platforms) do
    if p.valid and p.index == owner.index then
      if p.name ~= name then error("AI 平台已改名，未修改任何平台") end
      return p, owner
    end
  end
  error("已记录的 AI 平台已不在，未自动接管同名平台")
end

function P.create_owned(a)
  local force = util.force()
  local name = a.name
  if type(name) ~= "string" or not name:match("%S") then error("平台名不能为空") end
  if type(a.layout) ~= "string" then error("平台布局无效") end
  local surf = util.surface(a.surface)
  local map = owner_table(force)
  local p, owner
  local created = false
  if map[name] then
    p, owner = owned_platform(force, name)
    if owner.planet ~= a.planet or owner.layout ~= a.layout then
      error("平台名已绑定其他行星或布局，未修改任何平台")
    end
  else
    if find(name) then error("已有未登记所有权的同名平台，请使用不同名称") end
    p = force.create_space_platform { name = name, planet = a.planet, starter_pack = "space-platform-starter-pack" }
    if not p then error("新建平台失败") end
    map[name] = { index = p.index, planet = a.planet, layout = a.layout }
    created = true
  end
  return { index = p.index, name = p.name, state = state_name(p), created = created,
           silos = silo_requests(surf, force, a.silos) }
end

--- 在平台上放虚影：tiles = {{x, y}, ...}，entities = {{n, x, y, d, r, f, fs, am, pt, iu}, ...}。
--- 支持机械臂单/多过滤、炮塔弹药 insert_plan、炮塔小行星目标优先级（pt / iu），全 pcall 保护。
local function platform_ghosts(a, p)
  if not p then error("没有平台 " .. tostring(a.name)) end
  if not (p.hub and p.hub.valid) then return { ready = false, state = state_name(p) } end
  local s, force = p.surface, p.force
  local tile = a.tile or "space-platform-foundation"
  local nt, ne, skip, fail = 0, 0, 0, {}
  for _, t in ipairs(a.tiles or {}) do
    local x, y = t[1], t[2]
    local pos = { x + 0.5, y + 0.5 }
    if s.get_tile(x, y).name == tile or s.count_entities_filtered { position = pos, name = "tile-ghost", limit = 1 } > 0 then
      skip = skip + 1
    else
      local g = s.create_entity { name = "tile-ghost", inner_name = tile, position = pos, force = force }
      if g then nt = nt + 1 else fail[#fail + 1] = { "tile", x, y } end
    end
  end
  for _, e in ipairs(a.entities or {}) do
    local name, x, y = e.n, e.x, e.y
    if not prototypes.entity[name] then error("实体名无效: " .. tostring(name)) end
    local have = s.find_entities_filtered { position = { x, y }, force = force }
    local dup = false
    for _, h in pairs(have) do
      if h.name == name or (h.type == "entity-ghost" and h.ghost_name == name) then dup = true end
    end
    if dup then
      skip = skip + 1
    else
      local g = s.create_entity { name = "entity-ghost", inner_name = name, position = { x, y },
                                  direction = util.parse_direction(e.d), force = force, recipe = e.r, type = e.u }
      if g then
        if e.f then
          pcall(function() g.use_filters = true end)
          pcall(function() g.set_filter(1, e.f) end)
        elseif type(e.fs) == "table" then
          pcall(function()
            g.use_filters = true
            for idx, fn in ipairs(e.fs) do g.set_filter(idx, fn) end
          end)
        end
        if type(e.pt) == "table" then
          pcall(function()
            for idx, tgt in ipairs(e.pt) do
              if prototypes.entity[tgt] then
                g.set_priority_target(idx, tgt)
              end
            end
          end)
        end
        if e.sp then
          pcall(function() g.inserter_spoil_priority = e.sp end)
        end
        if e.iu then
          pcall(function() g.ignore_unprioritised_targets = true end)
        end
        if type(e.am) == "table" and e.am.i and e.am.n then
          pcall(function()
            g.insert_plan = { { id = { name = e.am.i }, items = { in_inventory = {
              { inventory = defines.inventory.turret_ammo, stack = 0, count = math.floor(e.am.n) } } } } }
          end)
        end
        ne = ne + 1
      else
        fail[#fail + 1] = { name, x, y }
      end
    end
  end
  -- Pre-wire pure-vanilla startup & throttle ghost circuits so newly built entities
  -- obey charge-gating and parked-pump hold from tick 0 (zero disabled_by_script).
  local W = defines.wire_connector_id
  local function find_real_or_ghost(inner, pos)
    if not pos then return nil end
    local real = s.find_entity(inner, pos)
    if real and real.valid and real.force == force then return real end
    for _, g in ipairs(s.find_entities_filtered { position = pos, name = "entity-ghost", force = force }) do
      if g.valid and g.ghost_name == inner then return g end
    end
  end
  if type(a.fusion_startup) == "table" and a.fusion_startup.charge_sensor and a.fusion_startup.cell_inserter then
    local acc = find_real_or_ghost("accumulator", a.fusion_startup.charge_sensor)
    local ins = find_real_or_ghost("inserter", a.fusion_startup.cell_inserter)
    if acc and ins then
      pcall(function()
        local acb = acc.get_or_create_control_behavior()
        acb.read_charge = true
        local icb = ins.get_or_create_control_behavior()
        icb.circuit_enable_disable = true
        icb.circuit_condition = {
          first_signal = { type = "virtual", name = "signal-A" },
          comparator = ">=",
          constant = math.floor(a.fusion_startup.min_charge_pct or 55),
        }
        local aw = acc.get_wire_connector(W.circuit_green, true)
        local iw = ins.get_wire_connector(W.circuit_green, true)
        if not aw.is_connected_to(iw) then aw.connect_to(iw, false) end
      end)
    end
  end
  if type(a.throttle) == "table" and a.throttle.pump and type(a.throttle.combinators) == "table" then
    local pump = find_real_or_ghost("pump", a.throttle.pump)
    local gate = find_real_or_ghost("decider-combinator", a.throttle.combinators.gate)
    if pump then
      pcall(function()
        local pcb = pump.get_or_create_control_behavior()
        pcb.circuit_enable_disable = true
        pcb.circuit_condition = {
          first_signal = { type = "virtual", name = "signal-P" },
          comparator = ">",
          constant = 0,
        }
        -- Factorio only enforces circuit_enable_disable once a wire is connected.
        if gate then
          local gw = gate.get_wire_connector(W.combinator_output_red, true)
          local pw = pump.get_wire_connector(W.circuit_red, true)
          if not gw.is_connected_to(pw) then gw.connect_to(pw, false) end
        end
      end)
    end
  end
  return { ready = true, tiles = nt, entities = ne, skipped = skip, failed = fail,
           request_missing = p.hub.request_missing_construction_materials }
end

local STORES_ROCKET_CAPACITY_GRAMS = 1000000
local STORES_WAIT_MAX_TICKS = 1800000

--- Configure a persistent Hub logistic section (`fai:stores:<index>`) for ship ammo, fuel, and
--- repair packs so armed hulls automatically stock and refill from their launch planet.
local function configure_hub_stores(p, planet, stores)
  if not (p and p.valid and p.hub and p.hub.valid) then return false end
  if type(stores) ~= "table" or next(stores) == nil then return false end
  local secs = p.hub.get_logistic_sections()
  if not secs then
    local ok_pt, pt = pcall(function() return p.hub.get_requester_point() end)
    if ok_pt and pt then secs = pt end
  end
  if not secs then return false end
  local group = string.format("fai:stores:%d", p.index)
  local sec = nil
  for _, s in pairs(secs.sections or {}) do
    if s.group == group then
      sec = s
      break
    end
  end
  if not sec then
    sec = secs.add_section(group)
  end
  if not sec then return false end
  local import_planet = planet or "nauvis"
  for _, item in ipairs(util.sorted_keys(stores)) do
    local cnt = math.floor(tonumber(stores[item]) or 0)
    local iproto = prototypes.item[item]
    if cnt > 0 and iproto then
      local slot, existing = nil, nil
      local used = {}
      for i, f in pairs(sec.filters or {}) do
        used[i] = true
        if f.value and f.value.name == item then
          slot, existing = i, f
        end
      end
      if not slot then
        slot = 1
        while used[slot] do slot = slot + 1 end
      end
      local mdc = nil
      local w = iproto.weight or 0
      if w > 0 then
        local cap = math.max(1, math.floor(STORES_ROCKET_CAPACITY_GRAMS / w))
        if cnt < cap then mdc = cnt end
      end
      local unchanged = existing ~= nil
        and (existing.min or 0) == cnt
        and (existing.import_from and existing.import_from.name or nil) == import_planet
        and existing.minimum_delivery_count == mdc
      if not unchanged then
        local filter = { value = { name = item, quality = "normal" }, min = cnt, import_from = import_planet }
        if mdc then filter.minimum_delivery_count = mdc end
        pcall(function() sec.set_slot(slot, filter) end)
      end
    end
  end
  return true
end

function P.ghosts(a)
  return platform_ghosts(a, find(a.name))
end

function P.ghosts_owned(a)
  if type(a.index) ~= "number" then error("缺少可核对的平台编号") end
  local p, owner = owned_platform(util.force(), a.name, a.index)
  if owner.layout ~= a.layout then error("记录的平台布局不匹配") end
  local result = platform_ghosts(a, p)
  if result.ready and a.throttle then owner.throttle = a.throttle end
  if result.ready and a.collector_filters then owner.collector_filters = a.collector_filters end
  if result.ready and a.propellant_gates then owner.propellant_gates = a.propellant_gates end
  if result.ready and a.fusion_startup and not owner.fusion_startup then
    owner.fusion_startup = a.fusion_startup
  end
  if result.ready and type(a.hub_stores) == "table" and next(a.hub_stores) ~= nil then
    owner.hub_stores = a.hub_stores
    owner.stores_planet = owner.planet or "nauvis"
    -- Deep-space fusion hulls carry >59 hub_stores slots that rely on cargo-bays; defer
    -- requesting stores until P.set_schedule runs after full hull construction (199 slots).
    if not owner.fusion_startup then
      configure_hub_stores(p, owner.stores_planet, owner.hub_stores)
    end
  end
  return result
end

local function configure_propellant_gates(p, gates)
  if type(gates) ~= "table" then return true end
  local surface, force = p.surface, p.force
  local W = defines.wire_connector_id
  local function find_owned(name, pos)
    local e = pos and surface.find_entity(name, pos)
    if e and e.valid and e.force == force then return e end
  end
  local function find_inserter(pos)
    if not pos then return nil end
    for _, e in ipairs(surface.find_entities_filtered { position = pos, type = "inserter", force = force }) do
      if e.valid then return e end
    end
  end
  local ox_tank = find_owned("storage-tank", gates.oxidizer_tank)
  local fu_tank = find_owned("storage-tank", gates.fuel_tank)
  local fu_ins = find_inserter(gates.fuel_inserter)
  local ox_ins = gates.oxidizer_inserter and find_inserter(gates.oxidizer_inserter) or nil
  local coal_ins_list = {}
  for _, pos in ipairs(gates.coal_inserters or (gates.coal_inserter and { gates.coal_inserter } or {})) do
    local ci = find_inserter(pos)
    if ci then coal_ins_list[#coal_ins_list + 1] = ci end
  end
  if not (ox_tank and fu_tank and fu_ins and #coal_ins_list > 0) then return false end
  local function link(a, b)
    if not a.is_connected_to(b) then a.connect_to(b, false) end
  end
  link(ox_tank.get_wire_connector(W.circuit_red, true), fu_ins.get_wire_connector(W.circuit_red, true))
  link(fu_tank.get_wire_connector(W.circuit_red, true), fu_ins.get_wire_connector(W.circuit_red, true))
  local fcb = fu_ins.get_or_create_control_behavior()
  fcb.circuit_enable_disable = true
  fcb.circuit_condition = {
    first_signal = { type = "fluid", name = "thruster-fuel" },
    comparator = "<=",
    second_signal = { type = "fluid", name = "thruster-oxidizer" },
  }
  if ox_ins then
    link(ox_tank.get_wire_connector(W.circuit_red, true), ox_ins.get_wire_connector(W.circuit_red, true))
    link(fu_tank.get_wire_connector(W.circuit_red, true), ox_ins.get_wire_connector(W.circuit_red, true))
    local ocb = ox_ins.get_or_create_control_behavior()
    ocb.circuit_enable_disable = true
    ocb.circuit_condition = {
      first_signal = { type = "fluid", name = "thruster-oxidizer" },
      comparator = "<=",
      second_signal = { type = "fluid", name = "thruster-fuel" },
    }
  end
  for _, coal_ins in ipairs(coal_ins_list) do
    link(fu_tank.get_wire_connector(W.circuit_red, true), coal_ins.get_wire_connector(W.circuit_red, true))
    local ccb = coal_ins.get_or_create_control_behavior()
    ccb.circuit_enable_disable = true
    ccb.circuit_condition = {
      first_signal = { type = "fluid", name = "thruster-fuel" },
      comparator = ">=",
      constant = math.floor(gates.coal_min_fuel or 4000),
    }
  end
  if gates.calcite_sensor_belt and gates.east_basic_overflow then
    local belt = find_owned("transport-belt", gates.calcite_sensor_belt)
    local ovf = find_inserter(gates.east_basic_overflow)
    if belt and ovf then
      local bcb = belt.get_or_create_control_behavior()
      bcb.read_contents = true
      if not pcall(function() bcb.read_contents_mode = defines.control_behavior.transport_belt.content_read_mode.entire_belt_hold end) then
        pcall(function() bcb.read_contents_mode = defines.control_behavior.transport_belt.content_read_mode.hold end)
      end
      link(belt.get_wire_connector(W.circuit_green, true), ovf.get_wire_connector(W.circuit_green, true))
      local vcb = ovf.get_or_create_control_behavior()
      vcb.circuit_enable_disable = true
      vcb.circuit_condition = {
        first_signal = { type = "item", name = "calcite" },
        comparator = ">=",
        constant = math.floor(gates.calcite_min_buffered or 2),
      }
    end
  end
  if gates.sulfur_sensor_belt and type(gates.explosives_sulfur_gates) == "table" then
    local sbelt = find_owned("transport-belt", gates.sulfur_sensor_belt)
    if sbelt then
      local sbcb = sbelt.get_or_create_control_behavior()
      sbcb.read_contents = true
      pcall(function() sbcb.read_contents_mode = defines.control_behavior.transport_belt.content_read_mode.hold end)
      local function bind_sulfur_gate(gpos, min_sulfur)
        local gins = find_inserter(gpos)
        if gins then
          link(sbelt.get_wire_connector(W.circuit_green, true), gins.get_wire_connector(W.circuit_green, true))
          local gcb = gins.get_or_create_control_behavior()
          gcb.circuit_enable_disable = true
          gcb.circuit_condition = {
            first_signal = { type = "item", name = "sulfur" },
            comparator = ">=",
            constant = min_sulfur,
          }
        end
      end
      for _, gpos in ipairs(gates.explosives_sulfur_gates) do
        bind_sulfur_gate(gpos, 1)
      end
      for _, gpos in ipairs(gates.explosives_sulfur_gates_secondary or {}) do
        bind_sulfur_gate(gpos, math.floor(gates.explosives_secondary_min_sulfur or 3))
      end
    end
  end
  local function sqdist(a, b)
    local dx, dy = a.position.x - b.position.x, a.position.y - b.position.y
    return dx * dx + dy * dy
  end
  local function nearest_entity(list, target)
    local best, best_d
    for _, e in ipairs(list) do
      local d = sqdist(e, target)
      if not best_d or d < best_d then best, best_d = e, d end
    end
    return best
  end
  local fuel_poles = {}
  for _, pos in ipairs(gates.fuel_relays or {}) do
    local pole = find_owned("medium-electric-pole", pos)
    if pole then fuel_poles[#fuel_poles + 1] = pole end
  end
  if #fuel_poles > 0 then
    local start_pole = nearest_entity(fuel_poles, fu_tank)
    if start_pole then
      link(fu_tank.get_wire_connector(W.circuit_green, true), start_pole.get_wire_connector(W.circuit_green, true))
    end
    for i = 1, #fuel_poles - 1 do
      link(fuel_poles[i].get_wire_connector(W.circuit_green, true), fuel_poles[i + 1].get_wire_connector(W.circuit_green, true))
    end
    if gates.basic_carbonic_gate then
      local bc = find_inserter(gates.basic_carbonic_gate)
      local tap = bc and nearest_entity(fuel_poles, bc)
      if bc and tap then
        link(tap.get_wire_connector(W.circuit_green, true), bc.get_wire_connector(W.circuit_green, true))
        local bcb = bc.get_or_create_control_behavior()
        bcb.circuit_enable_disable = true
        bcb.circuit_condition = {
          first_signal = { type = "fluid", name = "thruster-fuel" },
          comparator = "<",
          constant = math.floor(gates.basic_carbonic_max_fuel or 14000),
        }
      end
    end
    if gates.stern_metallic_gate then
      local sm = find_inserter(gates.stern_metallic_gate)
      local tap = sm and nearest_entity(fuel_poles, sm)
      if sm and tap then
        link(tap.get_wire_connector(W.circuit_green, true), sm.get_wire_connector(W.circuit_green, true))
        local smcb = sm.get_or_create_control_behavior()
        smcb.circuit_enable_disable = true
        if gates.stern_iron_sensor_belt then
          smcb.circuit_condition = {
            first_signal = { type = "item", name = "iron-ore" },
            comparator = ">=",
            constant = math.floor(gates.stern_min_bow_iron_ore or 16),
          }
        elseif gates.power_sensor then
          smcb.circuit_condition = {
            first_signal = { type = "virtual", name = "signal-A" },
            comparator = ">=",
            constant = math.floor(gates.crusher_min_charge_pct or 45),
          }
        else
          smcb.circuit_condition = {
            first_signal = { type = "fluid", name = "thruster-fuel" },
            comparator = ">=",
            constant = math.floor(gates.stern_metallic_min_fuel or 5000),
          }
        end
      end
    end
    local mag_gates = gates.mag_craft_gates
    if (type(mag_gates) ~= "table" or #mag_gates == 0) and gates.mag_craft_gate then
      mag_gates = { gates.mag_craft_gate }
    end
    if type(mag_gates) == "table" and #mag_gates > 0 and p.hub and p.hub.valid then
      local hcb = p.hub.get_or_create_control_behavior()
      pcall(function() hcb.read_contents = true end)
      link(p.hub.get_wire_connector(W.circuit_red, true), fuel_poles[1].get_wire_connector(W.circuit_red, true))
      for i = 1, #fuel_poles - 1 do
        link(fuel_poles[i].get_wire_connector(W.circuit_red, true), fuel_poles[i + 1].get_wire_connector(W.circuit_red, true))
      end
      for _, mpos in ipairs(mag_gates) do
        local mg = find_inserter(mpos)
        local tap = mg and nearest_entity(fuel_poles, mg)
        if mg and tap then
          link(tap.get_wire_connector(W.circuit_red, true), mg.get_wire_connector(W.circuit_red, true))
          local mcb = mg.get_or_create_control_behavior()
          mcb.circuit_enable_disable = true
          mcb.circuit_condition = {
            first_signal = { type = "item", name = "firearm-magazine" },
            comparator = "<",
            constant = math.floor(gates.mag_craft_max or 700),
          }
        end
      end
    end
    if gates.stern_mag_craft_gate and p.hub and p.hub.valid then
      local smg = find_inserter(gates.stern_mag_craft_gate)
      local tap = smg and nearest_entity(fuel_poles, smg)
      if smg and tap then
        local hcb = p.hub.get_or_create_control_behavior()
        pcall(function() hcb.read_contents = true end)
        link(p.hub.get_wire_connector(W.circuit_red, true), fuel_poles[1].get_wire_connector(W.circuit_red, true))
        for i = 1, #fuel_poles - 1 do
          link(fuel_poles[i].get_wire_connector(W.circuit_red, true), fuel_poles[i + 1].get_wire_connector(W.circuit_red, true))
        end
        link(tap.get_wire_connector(W.circuit_red, true), smg.get_wire_connector(W.circuit_red, true))
        local smcb = smg.get_or_create_control_behavior()
        smcb.circuit_enable_disable = true
        smcb.circuit_condition = {
          first_signal = { type = "item", name = "firearm-magazine" },
          comparator = "<",
          constant = math.floor(gates.stern_mag_craft_max or 2400),
        }
      end
    end
    if gates.railgun_craft_gate and p.hub and p.hub.valid then
      local rcg = find_inserter(gates.railgun_craft_gate)
      local tap = rcg and nearest_entity(fuel_poles, rcg)
      if rcg and tap then
        local hcb = p.hub.get_or_create_control_behavior()
        pcall(function() hcb.read_contents = true end)
        link(p.hub.get_wire_connector(W.circuit_red, true), fuel_poles[1].get_wire_connector(W.circuit_red, true))
        for i = 1, #fuel_poles - 1 do
          link(fuel_poles[i].get_wire_connector(W.circuit_red, true), fuel_poles[i + 1].get_wire_connector(W.circuit_red, true))
        end
        link(tap.get_wire_connector(W.circuit_red, true), rcg.get_wire_connector(W.circuit_red, true))
        local rcb = rcg.get_or_create_control_behavior()
        rcb.circuit_enable_disable = true
        rcb.circuit_condition = {
          first_signal = { type = "item", name = "railgun-ammo" },
          comparator = "<",
          constant = math.floor(gates.railgun_craft_max or 750),
        }
      end
    end
  end
  for _, rg in ipairs(gates.crusher_return_gates or {}) do
    local sb = rg.sensor_type == "inserter" and find_inserter(rg.sensor) or find_owned("transport-belt", rg.sensor)
    local ge = rg.gate_type == "inserter" and find_inserter(rg.gate) or find_owned("transport-belt", rg.gate)
    if sb and ge and rg.chunk then
      local sbcb = sb.get_or_create_control_behavior()
      if rg.sensor_type == "inserter" then
        sbcb.circuit_read_hand_contents = true
        pcall(function() sbcb.circuit_hand_read_mode = defines.control_behavior.inserter.hand_read_mode.hold end)
      else
        sbcb.read_contents = true
        local rmode = rg.entire_belt
          and defines.control_behavior.transport_belt.content_read_mode.entire_belt_hold
          or defines.control_behavior.transport_belt.content_read_mode.hold
        pcall(function() sbcb.read_contents_mode = rmode end)
      end
      link(sb.get_wire_connector(W.circuit_red, true), ge.get_wire_connector(W.circuit_red, true))
      local gcb = ge.get_or_create_control_behavior()
      gcb.circuit_enable_disable = true
      gcb.circuit_condition = {
        first_signal = { type = "item", name = rg.chunk },
        comparator = rg.comparator or "=",
        constant = math.floor(rg.constant or 0),
      }
    end
  end
  if type(gates.repro) == "table" then
    local rp = gates.repro
    local intake = find_inserter(rp.intake)
    local cap = find_inserter(rp.cap)
    local cst = rp.constant and find_owned("constant-combinator", rp.constant) or nil
    local mdec = rp.metallic_decider and find_owned("decider-combinator", rp.metallic_decider) or nil
    local dec = find_owned("decider-combinator", rp.decider)
    local obelt = find_owned("transport-belt", rp.oval_belt)
    local rpoles = {}
    for _, pos in ipairs(rp.relays or (rp.relay and { rp.relay } or {})) do
      local pole = find_owned("medium-electric-pole", pos)
      if pole then rpoles[#rpoles + 1] = pole end
    end
    if intake and cap and (cst or mdec) and dec and obelt and #rpoles > 0 then
      local obcb = obelt.get_or_create_control_behavior()
      obcb.read_contents = true
      if not pcall(function() obcb.read_contents_mode = defines.control_behavior.transport_belt.content_read_mode.entire_belt_hold end) then
        pcall(function() obcb.read_contents_mode = defines.control_behavior.transport_belt.content_read_mode.hold end)
      end
      local ibelt = rp.ice_belt and find_owned("transport-belt", rp.ice_belt) or nil
      local dcb = dec.get_or_create_control_behavior()
      if mdec and ibelt then
        -- Dual-decider per-chunk gating: RED carries oval contents via rpoles[1], GREEN carries West ice belt via rpoles.
        -- Metallic filter enables only while oval metallic < metallic_oval_max; oxide filter enables only while ice >= oxide_min_ice AND oval oxide < oxide_oval_max.
        local ibcb = ibelt.get_or_create_control_behavior()
        ibcb.read_contents = true
        if not pcall(function() ibcb.read_contents_mode = defines.control_behavior.transport_belt.content_read_mode.entire_belt_hold end) then
          pcall(function() ibcb.read_contents_mode = defines.control_behavior.transport_belt.content_read_mode.hold end)
        end
        link(dec.get_wire_connector(W.combinator_input_green, true), rpoles[1].get_wire_connector(W.circuit_green, true))
        for i = 1, #rpoles - 1 do
          link(rpoles[i].get_wire_connector(W.circuit_green, true), rpoles[i + 1].get_wire_connector(W.circuit_green, true))
        end
        link(rpoles[#rpoles].get_wire_connector(W.circuit_green, true), ibelt.get_wire_connector(W.circuit_green, true))
        link(obelt.get_wire_connector(W.circuit_red, true), rpoles[1].get_wire_connector(W.circuit_red, true))
        link(rpoles[1].get_wire_connector(W.circuit_red, true), dec.get_wire_connector(W.combinator_input_red, true))
        link(rpoles[1].get_wire_connector(W.circuit_red, true), mdec.get_wire_connector(W.combinator_input_red, true))
        link(rpoles[1].get_wire_connector(W.circuit_red, true), cap.get_wire_connector(W.circuit_red, true))
        dcb.parameters = {
          conditions = {
            {
              first_signal = { type = "item", name = "ice" },
              comparator = ">=",
              constant = math.floor(rp.oxide_min_ice or 16),
            },
            {
              first_signal = { type = "item", name = "oxide-asteroid-chunk" },
              comparator = "<",
              constant = math.floor(rp.oxide_oval_max or 4),
              compare_type = "and",
            },
          },
          outputs = { {
            signal = { type = "item", name = "oxide-asteroid-chunk" },
            copy_count_from_input = false,
          } },
        }
        local mdcb = mdec.get_or_create_control_behavior()
        if rp.metallic_min_iron_ore then
          link(rpoles[1].get_wire_connector(W.circuit_green, true), mdec.get_wire_connector(W.combinator_input_green, true))
          mdcb.parameters = {
            conditions = {
              {
                first_signal = { type = "item", name = "iron-ore" },
                comparator = ">=",
                constant = math.floor(rp.metallic_min_iron_ore),
              },
              {
                first_signal = { type = "item", name = "metallic-asteroid-chunk" },
                comparator = "<",
                constant = math.floor(rp.metallic_oval_max or 3),
                compare_type = "and",
              },
            },
            outputs = { {
              signal = { type = "item", name = "metallic-asteroid-chunk" },
              copy_count_from_input = false,
            } },
          }
        else
          mdcb.parameters = {
            conditions = { {
              first_signal = { type = "item", name = "metallic-asteroid-chunk" },
              comparator = "<",
              constant = math.floor(rp.metallic_oval_max or 3),
            } },
            outputs = { {
              signal = { type = "item", name = "metallic-asteroid-chunk" },
              copy_count_from_input = false,
            } },
          }
        end
        link(mdec.get_wire_connector(W.combinator_output_red, true), dec.get_wire_connector(W.combinator_output_red, true))
        link(dec.get_wire_connector(W.combinator_output_red, true), intake.get_wire_connector(W.circuit_red, true))
        if rp.oxide_repro_2_intake and rp.oxide_repro_2_relay then
          local intake2 = find_inserter(rp.oxide_repro_2_intake)
          local relay2 = find_owned("medium-electric-pole", rp.oxide_repro_2_relay)
          if intake2 and relay2 then
            link(rpoles[1].get_wire_connector(W.circuit_green, true), relay2.get_wire_connector(W.circuit_green, true))
            link(relay2.get_wire_connector(W.circuit_green, true), intake2.get_wire_connector(W.circuit_green, true))
            local cb2 = intake2.get_or_create_control_behavior()
            cb2.circuit_enable_disable = true
            cb2.circuit_condition = {
              first_signal = { type = "item", name = "ice" },
              comparator = ">=",
              constant = math.floor(rp.oxide_min_ice or 16),
            }
          end
        end
      else
        if ibelt then
          local ibcb = ibelt.get_or_create_control_behavior()
          ibcb.read_contents = true
          if not pcall(function() ibcb.read_contents_mode = defines.control_behavior.transport_belt.content_read_mode.entire_belt_hold end) then
            pcall(function() ibcb.read_contents_mode = defines.control_behavior.transport_belt.content_read_mode.hold end)
          end
          link(dec.get_wire_connector(W.combinator_input_green, true), rpoles[1].get_wire_connector(W.circuit_green, true))
          for i = 1, #rpoles - 1 do
            link(rpoles[i].get_wire_connector(W.circuit_green, true), rpoles[i + 1].get_wire_connector(W.circuit_green, true))
          end
          link(rpoles[#rpoles].get_wire_connector(W.circuit_green, true), ibelt.get_wire_connector(W.circuit_green, true))
          dcb.parameters = {
            conditions = { {
              first_signal = { type = "item", name = "ice" },
              comparator = ">=",
              constant = math.floor(rp.oxide_min_ice or 20),
            } },
            outputs = { {
              signal = { type = "item", name = "oxide-asteroid-chunk" },
              copy_count_from_input = false,
            } },
          }
        else
          local tap = nearest_entity(fuel_poles, rpoles[1])
          if tap then
            link(tap.get_wire_connector(W.circuit_green, true), rpoles[1].get_wire_connector(W.circuit_green, true))
            for i = 1, #rpoles - 1 do
              link(rpoles[i].get_wire_connector(W.circuit_green, true), rpoles[i + 1].get_wire_connector(W.circuit_green, true))
            end
            link(rpoles[#rpoles].get_wire_connector(W.circuit_green, true), dec.get_wire_connector(W.combinator_input_green, true))
          end
          dcb.parameters = {
            conditions = { {
              first_signal = { type = "fluid", name = "thruster-fuel" },
              comparator = ">=",
              constant = math.floor(rp.oxide_min_fuel or 15000),
            } },
            outputs = { {
              signal = { type = "item", name = "oxide-asteroid-chunk" },
              copy_count_from_input = false,
            } },
          }
        end
        local ccb_r = cst.get_or_create_control_behavior()
        local sec_r = ccb_r.get_section(1) or ccb_r.add_section()
        if sec_r then
          if sec_r.filters then
            for i, _ in pairs(sec_r.filters) do pcall(function() sec_r.clear_slot(i) end) end
          end
          sec_r.set_slot(1, { value = { type = "item", name = "metallic-asteroid-chunk", quality = "normal" }, min = 1 })
        end
        link(cst.get_wire_connector(W.circuit_red, true), dec.get_wire_connector(W.combinator_output_red, true))
        link(dec.get_wire_connector(W.combinator_output_red, true), intake.get_wire_connector(W.circuit_red, true))
        link(obelt.get_wire_connector(W.circuit_red, true), cap.get_wire_connector(W.circuit_red, true))
      end
      pcall(function() intake.use_filters = true end)
      local icb = intake.get_or_create_control_behavior()
      pcall(function() icb.circuit_set_filters = true end)
      local cap_cb = cap.get_or_create_control_behavior()
      cap_cb.circuit_enable_disable = true
      cap_cb.circuit_condition = {
        first_signal = { type = "virtual", name = "signal-everything" },
        comparator = "<",
        constant = math.floor(rp.oval_max or 8),
      }
    end
  end
  if type(gates.gun_ammo_backup) == "table" and p.hub and p.hub.valid then
    local ab = gates.gun_ammo_backup
    local cst = find_owned("constant-combinator", ab.constant)
    local dec = find_owned("decider-combinator", ab.decider)
    local edec = ab.edge_decider and find_owned("decider-combinator", ab.edge_decider) or nil
    local rpole = find_owned("medium-electric-pole", ab.relay)
    if cst and dec and rpole then
      local hcb = p.hub.get_or_create_control_behavior()
      pcall(function() hcb.read_contents = true end)
      pcall(function() hcb.read_moving_from = true end)
      pcall(function() hcb.read_moving_to = true end)
      link(p.hub.get_wire_connector(W.circuit_green, true), dec.get_wire_connector(W.combinator_input_green, true))
      local dcb = dec.get_or_create_control_behavior()
      local ccb_a = cst.get_or_create_control_behavior()
      local sec_a = ccb_a.get_section(1) or ccb_a.add_section()
      if sec_a and sec_a.filters then
        for i, _ in pairs(sec_a.filters) do pcall(function() sec_a.clear_slot(i) end) end
      end
      local nodes = {
        { e = dec, w = dec.get_wire_connector(W.combinator_output_red, true) },
        { e = rpole, w = rpole.get_wire_connector(W.circuit_red, true) },
      }
      if edec then
        link(p.hub.get_wire_connector(W.circuit_green, true), edec.get_wire_connector(W.combinator_input_green, true))
        dcb.parameters = {
          conditions = {
            { first_signal = { type = "space-location", name = "solar-system-edge" }, comparator = "=", constant = 0 },
            { first_signal = { type = "item", name = "uranium-rounds-magazine" }, comparator = "=", constant = 0, compare_type = "or" },
          },
          outputs = { { signal = { type = "item", name = "firearm-magazine" }, copy_count_from_input = false } },
        }
        edec.get_or_create_control_behavior().parameters = {
          conditions = {
            { first_signal = { type = "space-location", name = "solar-system-edge" }, comparator = ">", constant = 0 },
            { first_signal = { type = "item", name = "uranium-rounds-magazine" }, comparator = ">", constant = 0, compare_type = "and" },
          },
          outputs = { { signal = { type = "item", name = "uranium-rounds-magazine" }, copy_count_from_input = false } },
        }
        nodes[#nodes + 1] = { e = edec, w = edec.get_wire_connector(W.combinator_output_red, true) }
      else
        dcb.parameters = {
          conditions = { { first_signal = { type = "item", name = "uranium-rounds-magazine" }, comparator = "=", constant = 0 } },
          outputs = { { signal = { type = "item", name = "firearm-magazine" }, copy_count_from_input = false } },
        }
        if sec_a then
          sec_a.set_slot(1, { value = { type = "item", name = "uranium-rounds-magazine", quality = "normal" }, min = 1 })
        end
        nodes[#nodes + 1] = { e = cst, w = cst.get_wire_connector(W.circuit_red, true) }
      end
      for _, ipos in ipairs(ab.inserters or {}) do
        local ins = find_inserter(ipos)
        if ins then
          pcall(function() ins.use_filters = true end)
          local icb = ins.get_or_create_control_behavior()
          pcall(function() icb.circuit_set_filters = true end)
          nodes[#nodes + 1] = { e = ins, w = ins.get_wire_connector(W.circuit_red, true) }
        end
      end
      for i = 1, #nodes do
        for j = i + 1, #nodes do
          if sqdist(nodes[i].e, nodes[j].e) <= 78 then
            link(nodes[i].w, nodes[j].w)
          end
        end
      end
    end
  end
  if gates.power_sensor and #fuel_poles > 0 then
    local acc = find_owned("accumulator", gates.power_sensor)
    if acc then
      local acb = acc.get_or_create_control_behavior()
      acb.read_charge = true
      local p_min = math.floor(gates.crusher_min_charge_pct or 45)
      local green_poles = {}
      for _, fp in ipairs(fuel_poles) do green_poles[#green_poles + 1] = fp end
      local ftap = nearest_entity(fuel_poles, acc)
      if ftap and sqdist(ftap, acc) <= 80 then
        link(acc.get_wire_connector(W.circuit_green, true), ftap.get_wire_connector(W.circuit_green, true))
      end
      if type(gates.repro) == "table" then
        local rp = gates.repro
        local r2 = rp.oxide_repro_2_relay and find_owned("medium-electric-pole", rp.oxide_repro_2_relay) or nil
        if r2 then
          if sqdist(acc, r2) <= 80 then
            link(acc.get_wire_connector(W.circuit_green, true), r2.get_wire_connector(W.circuit_green, true))
          end
          green_poles[#green_poles + 1] = r2
        end
        for _, rpos in ipairs(rp.relays or {}) do
          local rpl = find_owned("medium-electric-pole", rpos)
          if rpl then green_poles[#green_poles + 1] = rpl end
        end
      end
      -- Extend green power-gate mesh across unused green-wire poles so wing crushers stay gated during Nauvis cold start.
      local gseen = {}
      for _, gp in ipairs(green_poles) do
        if gp.unit_number then gseen[gp.unit_number] = true end
      end
      local all_poles = surface.find_entities_filtered { name = "medium-electric-pole", force = force }
      local changed = true
      while changed do
        changed = false
        for _, cand in ipairs(all_poles) do
          if cand.valid and cand.unit_number and not gseen[cand.unit_number] then
            local gc = cand.get_wire_connector(W.circuit_green, true)
            local ok_gc, gconns = pcall(function() return gc and gc.connections end)
            if gc and (not ok_gc or type(gconns) ~= "table" or #gconns == 0) then
              local tap = nearest_entity(green_poles, cand)
              if tap and sqdist(tap, cand) <= 80 then
                link(tap.get_wire_connector(W.circuit_green, true), gc)
                gseen[cand.unit_number] = true
                green_poles[#green_poles + 1] = cand
                changed = true
              end
            end
          end
        end
      end
      if gates.stern_iron_sensor_belt then
        local ib = find_owned("transport-belt", gates.stern_iron_sensor_belt)
        local itap = ib and nearest_entity(green_poles, ib)
        if ib and itap and sqdist(itap, ib) <= 80 then
          local ibcb = ib.get_or_create_control_behavior()
          ibcb.read_contents = true
          if not pcall(function() ibcb.read_contents_mode = defines.control_behavior.transport_belt_content_read_mode.entire_belt_hold end) then
            if not pcall(function() ibcb.read_contents_mode = defines.control_behavior.transport_belt.content_read_mode.entire_belt_hold end) then
              pcall(function() ibcb.read_contents_mode = defines.control_behavior.transport_belt_content_read_mode.hold end)
              pcall(function() ibcb.read_contents_mode = defines.control_behavior.transport_belt.content_read_mode.hold end)
            end
          end
          link(ib.get_wire_connector(W.circuit_green, true), itap.get_wire_connector(W.circuit_green, true))
        end
      end
      for _, cr in ipairs(surface.find_entities_filtered { name = "crusher", force = force }) do
        if cr.valid then
          local tap = nearest_entity(green_poles, cr)
          if tap and sqdist(tap, cr) <= 80 then
            link(tap.get_wire_connector(W.circuit_green, true), cr.get_wire_connector(W.circuit_green, true))
            pcall(function()
              local ccb = cr.get_or_create_control_behavior()
              ccb.circuit_enable_disable = true
              ccb.circuit_condition = {
                first_signal = { type = "virtual", name = "signal-A" },
                comparator = ">=",
                constant = p_min,
              }
            end)
          end
        end
      end
    end
  end
  return true
end

local function configure_collector_filters(p, specs)
  if type(specs) ~= "table" or #specs == 0 then return true end
  local surface, force = p.surface, p.force
  local W = defines.wire_connector_id
  local function link(a, b)
    if not a.is_connected_to(b) then a.connect_to(b, false) end
  end
  for _, spec in ipairs(specs) do
    local col = surface.find_entity("asteroid-collector", spec.collector)
    local cst = surface.find_entity("constant-combinator", spec.constant)
    if not (col and col.valid and col.force == force and cst and cst.valid and cst.force == force) then
      return false
    end
    local ccb = cst.get_or_create_control_behavior()
    local sec = ccb.get_section(1) or ccb.add_section()
    if sec then
      if sec.filters then
        for i, _ in pairs(sec.filters) do pcall(function() sec.clear_slot(i) end) end
      end
      local target = math.floor(spec.target or 1)
      local tmap = type(spec.targets) == "table" and spec.targets or nil
      for idx, chunk in ipairs(spec.chunks or {}) do
        local ct = (tmap and type(tmap[chunk]) == "number") and math.floor(tmap[chunk]) or target
        sec.set_slot(idx, { value = { type = "item", name = chunk, quality = "normal" }, min = ct })
      end
    end
    local cb = col.get_or_create_control_behavior()
    if not pcall(function() cb.set_filter = true end) then
      pcall(function() cb.circuit_set_filters = true end)
    end
    link(cst.get_wire_connector(W.circuit_red, true), col.get_wire_connector(W.circuit_red, true))
    if spec.arithmetic then
      local ari = surface.find_entity("arithmetic-combinator", spec.arithmetic)
      if not (ari and ari.valid and ari.force == force) then return false end
      local acb = ari.get_or_create_control_behavior()
      acb.parameters = {
        first_signal = { type = "virtual", name = "signal-each" },
        operation = "*",
        second_constant = -(math.floor(spec.scale or 3)),
        output_signal = { type = "virtual", name = "signal-each" },
      }
      if not pcall(function() cb.read_content = true end) then
        pcall(function() cb.read_contents = true end)
      end
      pcall(function() cb.include_hands = true end)
      link(col.get_wire_connector(W.circuit_green, true), ari.get_wire_connector(W.combinator_input_green, true))
      link(ari.get_wire_connector(W.combinator_output_red, true), col.get_wire_connector(W.circuit_red, true))
    end
  end
  return true
end

local TRANSIT_LOCATIONS = {
  "nauvis", "vulcanus", "gleba", "fulgora", "aquilo", "solar-system-edge", "shattered-planet",
}

local function configure_fusion_startup(p, startup)
  if type(startup) ~= "table" or not startup.charge_sensor or not startup.cell_inserter then return true end
  local surface, force = p.surface, p.force
  local W = defines.wire_connector_id
  local acc = surface.find_entity("accumulator", startup.charge_sensor)
  local ins = nil
  for _, e in ipairs(surface.find_entities_filtered { position = startup.cell_inserter, type = "inserter", force = force }) do
    if e.valid then ins = e; break end
  end
  if not (acc and acc.valid and acc.force == force and ins and ins.valid) then return false end
  local acb = acc.get_or_create_control_behavior()
  acb.read_charge = true
  local icb = ins.get_or_create_control_behavior()
  icb.circuit_enable_disable = true
  icb.circuit_condition = {
    first_signal = { type = "virtual", name = "signal-A" },
    comparator = ">=",
    constant = math.floor(startup.min_charge_pct or 55),
  }
  local aw = acc.get_wire_connector(W.circuit_green, true)
  local iw = ins.get_wire_connector(W.circuit_green, true)
  if not aw.is_connected_to(iw) then aw.connect_to(iw, false) end
  return true
end

local function configure_thruster_throttle(p, spec)
  local surface, force = p.surface, p.force
  local function throttle_err(reason, missing, pos, msg)
    return nil, {
      ok = false,
      reason = reason,
      missing = missing,
      position = pos,
      name = p.name,
      platform_index = p.index,
      message = msg,
    }
  end
  local pump = surface.find_entity("pump", spec.pump)
  if not (p.hub and p.hub.valid and pump and pump.valid and pump.force == force) then
    return throttle_err(
      "throttle_not_built",
      (not (p.hub and p.hub.valid)) and "hub" or "pump",
      spec.pump,
      "巡航限速所需的泵或线路尚未建成"
    )
  end
  local relay_positions = (type(spec.relays) == "table" and #spec.relays > 0) and spec.relays or { spec.relay }
  local relay_wires = {}
  local W = defines.wire_connector_id
  local circuit = W.circuit_red
  for _, pos in ipairs(relay_positions) do
    local relay = surface.find_entity("medium-electric-pole", pos)
    if not (relay and relay.valid and relay.force == force) then
      return throttle_err("throttle_not_built", "relay", pos, "巡航限速所需的泵或线路尚未建成")
    end
    relay_wires[#relay_wires + 1] = relay.get_wire_connector(circuit, true)
  end
  local hub_wire = p.hub.get_wire_connector(circuit, true)
  local function connect(a, b)
    if not a.is_connected_to(b) and not a.connect_to(b, false) then
      return false
    end
    return true
  end
  local prev = hub_wire
  for _, rw in ipairs(relay_wires) do
    if not connect(prev, rw) then
      return throttle_err("throttle_wire_failed", nil, nil, "巡航限速电路无法接通")
    end
    prev = rw
  end
  local signal_s = { type = "virtual", name = "signal-S" }
  local hub = p.hub.get_or_create_control_behavior()
  hub.speed_signal = signal_s
  hub.read_speed = true
  local combs = spec.combinators
  if type(combs) == "table" then
    local tr = combs.transit and surface.find_entity("decider-combinator", combs.transit) or nil
    local gate = combs.gate and surface.find_entity("decider-combinator", combs.gate) or nil
    local clk = combs.clock and surface.find_entity("decider-combinator", combs.clock) or nil
    local modc = combs.modulo and surface.find_entity("arithmetic-combinator", combs.modulo) or nil
    for _, check in ipairs({
      { ent = tr, pos = combs.transit, tag = "throttle-transit" },
      { ent = gate, pos = combs.gate, tag = "throttle-gate" },
      { ent = clk, pos = combs.clock, tag = "throttle-clock" },
      { ent = modc, pos = combs.modulo, tag = "throttle-mod" },
    }) do
      if not (check.ent and check.ent.valid and check.ent.force == force) then
        return throttle_err("throttle_not_built", check.tag, check.pos, "巡航限速所需的组合器尚未建成")
      end
    end
    -- Pure-vanilla 4-combinator dual-rate PWM thruster throttle (zero disabled_by_script):
    -- Hub outputs speed (signal-S) plus moving_from=1 / moving_to=2 space-location signals.
    hub.read_moving_from = true
    hub.read_moving_to = true
    local low_items = combs.low_ammo_items
    if (type(low_items) ~= "table" or #low_items == 0) and combs.low_ammo_item then
      low_items = { { item = combs.low_ammo_item, min = combs.low_ammo_min or 300 } }
    end
    if type(low_items) == "table" and #low_items > 0 then
      pcall(function() hub.read_contents = true end)
    end
    local tconds = {}
    for _, loc in ipairs(TRANSIT_LOCATIONS) do
      if not prototypes.space_location or prototypes.space_location[loc] then
        tconds[#tconds + 1] = {
          first_signal = { type = "space-location", name = loc },
          comparator = "=",
          constant = 2,
          compare_type = (#tconds > 0) and "or" or nil,
        }
      end
    end
    tr.get_or_create_control_behavior().parameters = {
      conditions = tconds,
      outputs = { {
        signal = { type = "virtual", name = "signal-M" },
        copy_count_from_input = false,
      } },
    }
    local limit = math.max(1, math.floor(spec.limit_km_s or 12))
    local cruise_p = math.max(12, math.floor(combs.cruise_period or math.min(90, math.floor(900 / limit))))
    local dock_p = math.max(cruise_p, math.floor(combs.dock_period or 300))
    clk.get_or_create_control_behavior().parameters = {
      conditions = { {
        first_signal = { type = "virtual", name = "signal-T" },
        comparator = "<",
        constant = dock_p - 1,
      } },
      outputs = {
        { signal = { type = "virtual", name = "signal-T" }, copy_count_from_input = true },
        { signal = { type = "virtual", name = "signal-T" }, copy_count_from_input = false },
      },
    }
    modc.get_or_create_control_behavior().parameters = {
      first_signal = { type = "virtual", name = "signal-T" },
      operation = "%",
      second_constant = cruise_p,
      output_signal = { type = "virtual", name = "signal-C" },
    }
    local gconds
    if type(low_items) == "table" and #low_items > 0 then
      local low_spd = math.max(1, math.min(limit, math.floor(combs.low_ammo_speed or 5)))
      gconds = {
        { first_signal = { type = "virtual", name = "signal-M" }, comparator = ">", constant = 0 },
        { first_signal = signal_s, comparator = "<", constant = limit, compare_type = "and" },
        { first_signal = { type = "virtual", name = "signal-C" }, comparator = "<", constant = 1, compare_type = "and" },
      }
      for _, li in ipairs(low_items) do
        if type(li) == "table" and li.item then
          gconds[#gconds + 1] = {
            first_signal = { type = "item", name = li.item },
            comparator = ">=",
            constant = math.max(1, math.floor(li.min or 300)),
            compare_type = "and",
          }
        end
      end
      gconds[#gconds + 1] = { first_signal = { type = "virtual", name = "signal-M" }, comparator = ">", constant = 0, compare_type = "or" }
      gconds[#gconds + 1] = { first_signal = signal_s, comparator = "<", constant = low_spd, compare_type = "and" }
      gconds[#gconds + 1] = { first_signal = { type = "virtual", name = "signal-C" }, comparator = "<", constant = 1, compare_type = "and" }
      gconds[#gconds + 1] = { first_signal = { type = "virtual", name = "signal-M" }, comparator = "=", constant = 0, compare_type = "or" }
      gconds[#gconds + 1] = { first_signal = signal_s, comparator = "<", constant = limit, compare_type = "and" }
      gconds[#gconds + 1] = { first_signal = { type = "virtual", name = "signal-T" }, comparator = "<", constant = 1, compare_type = "and" }
    else
      gconds = {
        { first_signal = { type = "virtual", name = "signal-M" }, comparator = ">", constant = 0 },
        { first_signal = signal_s, comparator = "<", constant = limit, compare_type = "and" },
        { first_signal = { type = "virtual", name = "signal-C" }, comparator = "<", constant = 1, compare_type = "and" },
        { first_signal = { type = "virtual", name = "signal-M" }, comparator = "=", constant = 0, compare_type = "or" },
        { first_signal = signal_s, comparator = "<", constant = limit, compare_type = "and" },
        { first_signal = { type = "virtual", name = "signal-T" }, comparator = "<", constant = 1, compare_type = "and" },
      }
    end
    gate.get_or_create_control_behavior().parameters = {
      conditions = gconds,
      outputs = { {
        signal = { type = "virtual", name = "signal-P" },
        copy_count_from_input = false,
      } },
    }
    local edges = {
      { prev, tr.get_wire_connector(W.combinator_input_red, true) },
      { tr.get_wire_connector(W.combinator_input_red, true), gate.get_wire_connector(W.combinator_input_red, true) },
      { tr.get_wire_connector(W.combinator_output_green, true), gate.get_wire_connector(W.combinator_input_green, true) },
      { clk.get_wire_connector(W.combinator_output_green, true), clk.get_wire_connector(W.combinator_input_green, true) },
      { clk.get_wire_connector(W.combinator_output_green, true), modc.get_wire_connector(W.combinator_input_green, true) },
      { clk.get_wire_connector(W.combinator_output_green, true), gate.get_wire_connector(W.combinator_input_green, true) },
      { modc.get_wire_connector(W.combinator_output_green, true), gate.get_wire_connector(W.combinator_input_green, true) },
      { gate.get_wire_connector(W.combinator_output_red, true), pump.get_wire_connector(W.circuit_red, true) },
    }
    for _, edge in ipairs(edges) do
      if not connect(edge[1], edge[2]) then
        return throttle_err("throttle_wire_failed", nil, nil, "巡航限速电路无法接通")
      end
    end
    local control = pump.get_or_create_control_behavior()
    control.circuit_enable_disable = true
    control.circuit_condition = {
      first_signal = { type = "virtual", name = "signal-P" },
      comparator = ">",
      constant = 0,
    }
    return spec.limit_km_s, nil
  end
  local pump_wire = pump.get_wire_connector(circuit, true)
  if not connect(prev, pump_wire) then
    return throttle_err("throttle_wire_failed", nil, nil, "巡航限速电路无法接通")
  end
  local control = pump.get_or_create_control_behavior()
  control.circuit_condition = { first_signal = signal_s, comparator = "<", constant = spec.limit_km_s }
  control.circuit_enable_disable = true
  return spec.limit_km_s, nil
end

--- Cold start uses pure-vanilla accumulator charge gating on the fusion-power-cell inserter
--- and circuit-locked throttle pump (zero disabled_by_script). The caller polls while in port.
local function prepare_fusion_departure(p, startup, throttle)
  local s, force = p.surface, p.force
  local function owned(name, position)
    local entity = s.find_entity(name, position)
    if entity and entity.valid and entity.force == force then return entity end
  end
  local reactor = owned("fusion-reactor", startup.reactor)
  if not reactor then return { ready = false, reason = "fusion_reactor_missing" } end
  local pump = throttle and owned("pump", throttle.pump)
  if not pump then return { ready = false, reason = "thruster_pump_missing" } end
  local eg = s.count_entities_filtered { name = "entity-ghost", force = force }
  local tg = s.count_entities_filtered { name = "tile-ghost", force = force }
  if eg > 0 or tg > 0 then
    return { ready = false, reason = "awaiting_hull_repairs", entity_ghosts = eg, tile_ghosts = tg }
  end
  configure_fusion_startup(p, startup)
  -- Keep the throttle pump held closed via pure-vanilla circuit signal-P > 0 until departure.
  if throttle and type(throttle.combinators) == "table" then
    local pcb = pump.get_or_create_control_behavior()
    pcb.circuit_enable_disable = true
    pcb.circuit_condition = {
      first_signal = { type = "virtual", name = "signal-P" },
      comparator = ">",
      constant = 0,
    }
    local gate = throttle.combinators.gate and owned("decider-combinator", throttle.combinators.gate) or nil
    if gate then
      local W = defines.wire_connector_id
      local gw = gate.get_wire_connector(W.combinator_output_red, true)
      local pw = pump.get_wire_connector(W.circuit_red, true)
      if not gw.is_connected_to(pw) then gw.connect_to(pw, false) end
    end
  end
  local charge = 0
  for _, pos in ipairs(startup.accumulators) do
    local accumulator = owned("accumulator", pos)
    if accumulator and accumulator.electric_network_id == reactor.electric_network_id then
      charge = charge + accumulator.energy
    end
  end
  local power_ready = false
  for _, generator in ipairs(s.find_entities_filtered{name = "fusion-generator", force = force}) do
    if generator.electric_network_id == reactor.electric_network_id
      and generator.status == defines.entity_status.working then
      power_ready = true
      break
    end
  end
  local state = { ready = false, charge_j = charge,
    coolant = reactor.get_fluid_count("fluoroketone-cold") }
  if not power_ready then
    if charge < 90000000 then
      state.reason = "charging_accumulators"
      return state
    end
    if state.coolant < 5 then
      state.reason = "awaiting_coolant"
      return state
    end
    state.reason = "awaiting_fusion_output"
    return state
  end
  local fluids = {}
  for _, pos in ipairs(startup.fuel_tanks) do
    local tank = owned("storage-tank", pos)
    if tank then
      for name, count in pairs(tank.get_fluid_contents()) do
        fluids[name] = (fluids[name] or 0) + count
      end
    end
  end
  state.fuel = fluids["thruster-fuel"] or 0
  state.oxidizer = fluids["thruster-oxidizer"] or 0
  local inv = p.hub and p.hub.valid and p.hub.get_inventory(defines.inventory.hub_main) or nil
  local rockets = inv and inv.get_item_count("rocket") or 0
  local railgun = inv and inv.get_item_count("railgun-ammo") or 0
  local uranium = inv and inv.get_item_count("uranium-rounds-magazine") or 0
  local firearm = inv and inv.get_item_count("firearm-magazine") or 0
  local repairs = inv and inv.get_item_count("repair-pack") or 0
  state.rockets = rockets
  state.railgun = railgun
  state.uranium = uranium
  state.firearm = firearm
  state.repairs = repairs
  local prop_ok = math.min(state.fuel, state.oxidizer) >= 24500
  local rockets_ok = rockets >= 1100
  local railgun_ok = railgun >= 910
  local uranium_ok = uranium >= 800
  local firearm_ok = firearm >= 600
  local repairs_ok = repairs >= 800
  state.ready = prop_ok and rockets_ok and railgun_ok and uranium_ok and firearm_ok and repairs_ok
  if not prop_ok then
    state.reason = "awaiting_propellant"
  elseif not rockets_ok then
    state.reason = "awaiting_rockets"
  elseif not railgun_ok then
    state.reason = "awaiting_railgun_ammo"
  elseif not uranium_ok then
    state.reason = "awaiting_uranium_ammo"
  elseif not firearm_ok then
    state.reason = "awaiting_firearm_ammo"
  elseif not repairs_ok then
    state.reason = "awaiting_repair_packs"
  end
  return state
end

local PROPELLANT_RECIPES = {
  ["thruster-fuel"] = "thruster-fuel",
  ["advanced-thruster-fuel"] = "thruster-fuel",
  ["thruster-oxidizer"] = "thruster-oxidizer",
  ["advanced-thruster-oxidizer"] = "thruster-oxidizer",
}
local PROPELLANT_WAIT_MAX_TICKS = 36000

--- Read-only departure check for throttled hulls without a fusion cold start: stay paused in port
--- until both propellant lines have backed up to their chemical plants, so a fresh hull does not
--- leave on an empty fuel line and drift back to orbit again and again. Gives up after 10 minutes.
local function propellant_departure_state(p, owner)
  if not p.space_location then return { ready = true, reason = "in_transit" } end
  local seen = { ["thruster-fuel"] = 0, ["thruster-oxidizer"] = 0 }
  local backed = { ["thruster-fuel"] = false, ["thruster-oxidizer"] = false }
  for _, e in ipairs(p.surface.find_entities_filtered { type = "assembling-machine", force = p.force }) do
    local ok, recipe = pcall(function() return e.get_recipe() end)
    local fluid = ok and recipe and PROPELLANT_RECIPES[recipe.name]
    if fluid then
      seen[fluid] = seen[fluid] + 1
      if e.status == defines.entity_status.full_output or e.get_fluid_count(fluid) >= 90 then
        backed[fluid] = true
      end
    end
  end
  local state = {
    ready = false,
    fuel_backed = backed["thruster-fuel"],
    oxidizer_backed = backed["thruster-oxidizer"],
  }
  if seen["thruster-fuel"] == 0 or seen["thruster-oxidizer"] == 0 then
    state.ready, state.reason = true, "no_propellant_plants"
  elseif state.fuel_backed and state.oxidizer_backed then
    state.ready = true
  else
    owner.propellant_wait_tick = owner.propellant_wait_tick or game.tick
    state.waited_ticks = game.tick - owner.propellant_wait_tick
    if state.waited_ticks >= PROPELLANT_WAIT_MAX_TICKS then
      state.ready, state.reason = true, "propellant_wait_timeout"
    else
      state.reason = "awaiting_propellant"
    end
  end
  if state.ready then owner.propellant_wait_tick = nil end
  return state
end

local function home_surface_has_supply(force, planet, item, _min_pack)
  local surf = game.get_surface(planet)
  if not (surf and surf.valid) then return false end
  local silos = surf.find_entities_filtered { type = "rocket-silo", force = force }
  if #silos == 0 then return false end
  local nets = force.logistic_networks and force.logistic_networks[surf.name]
  if nets then
    for _, net in pairs(nets) do
      if net.valid and net.get_item_count(item) >= 1 then
        return true
      end
    end
  end
  for _, silo in ipairs(silos) do
    local ok_i, inv = pcall(function() return silo.get_inventory(defines.inventory.rocket_silo_rocket) end)
    if ok_i and inv and inv.get_item_count(item) > 0 then
      return true
    end
  end
  for _, machine in ipairs(surf.find_entities_filtered { type = "assembling-machine", force = force }) do
    local ok_r, recipe = pcall(function() return machine.get_recipe() end)
    if ok_r and recipe and recipe.products then
      for _, prod in ipairs(recipe.products) do
        if prod.type == "item" and prod.name == item then
          return true
        end
      end
    end
  end
  return false
end

local function hub_store_min_need(_force, _item, target)
  return math.max(1, math.floor(target * 0.8))
end

--- Read-only departure gate for hull repairs and hub stores: while parked above the launch planet,
--- never depart with unrepaired entity/tile ghosts, and wait until available ground ammo/fuel/repair
--- reserves reach the hub so armed hulls never depart damaged or empty.
local function hub_stores_departure_state(p, owner)
  if not p.space_location then
    return { ready = true, reason = "in_transit" }
  end
  local home = owner.stores_planet or "nauvis"
  if p.space_location.name ~= home then
    return { ready = true, reason = "away_from_home" }
  end
  if not (p.hub and p.hub.valid) then
    return { ready = false, reason = "hub_missing" }
  end
  local has_stores = type(owner.hub_stores) == "table" and next(owner.hub_stores) ~= nil
  if has_stores then
    configure_hub_stores(p, home, owner.hub_stores)
  end
  local eg = p.surface.count_entities_filtered { name = "entity-ghost", force = p.force }
  local tg = p.surface.count_entities_filtered { name = "tile-ghost", force = p.force }
  if eg > 0 or tg > 0 then
    if not owner.stores_wait_tick or not owner.stores_wait_last_poll or (game.tick - owner.stores_wait_last_poll) > 36000 then
      owner.stores_wait_tick = game.tick
    end
    owner.stores_wait_last_poll = game.tick
    local waited = game.tick - owner.stores_wait_tick
    if waited >= STORES_WAIT_MAX_TICKS then
      owner.stores_wait_tick = nil
      owner.stores_wait_last_poll = nil
      return { ready = true, reason = "stores_wait_timeout", entity_ghosts = eg, tile_ghosts = tg }
    end
    return { ready = false, reason = "awaiting_hull_repairs", entity_ghosts = eg, tile_ghosts = tg, waited_ticks = waited }
  end
  if not has_stores then
    owner.stores_wait_tick = nil
    owner.stores_wait_last_poll = nil
    return { ready = true }
  end
  local hub_inv = p.hub.get_inventory(defines.inventory.hub_main)
  local missing = {}
  local total_missing = 0
  for _, item in ipairs(util.sorted_keys(owner.hub_stores)) do
    local target = math.floor(tonumber(owner.hub_stores[item]) or 0)
    local iproto = prototypes.item[item]
    if target > 0 and iproto then
      local need = hub_store_min_need(p.force, item, target)
      local have = hub_inv and hub_inv.get_item_count(item) or 0
      if have < need then
        local w = iproto.weight or 0
        local cap = w > 0 and math.max(1, math.floor(STORES_ROCKET_CAPACITY_GRAMS / w)) or target
        local min_pack = math.min(target, cap)
        if home_surface_has_supply(p.force, home, item, min_pack) then
          missing[item] = { have = have, need = need, target = target }
          total_missing = total_missing + (need - have)
        end
      end
    end
  end
  if next(missing) == nil then
    owner.stores_wait_tick = nil
    owner.stores_wait_last_poll = nil
    owner.stores_wait_missing = nil
    owner.stores_wait_rockets = nil
    return { ready = true }
  end
  local launched = p.force and p.force.rockets_launched or 0
  local progressed = (owner.stores_wait_missing ~= nil and total_missing < owner.stores_wait_missing)
    or (owner.stores_wait_rockets ~= nil and launched > owner.stores_wait_rockets)
  if progressed or not owner.stores_wait_tick or not owner.stores_wait_last_poll or (game.tick - owner.stores_wait_last_poll) > 36000 then
    owner.stores_wait_tick = game.tick
  end
  owner.stores_wait_missing = total_missing
  owner.stores_wait_rockets = launched
  owner.stores_wait_last_poll = game.tick
  local waited = game.tick - owner.stores_wait_tick
  if waited >= STORES_WAIT_MAX_TICKS then
    owner.stores_wait_tick = nil
    owner.stores_wait_last_poll = nil
    owner.stores_wait_missing = nil
    owner.stores_wait_rockets = nil
    return { ready = true, reason = "stores_wait_timeout", missing = missing }
  end
  return { ready = false, reason = "awaiting_hub_stores", missing = missing, waited_ticks = waited }
end

--- Append pure-vanilla hub-store refill wait conditions onto the home-planet stop of a
--- multi-stop route schedule so returning freighters restock ammo/fuel before their next leg.
local function inject_home_stores_wait_conditions(p, owner, recs)
  if type(recs) ~= "table" or #recs < 2 then return recs end
  if type(owner) ~= "table" or type(owner.hub_stores) ~= "table" or next(owner.hub_stores) == nil then
    return recs
  end
  if owner.fusion_startup then return recs end
  local home = owner.stores_planet or "nauvis"
  local store_conds = {}
  local ammo_floors = {}
  for _, item in ipairs(util.sorted_keys(owner.hub_stores)) do
    local target = math.floor(tonumber(owner.hub_stores[item]) or 0)
    local iproto = prototypes.item[item]
    if target > 0 and iproto then
      local need = hub_store_min_need(p.force, item, target)
      local w = iproto.weight or 0
      local cap = w > 0 and math.max(1, math.floor(STORES_ROCKET_CAPACITY_GRAMS / w)) or target
      local min_pack = math.min(target, cap)
      if home_surface_has_supply(p.force, home, item, min_pack) then
        store_conds[#store_conds + 1] = {
          type = "item_count",
          compare_type = "and",
          condition = {
            first_signal = { type = "item", name = item },
            comparator = ">=",
            constant = need,
          },
        }
        if (item == "firearm-magazine" or item == "piercing-rounds-magazine" or item == "rocket") and need > 1 then
          ammo_floors[#ammo_floors + 1] = {
            item = item,
            floor = math.min(math.max(100, math.floor(target * 0.45)), need - 1),
          }
        end
      end
    end
  end
  if #store_conds == 0 then return recs end
  local has_home_stop = false
  for _, rec in ipairs(recs) do
    if type(rec) == "table" and rec.station == home and type(rec.wait_conditions) == "table" and #rec.wait_conditions > 0 then
      has_home_stop = true
      break
    end
  end
  local out = {}
  for idx, rec in ipairs(recs) do
    if type(rec) == "table" and rec.station == home and type(rec.wait_conditions) == "table" and #rec.wait_conditions > 0 then
      local cloned = {}
      for k, v in pairs(rec) do cloned[k] = v end
      local merged = {}
      local function append_stores()
        for _, sc in ipairs(store_conds) do
          merged[#merged + 1] = {
            type = sc.type,
            compare_type = "and",
            condition = sc.condition,
          }
        end
      end
      for cidx, cond in ipairs(rec.wait_conditions) do
        if cidx > 1 and cond.compare_type == "or" then
          append_stores()
        end
        merged[#merged + 1] = cond
      end
      append_stores()
      merged[#merged + 1] = {
        type = "time",
        compare_type = "or",
        ticks = STORES_WAIT_MAX_TICKS,
      }
      cloned.wait_conditions = merged
      out[idx] = cloned
    elseif has_home_stop and #ammo_floors > 0 and type(rec) == "table" and rec.station ~= home
        and type(rec.wait_conditions) == "table" and #rec.wait_conditions > 0 then
      -- Remote planet orbits spawn continuous asteroids; return home to restock ammo
      -- before exhausting turret magazines or rockets if remote cargo loading stalls.
      local cloned = {}
      for k, v in pairs(rec) do cloned[k] = v end
      local merged = {}
      local has_low_ammo = {}
      for _, cond in ipairs(rec.wait_conditions) do
        merged[#merged + 1] = cond
        if type(cond) == "table" and cond.type == "item_count" and type(cond.condition) == "table"
            and type(cond.condition.first_signal) == "table"
            and type(cond.condition.first_signal.name) == "string"
            and (cond.condition.comparator == "<" or cond.condition.comparator == "<=") then
          has_low_ammo[cond.condition.first_signal.name] = true
        end
      end
      for _, af in ipairs(ammo_floors) do
        if not has_low_ammo[af.item] then
          merged[#merged + 1] = {
            type = "item_count",
            compare_type = "or",
            condition = {
              first_signal = { type = "item", name = af.item },
              comparator = "<",
              constant = af.floor,
            },
          }
        end
      end
      cloned.wait_conditions = merged
      out[idx] = cloned
    else
      out[idx] = rec
    end
  end
  return out
end

local SOURCE_ROCKET_WAIT_MAX_TICKS = 180000

local function apply_schedule_records(p, recs)
  local ok_g, sch = pcall(function() return p.get_schedule() end)
  if ok_g and sch and sch.valid then
    if pcall(function() sch.set_records(recs) end) then
      return true
    elseif pcall(function()
      sch.clear_records()
      for _, r in ipairs(recs) do sch.add_record(r) end
    end) then
      return true
    end
  end
  if pcall(function() p.schedule = { current = 1, records = recs } end) then
    return true
  end
  return false
end

local function is_single_station_schedule(p, station)
  local ok_g, sch = pcall(function() return p.get_schedule() end)
  if ok_g and sch and sch.valid then
    local ok_r, recs = pcall(function() return sch.get_records() end)
    if ok_r and type(recs) == "table" and #recs == 1 and recs[1] and recs[1].station == station then
      return true
    end
  end
  return false
end

local function source_rocket_departure_state(p, owner, recs)
  if type(recs) ~= "table" or #recs < 2 then return { ready = true } end
  local first = recs[1]
  local second = recs[2]
  local src = type(first) == "table" and first.station or nil
  local dst = type(second) == "table" and second.station or nil
  if not src or src == "nauvis" then
    return { ready = true }
  end
  local safe_home = (owner and owner.stores_planet) or dst or "nauvis"
  if safe_home == src then
    return { ready = true }
  end
  local need_items = {}
  if type(first.wait_conditions) == "table" then
    for _, cond in ipairs(first.wait_conditions) do
      if type(cond) == "table" and cond.type == "item_count" and cond.compare_type ~= "or"
          and type(cond.condition) == "table" and cond.condition.comparator == ">="
          and type(cond.condition.first_signal) == "table" and cond.condition.first_signal.name then
        local item = cond.condition.first_signal.name
        local need = math.floor(tonumber(cond.condition.constant) or 0)
        if need > 0 then
          need_items[item] = math.max(need_items[item] or 0, need)
        end
      end
    end
  end
  if next(need_items) == nil then
    owner.source_ready_wait_tick = nil
    return { ready = true }
  end
  if p.hub and p.hub.valid then
    local hub_inv = p.hub.get_inventory(defines.inventory.hub_main)
    local hub_loaded = true
    for item, need in pairs(need_items) do
      if not hub_inv or (hub_inv.get_item_count(item) or 0) < need then
        hub_loaded = false
        break
      end
    end
    if hub_loaded then
      owner.source_ready_wait_tick = nil
      return { ready = true, reason = "hub_already_loaded" }
    end
  end
  local ssurf = game.surfaces[src]
  if not ssurf then return { ready = true } end
  local silos = ssurf.find_entities_filtered { name = "rocket-silo", force = p.force }
  if #silos == 0 then return { ready = true } end
  local rocket_ready = false
  local max_parts = 0
  local silo_views = {}
  for _, si in ipairs(silos) do
    if si.valid then
      local parts = si.rocket_parts or 0
      if parts > max_parts then max_parts = parts end
      local st = si.status
      local rs_ok, rs = pcall(function() return si.rocket_silo_status end)
      local ready_status = (defines.entity_status and st == defines.entity_status.waiting_for_space_in_destination)
        or (rs_ok and defines.rocket_silo_status and (rs == defines.rocket_silo_status.rocket_ready or rs == defines.rocket_silo_status.launch_starting))
      if parts >= 45 or ready_status then
        rocket_ready = true
      end
      local net = ssurf.find_logistic_network_by_position(si.position, p.force)
      local inv_ok, rinv = pcall(function() return si.get_inventory(defines.inventory.rocket_silo_rocket) end)
      silo_views[#silo_views + 1] = {
        net = (net and net.valid) and net or nil,
        inv = (inv_ok and rinv and rinv.valid) and rinv or nil,
      }
    end
  end
  local cargo_ready = true
  local missing_cargo = {}
  for item, need in pairs(need_items) do
    local have = 0
    for _, sv in ipairs(silo_views) do
      local c = 0
      if sv.net then c = c + (sv.net.get_item_count(item) or 0) end
      if sv.inv then c = c + (sv.inv.get_item_count(item) or 0) end
      if c > have then have = c end
    end
    if have < need then
      cargo_ready = false
      missing_cargo[item] = { have = have, need = need }
    end
  end
  if rocket_ready and cargo_ready then
    owner.source_ready_wait_tick = nil
    return { ready = true }
  end
  owner.source_ready_wait_tick = owner.source_ready_wait_tick or game.tick
  local waited = game.tick - owner.source_ready_wait_tick
  if waited >= SOURCE_ROCKET_WAIT_MAX_TICKS then
    owner.source_ready_wait_tick = nil
    return { ready = true, reason = "source_rocket_wait_timeout" }
  end
  local cur = p.space_location and p.space_location.name or nil
  if cur == safe_home then
    pcall(function() p.paused = true end)
    if owner.hub_stores then
      configure_hub_stores(p, safe_home, owner.hub_stores)
    end
    return {
      ready = false,
      reason = "awaiting_source_rocket",
      surface = src,
      location = cur,
      rocket_ready = rocket_ready,
      rocket_parts = max_parts,
      cargo_ready = cargo_ready,
      missing_cargo = missing_cargo,
      waited_ticks = waited,
    }
  end
  if owner.throttle then
    configure_thruster_throttle(p, owner.throttle)
  end
  if not is_single_station_schedule(p, safe_home) then
    apply_schedule_records(p, { { station = safe_home } })
  end
  pcall(function() p.paused = false end)
  return {
    ready = false,
    reason = "recalling_to_safe_orbit",
    surface = src,
    location = cur or "in_transit",
    recall = safe_home,
    rocket_ready = rocket_ready,
    rocket_parts = max_parts,
    cargo_ready = cargo_ready,
    missing_cargo = missing_cargo,
    waited_ticks = waited,
  }
end

--- 设置太空平台星际航线时刻表（2.1 LuaSchedule set_records / add_record / schedule 全兼容）与暂停/启航状态。
--- args: { name, records = { { station = "vulcanus", wait_conditions = {...} }, ... }, paused = false }
function P.set_schedule(a)
  local p = find(a.name)
  if not p then error("没有平台 " .. tostring(a.name)) end
  local owner = owner_table(p.force)[a.name]
  if owner and owner.index == p.index
      and type(a.hub_stores) == "table" and next(a.hub_stores) ~= nil
      and (a.layout == nil or owner.layout == nil or owner.layout == a.layout) then
    local stores_changed = type(owner.hub_stores) ~= "table"
    if not stores_changed then
      for k, v in pairs(a.hub_stores) do
        if owner.hub_stores[k] ~= v then stores_changed = true break end
      end
      if not stores_changed then
        for k, v in pairs(owner.hub_stores) do
          if a.hub_stores[k] ~= v then stores_changed = true break end
        end
      end
    end
    owner.hub_stores = a.hub_stores
    owner.stores_planet = owner.stores_planet or owner.planet or "nauvis"
    if stores_changed then
      owner.stores_wait_tick = nil
      owner.stores_wait_missing = nil
      owner.stores_wait_rockets = nil
    end
    if not owner.fusion_startup then
      configure_hub_stores(p, owner.stores_planet, owner.hub_stores)
    end
  end
  if owner and owner.index == p.index
      and type(a.throttle) == "table" and type(owner.throttle) == "table"
      and (a.layout == nil or owner.layout == nil or owner.layout == a.layout) then
    if type(a.throttle.limit_km_s) == "number" and a.throttle.limit_km_s >= 1 then
      owner.throttle.limit_km_s = a.throttle.limit_km_s
    end
    if type(a.throttle.combinators) == "table" and type(owner.throttle.combinators) == "table" then
      if type(a.throttle.combinators.cruise_period) == "number" and a.throttle.combinators.cruise_period >= 12 then
        owner.throttle.combinators.cruise_period = a.throttle.combinators.cruise_period
      end
      if type(a.throttle.combinators.dock_period) == "number" and a.throttle.combinators.dock_period >= 12 then
        owner.throttle.combinators.dock_period = a.throttle.combinators.dock_period
      end
    end
    if not (owner.fusion_startup and not owner.fusion_startup.departed) then
      configure_thruster_throttle(p, owner.throttle)
    end
  end
  local recs = (type(a.records) == "table" and a.records) or (type(a.schedule) == "table" and a.schedule) or nil
  local speed_limit
  local departure
  if a.paused == false and owner and owner.index == p.index then
    if owner.collector_filters then
      configure_collector_filters(p, owner.collector_filters)
    end
    if owner.propellant_gates then
      configure_propellant_gates(p, owner.propellant_gates)
    end
    if owner.fusion_startup and not owner.fusion_startup.departed then
      if owner.hub_stores then
        configure_hub_stores(p, owner.stores_planet or "nauvis", owner.hub_stores)
      end
      departure = prepare_fusion_departure(p, owner.fusion_startup, owner.throttle)
      if not departure.ready then
        return { ok = true, stage = "prepare_departure", platform_index = p.index, departure = departure }
      end
    elseif owner.throttle and not owner.fusion_startup then
      local home_only = type(recs) == "table" and #recs == 1 and type(recs[1]) == "table"
        and recs[1].station == (owner.stores_planet or "nauvis")
      if not home_only then
        local src_dep = source_rocket_departure_state(p, owner, recs)
        if not src_dep.ready then
          return { ok = true, stage = "prepare_departure", platform_index = p.index, departure = src_dep }
        end
        local stores = hub_stores_departure_state(p, owner)
        if not stores.ready then
          pcall(function() p.paused = true end)
          return { ok = true, stage = "prepare_departure", platform_index = p.index, departure = stores }
        end
        local prop = propellant_departure_state(p, owner)
        if not prop.ready then
          if p.space_location and p.space_location.name == (owner.stores_planet or "nauvis") then
            pcall(function() p.paused = true end)
          end
          return { ok = true, stage = "prepare_departure", platform_index = p.index, departure = prop }
        end
      end
    end
    if owner.throttle then
      local throttle_err
      speed_limit, throttle_err = configure_thruster_throttle(p, owner.throttle)
      if throttle_err then return throttle_err end
    end
  end
  if recs and #recs >= 2 and owner and owner.index == p.index and owner.hub_stores then
    recs = inject_home_stores_wait_conditions(p, owner, recs)
  end
  if recs and #recs > 0 then
    local normalized = {}
    for i, r in ipairs(recs) do
      if type(r) == "table" then
        local copy = {}
        for _, k in ipairs(util.sorted_keys(r)) do
          copy[k] = r[k]
        end
        -- Factorio 2.1 treats omitted wait_conditions on a multi-stop schedule stop as 0-tick pass-through;
        -- hold at any multi-stop terminal destination (e.g. aquilo, solar-system-edge) via a vanilla time condition.
        if #recs > 1 and i == #recs and copy.wait_conditions == nil then
          copy.wait_conditions = { { type = "time", compare_type = "and", ticks = 36000 } }
        end
        normalized[#normalized + 1] = copy
      end
    end
    recs = normalized
  end
  local set_ok = false
  if recs and #recs > 0 then
    set_ok = apply_schedule_records(p, recs)
    if not set_ok then
      error("设置平台航线失败（2.1 LuaSpacePlatform 时刻表接口拒绝该记录）")
    end
  end
  if a.paused ~= nil then
    pcall(function() p.paused = a.paused and true or false end)
  end
  if set_ok and owner and owner.index == p.index then
    owner.visited_locations = {}
  end
  local paused = nil
  pcall(function() paused = p.paused end)
  if departure and departure.ready and paused == false and owner and owner.fusion_startup then
    owner.fusion_startup.departed = true
  end
  local n_set = set_ok and #(recs or {}) or 0
  return {
    ok = true,
    name = p.name,
    state = state_name(p),
    location = p.space_location and p.space_location.name or nil,
    paused = paused,
    records_set = n_set,
    stops = n_set,
    speed_limit_km_s = speed_limit,
    departure = departure,
  }
end

local function is_stranded_remote(
  hub_valid,
  sched_del,
  loc,
  in_transit,
  home_name,
  paused,
  entity_ghosts,
  thrusters,
  collectors,
  thruster_fuel,
  thruster_oxidizer
)
  return hub_valid
    and sched_del == 0
    and loc ~= nil
    and not in_transit
    and loc ~= home_name
    and not paused
    and entity_ghosts > 0
    and (thrusters == 0 or (collectors == 0 and (thruster_fuel < 10 or thruster_oxidizer < 10)))
end

local function inspect_stranded_vitals(p, home)
  local home_name = (type(home) == "string" and home ~= "") and home or "nauvis"
  local loc = p.space_location and p.space_location.name or nil
  local in_transit = p.space_connection ~= nil
  local paused = false
  pcall(function() paused = p.paused == true end)
  local sched_del = 0
  pcall(function() sched_del = p.scheduled_for_deletion or 0 end)
  local hub_valid = (p.hub ~= nil and p.hub.valid) or false
  local entity_ghosts, collectors, thrusters = 0, 0, 0
  local thruster_fuel, thruster_oxidizer = 0, 0
  if hub_valid then
    local s = p.surface
    entity_ghosts = s.count_entities_filtered { name = "entity-ghost" }
    for _, e in pairs(s.find_entities_filtered { force = p.force }) do
      if e.type == "asteroid-collector" then
        collectors = collectors + 1
      elseif e.type == "thruster" or e.type == "storage-tank" then
        if e.type == "thruster" then thrusters = thrusters + 1 end
        local ok_f, vf = pcall(function() return e.get_fluid_count("thruster-fuel") end)
        if ok_f and type(vf) == "number" then thruster_fuel = thruster_fuel + vf end
        local ok_o, vo = pcall(function() return e.get_fluid_count("thruster-oxidizer") end)
        if ok_o and type(vo) == "number" then thruster_oxidizer = thruster_oxidizer + vo end
      end
    end
  end
  return {
    home = home_name,
    location = loc,
    in_transit = in_transit,
    paused = paused,
    scheduled_for_deletion = sched_del,
    entity_ghosts = entity_ghosts,
    collectors = collectors,
    thrusters = thrusters,
    thruster_fuel = thruster_fuel,
    thruster_oxidizer = thruster_oxidizer,
    stranded_remote = is_stranded_remote(
      hub_valid, sched_del, loc, in_transit, home_name, paused,
      entity_ghosts, thrusters, collectors, thruster_fuel, thruster_oxidizer
    ),
  }
end

--- 平台状态：阶段、位置、航速、航线、地基/虚影/建筑数、炮塔与弹药/推进器/受损统计、枢纽库存、收集器状态、发射井请求目标
local function platform_status(a, p)
  local force = util.force()
  local list = {}
  for _, q in pairs(force.platforms) do
    if q.valid then list[#list + 1] = q.name end
  end
  local out = { platforms = list, rockets_launched = force.rockets_launched }
  if not p then
    out.exists = false
    return out
  end
  out.exists = true
  out.index = p.index
  out.state = state_name(p)
  out.location = p.space_location and p.space_location.name or nil
  pcall(function() out.speed = util.round(p.speed or 0, 2) end)
  pcall(function() out.paused = p.paused end)
  local sched_del = 0
  pcall(function() sched_del = p.scheduled_for_deletion or 0 end)
  if sched_del > 0 then
    out.scheduled_for_deletion = sched_del
  end
  pcall(function()
    if p.space_connection then out.connection = p.space_connection.name end
    out.distance = p.distance
  end)
  pcall(function()
    local ok_g, sch = pcall(function() return p.get_schedule() end)
    if not (ok_g and sch) then ok_g, sch = pcall(function() return p.schedule end) end
    if ok_g and sch then
      local ok_r, recs = pcall(function() return sch.get_records() end)
      if not (ok_r and type(recs) == "table") then ok_r, recs = pcall(function() return sch.records end) end
      if ok_r and type(recs) == "table" then
        local stops = {}
        for _, r in pairs(recs) do
          if r.station then stops[#stops + 1] = r.station end
        end
        out.schedule = stops
      end
    end
  end)
  local home_name = (a and type(a.home) == "string" and a.home ~= "") and a.home or "nauvis"
  out.hub = (p.hub and p.hub.valid) or false
  out.stranded_remote = false
  if out.hub then
    local owner = owner_table(force)[p.name]
    out.ai_owned = (owner ~= nil and owner.index == p.index) or false
    if out.ai_owned and owner.layout then
      out.layout = owner.layout
    end
    if out.ai_owned and owner.stores_planet then
      out.stores_planet = owner.stores_planet
    end
    if out.ai_owned and type(owner.visited_locations) == "table" then
      local visited = {}
      for _, loc_name in ipairs(util.sorted_keys(owner.visited_locations)) do
        visited[#visited + 1] = loc_name
      end
      if #visited > 0 then
        out.visited_locations = visited
      end
    end
    out.request_missing = p.hub.request_missing_construction_materials == true
    local s = p.surface
    out.foundation = s.count_tiles_filtered { name = "space-platform-foundation" }
    out.tile_ghosts = s.count_entities_filtered { name = "tile-ghost" }
    out.entity_ghosts = s.count_entities_filtered { name = "entity-ghost" }
    local ents, coll = {}, {}
    local ghost_items, ghost_weights = {}, {}
    local tur = { gun = 0, rocket = 0, railgun = 0, laser = 0, tesla = 0, low_ammo = 0, damaged = 0, ammo = 0 }
    local collector_count, thrusters, damaged = 0, 0, 0
    local thruster_fuel, thruster_oxidizer = 0, 0
    local st = inv_names(defines.entity_status)
    for _, e in pairs(s.find_entities_filtered { force = p.force }) do
      if e.type ~= "entity-ghost" and e.type ~= "tile-ghost" then
        ents[e.name] = (ents[e.name] or 0) + 1
        if e.is_entity_with_health and e.health and e.max_health and e.health < e.max_health then
          damaged = damaged + 1
        end
      else
        local proto = e.type == "tile-ghost" and prototypes.tile[e.ghost_name] or prototypes.entity[e.ghost_name]
        local ip = proto and proto.items_to_place_this
        local item = (ip and ip[1] and ip[1].name) or e.ghost_name
        local cnt = (ip and ip[1] and ip[1].count) or 1
        local iproto = item and prototypes.item[item]
        if iproto then
          ghost_items[item] = (ghost_items[item] or 0) + cnt
          if not ghost_weights[item] then ghost_weights[item] = iproto.weight or 0 end
        end
      end
      if e.type == "asteroid-collector" then
        collector_count = collector_count + 1
        local k = st[e.status] or tostring(e.status)
        coll[k] = (coll[k] or 0) + 1
      elseif e.type == "thruster" or e.type == "storage-tank" then
        if e.type == "thruster" then
          thrusters = thrusters + 1
        end
        local ok_f, vf = pcall(function() return e.get_fluid_count("thruster-fuel") end)
        if ok_f and type(vf) == "number" then thruster_fuel = thruster_fuel + vf end
        local ok_o, vo = pcall(function() return e.get_fluid_count("thruster-oxidizer") end)
        if ok_o and type(vo) == "number" then thruster_oxidizer = thruster_oxidizer + vo end
      elseif e.type == "ammo-turret" or e.type == "electric-turret" then
        if e.name == "gun-turret" then tur.gun = tur.gun + 1
        elseif e.name == "rocket-turret" then tur.rocket = tur.rocket + 1
        elseif e.name == "railgun-turret" then tur.railgun = tur.railgun + 1
        elseif e.name == "tesla-turret" then tur.tesla = tur.tesla + 1
        else tur.laser = tur.laser + 1 end
        if e.type == "ammo-turret" then
          local inv = e.get_inventory(defines.inventory.turret_ammo)
          local c = inv and inv.get_item_count() or 0
          tur.ammo = tur.ammo + c
          local low_lim = e.name == "railgun-turret" and 3 or 10
          if c < low_lim then tur.low_ammo = tur.low_ammo + 1 end
        end
        if e.health and e.max_health and e.health < e.max_health then tur.damaged = tur.damaged + 1 end
      end
    end
    out.entities = ents
    if next(ghost_items) ~= nil then
      out.ghost_items = ghost_items
      out.ghost_weights = ghost_weights
    end
    out.collectors = collector_count
    out.collector_states = coll
    out.turrets = tur
    out.thrusters = thrusters
    out.thruster_fuel = util.round(thruster_fuel, 2)
    out.thruster_oxidizer = util.round(thruster_oxidizer, 2)
    out.damaged = damaged
    out.stranded_remote = is_stranded_remote(
      true,
      sched_del,
      out.location,
      out.connection ~= nil,
      home_name,
      out.paused == true,
      out.entity_ghosts,
      thrusters,
      collector_count,
      thruster_fuel,
      thruster_oxidizer
    )
    local items = {}
    for _, it in pairs(p.hub.get_inventory(defines.inventory.hub_main).get_contents()) do
      items[it.name] = (items[it.name] or 0) + it.count
    end
    out.hub_items = items
    out.weight = p.weight
    local tail_group = string.format("fai:tail:%d", p.index)
    local ok_sec, secs = pcall(function() return p.hub.get_logistic_sections() end)
    if ok_sec and secs then
      for _, sec in ipairs(secs.sections or {}) do
        if sec.group == tail_group then
          out.has_tail_section = true
          local tr = {}
          for _, f in pairs(sec.filters or {}) do
            if f.value and f.value.name then
              tr[f.value.name] = {
                min = f.min or 0,
                mdc = f.minimum_delivery_count,
                from = f.import_from and f.import_from.name or nil,
              }
            end
          end
          out.tail_requests = tr
          break
        end
      end
    end
  end
  local surf = util.surface(a.surface)
  local silos = {}
  local rocket_states = inv_names(defines.rocket_silo_status)
  local entity_states = inv_names(defines.entity_status)
  for _, pos in ipairs(a.silos or {}) do
    local e = surf.find_entities_filtered { position = { pos[1], pos[2] }, type = "rocket-silo", force = force }[1]
    if e then
      local coverage = surf.find_logistic_network_by_position(e.position, force)
      local row = {
        x = e.position.x, y = e.position.y, status = rocket_states[e.rocket_silo_status],
        machine_status = entity_states[e.status], parts = e.rocket_parts,
        logistic_coverage = coverage ~= nil,
        auto = e.use_transitional_requests,
        target = e.transitional_request_target and e.transitional_request_target.name or nil,
      }
      if e.status == defines.entity_status.item_ingredient_shortage then
        local inventory = e.get_inventory(defines.inventory.crafter_input)
        local recipe = e.get_recipe()
        if inventory and recipe then
          row.missing_ingredients = {}
          for _, ingredient in ipairs(recipe.ingredients) do
            if ingredient.type == "item" then
              local missing = ingredient.amount - inventory.get_item_count(ingredient.name)
              if missing > 0 then row.missing_ingredients[ingredient.name] = missing end
            end
          end
        end
      end
      silos[#silos + 1] = row
    end
  end
  out.silos = silos
  return out
end

function P.status(a)
  return platform_status(a, a.name and find(a.name))
end

function P.status_owned(a)
  if type(a.index) ~= "number" then error("缺少可核对的平台编号") end
  local p = owned_platform(util.force(), a.name, a.index)
  return platform_status(a, p)
end

--- 纯原版退役外星永久搁浅 AI 平台，或清理已被小行星彻底摧毁的 AI 平台残余归属登记（零免费返还、绝不接管玩家同名平台）
function P.retire_stranded(a)
  local force = util.force()
  local name = a and a.name
  if type(name) ~= "string" or not name:match("%S") then
    error("平台名不能为空")
  end
  local home = (a and type(a.home) == "string" and a.home ~= "") and a.home or "nauvis"
  local map = owner_table(force)
  local owner = map[name]
  if not owner then
    return { ok = false, reason = "not_registered", retired = name }
  end
  local p
  for _, q in pairs(force.platforms) do
    if q.valid and q.index == owner.index then
      p = q
      break
    end
  end
  if not p then
    if find(name) ~= nil then
      return { ok = false, reason = "name_occupied", retired = name }
    end
    local prev_index = owner.index
    map[name] = nil
    return {
      ok = true,
      retired = name,
      previous_index = prev_index,
      already_destroyed = true,
    }
  end
  if p.name ~= name then
    error("AI 平台已改名，未修改任何平台")
  end
  local vitals = inspect_stranded_vitals(p, home)
  if not vitals.stranded_remote then
    error(string.format(
      "拒绝退役非永久搁浅平台 %s（loc=%s, paused=%s, ghosts=%d, thrusters=%d, collectors=%d, fuel=%.2f, ox=%.2f）",
      name,
      tostring(vitals.location),
      tostring(vitals.paused),
      vitals.entity_ghosts,
      vitals.thrusters,
      vitals.collectors,
      vitals.thruster_fuel,
      vitals.thruster_oxidizer
    ))
  end
  local prev_index = p.index
  local ok_d = pcall(function() p.destroy(1) end)
  local still_unscheduled = false
  if p.valid then
    pcall(function() still_unscheduled = (p.scheduled_for_deletion or 0) == 0 end)
  end
  if not ok_d or still_unscheduled then
    p.destroy()
  end
  map[name] = nil
  return {
    ok = true,
    retired = name,
    previous_index = prev_index,
    location = vitals.location,
    entity_ghosts = vitals.entity_ghosts,
    thrusters = vitals.thrusters,
    collectors = vitals.collectors,
    thruster_fuel = util.round(vitals.thruster_fuel, 2),
    thruster_oxidizer = util.round(vitals.thruster_oxidizer, 2),
  }
end

--- 补给站的物流网：网里有没有起步包、各物品数、机器人数（看机器人送货是不是卡住）
function P.network(a)
  local surf = util.surface(a.surface)
  local out, seen = {}, {}
  for _, pos in ipairs(a.roboports or {}) do
    local r = surf.find_entities_filtered { position = { pos[1], pos[2] }, name = "roboport", force = util.force() }[1]
    local net = r and r.logistic_network
    if net and seen[net.network_id] then
      -- 同一张网只报一次
    elseif net then
      seen[net.network_id] = true
      local items = {}
      for _, it in pairs(net.get_contents()) do items[it.name] = (items[it.name] or 0) + it.count end
      out[#out + 1] = { x = r.position.x, y = r.position.y, robots = net.all_logistic_robots,
                        idle = net.available_logistic_robots, items = items, cells = #net.cells }
    else
      out[#out + 1] = { x = pos[1], y = pos[2], missing = r == nil, no_network = r ~= nil }
    end
  end
  return out
end

--- 地面上的货运着陆台（一颗星最多一个）：位置、库存、物流请求
local function pad_info(pad)
  local items = {}
  for _, it in pairs(pad.get_inventory(defines.inventory.cargo_landing_pad_main).get_contents()) do
    items[it.name] = (items[it.name] or 0) + it.count
  end
  local req = {}
  local secs = pad.get_logistic_sections()
  if secs and secs.sections[1] then
    for _, f in pairs(secs.sections[1].filters) do
      if f.value and f.value.name then
        req[#req + 1] = { item = f.value.name, min = f.min, from = f.import_from and f.import_from.name or nil }
      end
    end
  end
  return { x = pad.position.x, y = pad.position.y, items = items, requests = req,
           ai = B.is_ai_built(pad) }
end

function P.landing_pads(a)
  local surf = util.surface(a.surface)
  local out = {}
  for _, pad in pairs(surf.find_entities_filtered { name = "cargo-landing-pad", force = util.force() }) do
    out[#out + 1] = pad_info(pad)
  end
  return { pads = out }
end

--- 给着陆台设物流请求：items = {物品 = min}，从 planet 轨道上的平台进口。
function P.landing_request(a)
  local surf = util.surface(a.surface)
  local out = {}
  for _, pos in ipairs(a.pads or {}) do
    local pad = surf.find_entities_filtered { position = { pos[1], pos[2] }, name = "cargo-landing-pad",
                                               force = util.force() }[1]
    if not pad then
      out[#out + 1] = { x = pos[1], y = pos[2], missing = true }
    else
      local secs = pad.get_logistic_sections()
      local sec = secs.sections[1] or secs.add_section()
      for item, n in pairs(a.items or {}) do
        if not prototypes.item[item] then error("物品名无效: " .. tostring(item)) end
        local slot = nil
        local used = {}
        for i, f in pairs(sec.filters) do
          used[i] = true
          if f.value and f.value.name == item then slot = i end
        end
        if not slot then
          slot = 1
          while used[slot] do slot = slot + 1 end
        end
        sec.set_slot(slot, { value = { name = item, quality = "normal" }, min = n, import_from = a.planet or "nauvis" })
      end
      out[#out + 1] = pad_info(pad)
    end
  end
  return { pads = out }
end

--- 给太空平台枢纽设跨星物流请求：从 planet 轨道进口 items = {物品 = min}。
--- args: { name, planet, items = { [item] = min_count }, clear_group = optional_group_name }
function P.set_requests(a)
  local p = find(a.name)
  if not p then error("没有平台 " .. tostring(a.name)) end
  if not (p.hub and p.hub.valid) then
    return { ok = false, name = p.name, reason = "平台枢纽尚未建成", state = state_name(p) }
  end
  local planet = a.planet or "nauvis"
  local secs = p.hub.get_logistic_sections()
  if not secs then
    local ok_pt, pt = pcall(function() return p.hub.get_requester_point() end)
    if ok_pt and pt then secs = pt end
  end
  if not secs then
    error("平台枢纽不支持物流请求分组")
  end
  local sec = nil
  local req_items = type(a.items) == "table" and a.items or {}
  local mdc_map = type(a.minimum_delivery_counts) == "table" and a.minimum_delivery_counts or nil
  if type(a.clear_group) == "string" and a.clear_group ~= "" then
    if a.replace_routes then
      local all_secs = secs.sections or {}
      for idx = #all_secs, 1, -1 do
        local s = all_secs[idx]
        local g = s and s.group or nil
        if type(g) == "string" and g ~= a.clear_group
            and string.sub(g, 1, 4) == "fai:"
            and string.find(g, "->", 5, true) ~= nil then
          pcall(function() secs.remove_section(s.index) end)
        end
      end
    end
    for _, s in pairs(secs.sections or {}) do
      if s.group == a.clear_group then
        sec = s
        break
      end
    end
    if a.remove_if_empty and next(req_items) == nil then
      local removed = false
      if sec then
        removed = pcall(function() secs.remove_section(sec.index) end)
      end
      return { ok = true, name = p.name, planet = planet, count = 0, removed = removed, items = {} }
    end
    if sec then
      if a.preserve_matching then
        for i, f in pairs(sec.filters or {}) do
          local fname = f.value and f.value.name
          local want = fname and math.floor(tonumber(req_items[fname]) or 0) or 0
          if want <= 0 then
            pcall(function() sec.clear_slot(i) end)
          end
        end
      else
        for i, _ in pairs(sec.filters or {}) do
          pcall(function() sec.clear_slot(i) end)
        end
      end
    else
      sec = secs.add_section(a.clear_group)
    end
  else
    sec = secs.sections[1] or secs.add_section()
  end
  if not sec then error("无法创建平台物流请求分组") end
  local n_set = 0
  local set_map = {}
  for item, n in pairs(req_items) do
    if not prototypes.item[item] then error("物品名无效: " .. tostring(item)) end
    local cnt = math.floor(tonumber(n) or 0)
    if cnt > 0 then
      local slot = nil
      local existing_filter = nil
      local used = {}
      for i, f in pairs(sec.filters or {}) do
        used[i] = true
        if f.value and f.value.name == item then
          slot = i
          existing_filter = f
        end
      end
      if not slot then
        slot = 1
        while used[slot] do slot = slot + 1 end
      end
      local mdc = mdc_map and tonumber(mdc_map[item]) or nil
      if not mdc and a.auto_min_delivery then
        local iproto = prototypes.item[item]
        local w = (iproto and iproto.weight) or 0
        if w > 0 then
          local cap = math.max(1, math.floor(1000000 / w))
          if cnt < cap then
            mdc = cnt
          end
        end
      end
      if mdc and mdc >= 1 then mdc = math.floor(mdc) else mdc = nil end
      local unchanged = a.preserve_matching and existing_filter ~= nil
        and (existing_filter.min or 0) == cnt
        and (existing_filter.import_from and existing_filter.import_from.name or nil) == planet
        and existing_filter.minimum_delivery_count == mdc
      if not unchanged then
        local filter = { value = { name = item, quality = "normal" }, min = cnt, import_from = planet }
        if mdc then filter.minimum_delivery_count = mdc end
        sec.set_slot(slot, filter)
      end
      n_set = n_set + 1
      set_map[item] = cnt
    end
  end
  local silo_out = nil
  if type(a.silos) == "table" and #a.silos > 0 then
    local ok_s, ssurf = pcall(function() return util.surface(planet) end)
    if ok_s and ssurf then
      silo_out = silo_requests(ssurf, p.force, a.silos)
    end
  end
  return { ok = true, name = p.name, planet = planet, count = n_set, items = set_map, silos = silo_out }
end

local ROCKET_CAPACITY_GRAMS = 1000000

local VALID_TAIL_PLANETS = {
  nauvis = true,
  vulcanus = true,
  fulgora = true,
  gleba = true,
  aquilo = true,
}

local function filter_import_planet(f)
  local imp = f and f.import_from
  if type(imp) == "string" then return imp end
  if imp then return imp.name end
  return nil
end

local function compute_live_tail_demand(p)
  local ghost_items, ghost_weights = {}, {}
  local s = p.surface
  if s and s.valid then
    for _, e in pairs(s.find_entities_filtered { force = p.force, type = { "entity-ghost", "tile-ghost" } }) do
      local proto = e.type == "tile-ghost" and prototypes.tile[e.ghost_name] or prototypes.entity[e.ghost_name]
      local ip = proto and proto.items_to_place_this
      local item = (ip and ip[1] and ip[1].name) or e.ghost_name
      local cnt = (ip and ip[1] and ip[1].count) or 1
      local iproto = item and prototypes.item[item]
      if iproto then
        ghost_items[item] = (ghost_items[item] or 0) + cnt
        if not ghost_weights[item] then ghost_weights[item] = iproto.weight or 0 end
      end
    end
  end
  local hub_items = {}
  local inv = p.hub.get_inventory(defines.inventory.hub_main)
  if inv then
    for _, it in pairs(inv.get_contents()) do
      hub_items[it.name] = (hub_items[it.name] or 0) + it.count
    end
  end
  local want_items, want_mdc = {}, {}
  local want_count = 0
  for _, item in ipairs(util.sorted_keys(ghost_items)) do
    local ghost_cnt = ghost_items[item] or 0
    local rem = ghost_cnt - (hub_items[item] or 0)
    if ghost_cnt > 0 and rem > 0 then
      local w = ghost_weights[item]
      if not w or w <= 0 then w = 1000 end
      if rem * w < ROCKET_CAPACITY_GRAMS then
        local cap = math.floor(ROCKET_CAPACITY_GRAMS / w)
        if cap < 1 then cap = 1 end
        local mdc = rem
        if mdc > cap then mdc = cap end
        if mdc < 1 then mdc = 1 end
        want_items[item] = ghost_cnt
        want_mdc[item] = mdc
        want_count = want_count + 1
      end
    end
  end
  return want_items, want_mdc, want_count
end

local function tail_section_matches(sec, want_items, want_mdc, want_count, loc)
  local seen = {}
  local active_count = 0
  for _, f in pairs(sec.filters or {}) do
    local fname = f.value and f.value.name
    if fname then
      if seen[fname] then return false end
      local want_min = want_items[fname]
      if not want_min then return false end
      if (f.min or 0) ~= want_min then return false end
      if f.minimum_delivery_count ~= want_mdc[fname] then return false end
      if filter_import_planet(f) ~= loc then return false end
      seen[fname] = true
      active_count = active_count + 1
    end
  end
  return active_count == want_count
end

local function silo_targeting_platform(surf, force, silos, p)
  if not (surf and surf.valid) then return false end
  for _, pos in ipairs(silos or {}) do
    local e = surf.find_entities_filtered { position = { pos[1], pos[2] }, type = "rocket-silo", force = force }[1]
    if e and e.valid then
      local tgt = e.transitional_request_target
      if tgt then
        if tgt.index ~= nil then
          if tgt.index == p.index then return true end
        elseif tgt.name == p.name then
          return true
        end
      end
    end
  end
  return false
end

--- 尾货专用原子同步：严格按 AI 平台所有权与编号 (name, index) 定位平台，
--- 在落笔当刻重新计算实时虚影、枢纽库存、在港状态与 request_missing，
--- 仅操作专属分组 fai:tail:<index>，绝不触碰其他航线请求组。
function P.sync_construction_tail(a)
  local force = util.force()
  local name = a and a.name
  local index = a and a.index
  if type(name) ~= "string" or name == "" or type(index) ~= "number"
      or index <= 0 or index ~= math.floor(index) then
    return { ok = false, applied = false, stale = true, action = "rejected", reason = "invalid_args" }
  end
  local tail_group = string.format("fai:tail:%d", index)
  if a.group ~= nil and a.group ~= tail_group then
    return {
      ok = false, applied = false, stale = true, action = "rejected",
      reason = "group_mismatch", name = name, index = index, group = tail_group,
    }
  end
  local owner = owner_table(force)[name]
  if not owner or owner.index ~= index then
    return {
      ok = false, applied = false, stale = true, action = "rejected",
      reason = "ownership_mismatch", name = name, index = index,
      owner_index = owner and owner.index or nil, group = tail_group,
    }
  end
  local p = nil
  for _, cand in pairs(force.platforms) do
    if cand.valid and cand.index == index then
      p = cand
      break
    end
  end
  if not p then
    return {
      ok = false, applied = false, stale = true, action = "rejected",
      reason = "platform_not_found", name = name, index = index, group = tail_group,
    }
  end
  if p.name ~= name then
    return {
      ok = false, applied = false, stale = true, action = "rejected",
      reason = "platform_renamed", name = name, actual_name = p.name,
      index = index, group = tail_group,
    }
  end
  if not (p.hub and p.hub.valid) then
    return {
      ok = false, applied = false, stale = true, action = "rejected",
      reason = "hub_missing", name = p.name, index = p.index,
      group = tail_group, state = state_name(p),
    }
  end
  local ok_sec, secs = pcall(function() return p.hub.get_logistic_sections() end)
  if not (ok_sec and secs) then
    local ok_pt, pt = pcall(function() return p.hub.get_requester_point() end)
    if ok_pt and pt then secs = pt end
  end
  if not secs then
    return {
      ok = false, applied = false, stale = false, action = "rejected",
      reason = "no_logistic_sections", name = p.name, index = p.index, group = tail_group,
    }
  end
  local sec = nil
  for _, s in ipairs(secs.sections or {}) do
    if s.group == tail_group then
      sec = s
      break
    end
  end

  local loc = p.space_location and p.space_location.name or nil
  local conn = nil
  local in_transit = false
  pcall(function()
    if p.space_connection then
      in_transit = true
      conn = p.space_connection.name
    end
  end)
  local valid_planet = loc ~= nil and VALID_TAIL_PLANETS[loc] == true
  local req_missing = p.hub.request_missing_construction_materials == true
  local expected_action = a.expected_action
  local expected_planet = a.expected_planet

  if in_transit or not valid_planet or not req_missing then
    local reason = in_transit and "in_transit"
      or (not valid_planet and "invalid_planet" or "request_missing_disabled")
    local removed = false
    if sec then
      local ok_rm, res_rm = pcall(function() return secs.remove_section(sec.index) end)
      removed = ok_rm and (res_rm ~= false)
    end
    if expected_action == "set" then
      return {
        ok = removed,
        applied = removed,
        stale = true,
        action = removed and "cleared" or "rejected",
        reason = reason,
        removed = removed,
        name = p.name,
        index = p.index,
        group = tail_group,
        planet = loc,
        connection = conn,
        count = 0,
        items = {},
      }
    end
    return {
      ok = true,
      applied = removed,
      stale = false,
      action = removed and "cleared" or "noop",
      reason = reason,
      removed = removed,
      name = p.name,
      index = p.index,
      group = tail_group,
      planet = loc,
      connection = conn,
      count = 0,
      items = {},
    }
  end

  local want_items, want_mdc, want_count = compute_live_tail_demand(p)
  if want_count == 0 then
    local removed = false
    if sec then
      local ok_rm, res_rm = pcall(function() return secs.remove_section(sec.index) end)
      removed = ok_rm and (res_rm ~= false)
    end
    if expected_action == "set" then
      return {
        ok = removed,
        applied = removed,
        stale = true,
        action = removed and "cleared" or "rejected",
        reason = "no_sub_ton_tail",
        removed = removed,
        name = p.name,
        index = p.index,
        group = tail_group,
        planet = loc,
        count = 0,
        items = {},
      }
    end
    return {
      ok = true,
      applied = removed,
      stale = false,
      action = removed and "cleared" or "noop",
      removed = removed,
      name = p.name,
      index = p.index,
      group = tail_group,
      planet = loc,
      count = 0,
      items = {},
    }
  end

  if expected_action == "clear" then
    return {
      ok = false,
      applied = false,
      stale = true,
      action = "rejected",
      reason = "live_tail_needed",
      removed = false,
      has_tail_section = sec ~= nil,
      name = p.name,
      index = p.index,
      group = tail_group,
      planet = loc,
      count = want_count,
      items = want_items,
      minimum_delivery_counts = want_mdc,
    }
  end

  if expected_planet ~= nil and expected_planet ~= loc then
    return {
      ok = false,
      applied = false,
      stale = true,
      action = "rejected",
      reason = "planet_changed",
      removed = false,
      expected_planet = expected_planet,
      name = p.name,
      index = p.index,
      group = tail_group,
      planet = loc,
      count = 0,
      items = {},
    }
  end

  if sec and tail_section_matches(sec, want_items, want_mdc, want_count, loc) then
    return {
      ok = true,
      applied = false,
      stale = false,
      action = "noop",
      removed = false,
      name = p.name,
      index = p.index,
      group = tail_group,
      planet = loc,
      count = want_count,
      items = want_items,
      minimum_delivery_counts = want_mdc,
    }
  end

  if not sec then
    local surf = nil
    if type(a.surface) == "string" and a.surface ~= "" then
      local cand = game.surfaces[a.surface]
      if cand and cand.valid and cand.name == loc then surf = cand end
    else
      local cand = game.surfaces[loc]
      if cand and cand.valid then surf = cand end
    end
    if silo_targeting_platform(surf, force, a.silos, p) then
      return {
        ok = true,
        applied = false,
        stale = false,
        action = "deferred",
        reason = "silo_busy",
        removed = false,
        name = p.name,
        index = p.index,
        group = tail_group,
        planet = loc,
        count = 0,
        items = {},
      }
    end
    sec = secs.add_section(tail_group)
    if not sec then
      return {
        ok = false,
        applied = false,
        stale = false,
        action = "rejected",
        reason = "add_section_failed",
        removed = false,
        name = p.name,
        index = p.index,
        group = tail_group,
        planet = loc,
      }
    end
  end

  local existing_slot = {}
  local existing_filter = {}
  local used = {}
  local filters = sec.filters or {}
  for _, i in ipairs(util.sorted_keys(filters)) do
    local f = filters[i]
    local fname = f and f.value and f.value.name
    if fname and want_items[fname] ~= nil and not existing_slot[fname] then
      existing_slot[fname] = i
      existing_filter[fname] = f
      used[i] = true
    elseif f and f.value ~= nil then
      pcall(function() sec.clear_slot(i) end)
    end
  end

  local n_set = 0
  local set_map = {}
  for _, item in ipairs(util.sorted_keys(want_items)) do
    local cnt = want_items[item]
    local mdc = want_mdc[item]
    local slot = existing_slot[item]
    local cur = existing_filter[item]
    if not slot then
      slot = 1
      while used[slot] do slot = slot + 1 end
      used[slot] = true
    end
    local unchanged = cur ~= nil
      and (cur.min or 0) == cnt
      and cur.minimum_delivery_count == mdc
      and filter_import_planet(cur) == loc
    if not unchanged then
      sec.set_slot(slot, {
        value = { name = item, quality = "normal" },
        min = cnt,
        minimum_delivery_count = mdc,
        import_from = loc,
      })
    end
    n_set = n_set + 1
    set_map[item] = cnt
  end

  return {
    ok = true,
    applied = true,
    stale = false,
    action = "set",
    removed = false,
    name = p.name,
    index = p.index,
    group = tail_group,
    planet = loc,
    count = n_set,
    items = set_map,
    minimum_delivery_counts = want_mdc,
  }
end

--- 非作弊着陆初始化：仅当目标星球已研究 planet-discovery-* 且至少有一艘己方有效平台停靠该星球轨道时，
--- 创建其地表并继承 Nauvis 的无敌人/和平模式设置，避免 switch_surface 报错「找不到表面」。
function P.ensure_planet_surface(a)
  local name = a and a.planet
  if type(name) ~= "string" or name == "" then error("缺少目标星球名 planet") end
  local planet = game.planets[name]
  if not planet then error("未知星球: " .. tostring(name)) end
  if planet.surface and planet.surface.valid then
    return { ok = true, created = false, surface = planet.surface.name }
  end
  local force = util.force()
  if name ~= "nauvis" then
    local disc = force.technologies["planet-discovery-" .. name]
    if not (disc and disc.researched) then
      error("尚未研究 planet-discovery-" .. name .. "，不能初始化该星球表面")
    end
    local orbiting = false
    for _, p in pairs(force.platforms) do
      if p.valid and p.hub and p.hub.valid and p.space_location and p.space_location.name == name then
        orbiting = true
        break
      end
    end
    if not orbiting then
      error("尚无己方太空平台抵达 " .. name .. " 轨道，不能初始化该星球表面")
    end
  end
  local surface = planet.create_surface()
  if not surface then error("创建星球表面失败: " .. name) end
  local nauvis = game.surfaces.nauvis
  if nauvis and nauvis.valid then
    local src = nauvis.map_gen_settings
    local dst = surface.map_gen_settings
    dst.no_enemies_mode = src.no_enemies_mode
    dst.peaceful_mode = src.peaceful_mode
    surface.map_gen_settings = dst
  end
  surface.request_to_generate_chunks({ 0, 0 }, 3)
  surface.force_generate_chunk_requests()
  return {
    ok = true,
    created = true,
    surface = surface.name,
    no_enemies = surface.map_gen_settings.no_enemies_mode == true,
    enemies = surface.count_entities_filtered { force = "enemy" },
  }
end

--- Record real platform arrivals from native space-platform state transitions.
function P.on_platform_state_changed(e)
  local p = e and e.platform
  if not (p and p.valid) then return end
  if p.space_connection then return end
  local loc = p.space_location and p.space_location.name or nil
  if not loc then return end
  local owner = owner_table(p.force)[p.name]
  if not (owner and owner.index == p.index) then return end
  owner.visited_locations = owner.visited_locations or {}
  owner.visited_locations[loc] = game.tick
end

return P
