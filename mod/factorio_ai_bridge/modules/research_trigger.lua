local util = require("modules.util")

local T = {}

local CARDINAL_DIRS = {
  defines.direction.north,
  defines.direction.east,
  defines.direction.south,
  defines.direction.west,
}

local EXTRACTOR_RANK = {
  ["big-mining-drill"] = 1,
  ["electric-mining-drill"] = 2,
  ["pumpjack"] = 2,
  ["burner-mining-drill"] = 3,
}

local SPACE_ONLY_TYPES = {
  ["asteroid-collector"] = true,
  ["thruster"] = true,
  ["space-platform-hub"] = true,
  ["cargo-bay"] = true,
}

local IGNORE_COLLISION_TYPES = {
  resource = true,
  corpse = true,
  ["character-corpse"] = true,
  ["item-entity"] = true,
  particle = true,
  smoke = true,
  ["smoke-with-trigger"] = true,
  fire = true,
  sticker = true,
  ["deconstructible-tile-proxy"] = true,
  ["item-request-proxy"] = true,
}

local function extract_proto_name(val)
  if type(val) == "string" then return val end
  if type(val) == "table" and type(val.name) == "string" then return val.name end
  return nil
end

local function resolve_recipe_proto(pr)
  if not pr then return nil end
  local rn = (type(pr) == "table") and pr.name or pr
  if type(rn) == "userdata" then return rn end
  if type(rn) == "string" then return prototypes.recipe[rn] end
  if type(rn) == "table" and type(rn.name) == "string" then return prototypes.recipe[rn.name] or rn end
  return nil
end

local function box_is_protected(bounds, boxes)
  for _, box in ipairs(boxes or {}) do
    if bounds.left_top.x < box[3] and bounds.right_bottom.x > box[1]
      and bounds.left_top.y < box[4] and bounds.right_bottom.y > box[2] then
      return true
    end
  end
  return false
end

local function is_protected(entity, boxes)
  return box_is_protected(entity.bounding_box, boxes)
end

local function has_construction_robot(surface, force, position)
  for _, network in ipairs(surface.find_logistic_networks_by_construction_area(position, force)) do
    if network.valid and network.all_construction_robots > 0 then return true end
  end
  return false
end

local function construction_network_item_count(surface, force, position, item_name)
  if not item_name then return 0 end
  local best = 0
  for _, network in ipairs(surface.find_logistic_networks_by_construction_area(position, force)) do
    if network.valid and network.all_construction_robots > 0 then
      local ok, count = pcall(function() return network.get_item_count(item_name) end)
      if ok and type(count) == "number" and count > best then
        best = count
      end
    end
  end
  return best
end

local function hub_item_count(hub, item_name)
  if not (hub and hub.valid and item_name) then return 0 end
  local inv = hub.get_inventory(defines.inventory.hub_main)
  if not inv then return 0 end
  local map = util.contents_to_map(inv.get_contents())
  return map[item_name] or 0
end

local function entity_status_bucket(status)
  local st = defines.entity_status
  if status == nil then return "unknown" end
  if status == st.working or status == st.normal or status == st.low_power then
    return "working"
  end
  if status == st.no_power or status == st.no_fuel then
    return "unpowered"
  end
  if status == st.no_ingredients or status == st.item_ingredient_shortage
    or status == st.fluid_ingredient_shortage then
    return "missing_ingredients"
  end
  if status == st.full_output or status == st.not_enough_space_in_output
    or status == st.waiting_for_space_in_destination then
    return "output_full"
  end
  if st.frozen and status == st.frozen then
    return "frozen"
  end
  if status == st.no_minable_resources then
    return "depleted"
  end
  return "other"
end

local function can_place_ghost(surface, force, proto, pos, dir, protected)
  local box = util.entity_box(proto, pos, dir)
  if box_is_protected(box, protected) then return false end
  local placeable = surface.can_place_entity {
    name = "entity-ghost",
    inner_name = proto.name,
    position = pos,
    direction = dir,
    force = force,
    build_check_type = defines.build_check_type.manual_ghost,
  }
  if not placeable then
    placeable = surface.can_place_entity {
      name = proto.name,
      position = pos,
      direction = dir,
      force = force,
      build_check_type = defines.build_check_type.manual,
    }
  end
  if not placeable then return false end
  local area = {
    { box.left_top.x + 0.02, box.left_top.y + 0.02 },
    { box.right_bottom.x - 0.02, box.right_bottom.y - 0.02 },
  }
  if area[1][1] >= area[2][1] or area[1][2] >= area[2][2] then return true end
  for _, other in ipairs(surface.find_entities_filtered { area = area, force = force }) do
    local ty = other.type
    if not IGNORE_COLLISION_TYPES[ty] and ty ~= "character" and ty ~= "entity-ghost" then
      return false
    end
  end
  return true
end

local function align_pos_for_proto(proto, x, y)
  local tw = util.try_get(proto, "tile_width") or 1
  local th = util.try_get(proto, "tile_height") or 1
  local px = (tw % 2 == 0) and math.floor(x + 0.5) or (math.floor(x) + 0.5)
  local py = (th % 2 == 0) and math.floor(y + 0.5) or (math.floor(y) + 0.5)
  return { x = px, y = py }
end

local function is_space_only_entity(proto)
  if SPACE_ONLY_TYPES[proto.type] or proto.name == "asteroid-collector" then
    return true
  end
  local conds = util.try_get(proto, "surface_conditions")
  if type(conds) == "table" then
    for _, cond in ipairs(conds) do
      if cond.property == "gravity" and cond.max ~= nil and cond.max <= 0 then
        return true
      end
    end
  end
  return false
end

local function trigger_summary(trigger)
  if type(trigger) ~= "table" then return trigger end
  local out = { type = trigger.type }
  if trigger.entities then out.entities = trigger.entities end
  local ent = extract_proto_name(trigger.entity)
  if ent then out.entity = ent end
  local item = extract_proto_name(trigger.item)
  if item then out.item = item end
  local fluid = extract_proto_name(trigger.fluid)
  if fluid then out.fluid = fluid end
  if trigger.count then out.count = trigger.count end
  if trigger.amount then out.amount = trigger.amount end
  return out
end

local function drill_supports_categories(proto, cat_set)
  local cats = util.try_get(proto, "resource_categories")
  if type(cats) ~= "table" then return false end
  for cat, enabled in pairs(cats) do
    if enabled and cat_set[cat] then return true end
  end
  return false
end

local function recipe_produces_item(recipe_proto, item_name)
  if not recipe_proto then return false end
  local products = util.try_get(recipe_proto, "products")
  if type(products) ~= "table" then return false end
  for _, prod in ipairs(products) do
    if prod.name == item_name and (prod.type == nil or prod.type == "item") then
      return true
    end
  end
  return false
end

local function recipe_produces_fluid(recipe_proto, fluid_name)
  if not recipe_proto then return false end
  local products = util.try_get(recipe_proto, "products")
  if type(products) ~= "table" then return false end
  for _, prod in ipairs(products) do
    if prod.name == fluid_name and prod.type == "fluid" then
      return true
    end
  end
  return false
end

local function safe_input_count(stats, proto_name)
  if not (stats and proto_name) then return 0 end
  local ok, count = pcall(function() return stats.get_input_count(proto_name) end)
  if ok and type(count) == "number" then return count end
  return 0
end

local function total_item_produced(force, surface, item_name)
  local on_surface = safe_input_count(force.get_item_production_statistics(surface), item_name)
  local total = 0
  for _, sname in ipairs(util.sorted_keys(game.surfaces)) do
    local surf = game.surfaces[sname]
    if surf and surf.valid then
      total = total + safe_input_count(force.get_item_production_statistics(surf), item_name)
    end
  end
  return on_surface, total
end

local function total_fluid_produced(force, surface, fluid_name)
  local ok_s, s_stats = pcall(function() return force.get_fluid_production_statistics(surface) end)
  local on_surface = (ok_s and s_stats) and safe_input_count(s_stats, fluid_name) or 0
  local total = 0
  for _, sname in ipairs(util.sorted_keys(game.surfaces)) do
    local surf = game.surfaces[sname]
    if surf and surf.valid then
      local ok, st = pcall(function() return force.get_fluid_production_statistics(surf) end)
      if ok and st then
        total = total + safe_input_count(st, fluid_name)
      end
    end
  end
  return on_surface, total
end

local function has_nearby_power_pole(surface, force, pos)
  return surface.count_entities_filtered {
    type = "electric-pole",
    force = force,
    area = { { pos.x - 16, pos.y - 16 }, { pos.x + 16, pos.y + 16 } },
    limit = 1,
  } > 0
end

local function collect_compatible_extractors(force, cat_set)
  local list = {}
  local ok, drills = pcall(prototypes.get_entity_filtered, { { filter = "type", type = "mining-drill" } })
  if ok and drills then
    for _, proto in pairs(drills) do
      if drill_supports_categories(proto, cat_set) then
        local rec = force.recipes[proto.name]
        local unlocked = (rec and rec.enabled) == true
        list[#list + 1] = {
          name = proto.name,
          proto = proto,
          unlocked = unlocked,
          rank = EXTRACTOR_RANK[proto.name] or 50,
        }
      end
    end
  end
  table.sort(list, function(a, b)
    if a.unlocked ~= b.unlocked then return a.unlocked end
    if a.rank ~= b.rank then return a.rank < b.rank end
    return a.name < b.name
  end)
  return list
end

local function handle_resource_mine_trigger(args, surface, force, tech, key, orders, order, answer, report, resources)
  local res_set, cat_set, is_fluid = {}, {}, false
  for _, rname in ipairs(resources) do
    res_set[rname] = true
    local proto = prototypes.entity[rname]
    local cat = proto and util.try_get(proto, "resource_category") or "basic-solid"
    cat_set[cat] = true
    if string.find(cat, "fluid", 1, true) then is_fluid = true end
  end

  local compatible = collect_compatible_extractors(force, cat_set)
  local compatible_names = {}
  for _, entry in ipairs(compatible) do
    compatible_names[#compatible_names + 1] = entry.name
  end

  answer.trigger_kind = "resource"
  answer.resources = resources
  answer.extractor_kind = is_fluid and "pumpjack" or "mining-drill"
  answer.compatible_extractors = compatible_names

  local built_n, working_n, unpowered_n, blocked_n, ghost_n = 0, 0, 0, 0, 0
  local statuses = {}
  local first_built, first_ghost, first_ghost_ent

  for _, drill in ipairs(surface.find_entities_filtered { type = "mining-drill", force = force }) do
    if drill.valid then
      local mt = drill.mining_target
      local matches = (mt and mt.valid and res_set[mt.name]) == true
      if not matches and drill_supports_categories(drill.prototype, cat_set) then
        matches = surface.count_entities_filtered {
          name = resources,
          area = util.box_expand(drill.bounding_box, 1.5),
          limit = 1,
        } > 0
      end
      if matches then
        built_n = built_n + 1
        local bucket = entity_status_bucket(drill.status)
        statuses[bucket] = (statuses[bucket] or 0) + 1
        if bucket == "working" then
          working_n = working_n + 1
        elseif bucket == "unpowered" then
          unpowered_n = unpowered_n + 1
        else
          blocked_n = blocked_n + 1
        end
        if not first_built then
          first_built = {
            name = drill.name,
            position = drill.position,
            resource = (mt and mt.valid) and mt.name or resources[1],
            status = bucket,
          }
        end
      end
    end
  end

  for _, ghost in ipairs(surface.find_entities_filtered {
    type = "entity-ghost", ghost_type = "mining-drill", force = force,
  }) do
    if ghost.valid and drill_supports_categories(ghost.ghost_prototype, cat_set) then
      local covers = surface.count_entities_filtered {
        name = resources,
        area = util.box_expand(ghost.bounding_box, 1.5),
        limit = 1,
      } > 0
      if covers then
        ghost_n = ghost_n + 1
        if not first_ghost then
          first_ghost = { name = ghost.ghost_name, position = ghost.position, resource = resources[1] }
          first_ghost_ent = ghost
        end
      end
    end
  end

  answer.extractors = {
    built = built_n,
    working = working_n,
    unpowered = unpowered_n,
    blocked = blocked_n,
    ghosts = ghost_n,
    statuses = statuses,
  }

  if built_n > 0 then
    if working_n > 0 then
      if not args.dry_run then
        storage.research_trigger_orders = orders or {}
        storage.research_trigger_orders[key] = {
          kind = "mine-resource",
          target = first_built,
          force = force.index,
        }
      end
      return report(args.dry_run and "ready" or "awaiting_mining", true, first_built)
    end
    return report("extractor_needs_attention", false, first_built)
  end

  if ghost_n > 0 then
    if not args.dry_run then
      storage.research_trigger_orders = orders or {}
      storage.research_trigger_orders[key] = {
        kind = "mine-resource",
        ghost = first_ghost_ent,
        target = first_ghost,
        force = force.index,
      }
    end
    return report(args.dry_run and "ready" or "awaiting_extractor_build", true, first_ghost)
  end

  if args.poll then
    if order and order.kind == "mine-resource" then
      if not args.dry_run then orders[key] = nil end
      return report("extractor_removed_without_trigger", false, order.target)
    end
    return report("no_order", false)
  end

  local center = util.pos(args.center or { 0, 0 })
  local radius = math.max(1, math.min(tonumber(args.radius) or 384, 768))
  local res_ents = surface.find_entities_filtered {
    name = resources,
    area = { { center.x - radius, center.y - radius }, { center.x + radius, center.y + radius } },
  }
  local function dist2(e)
    return (e.position.x - center.x) ^ 2 + (e.position.y - center.y) ^ 2
  end
  table.sort(res_ents, function(a, b)
    local da, db = dist2(a), dist2(b)
    if da ~= db then return da < db end
    if a.position.x ~= b.position.x then return a.position.x < b.position.x end
    if a.position.y ~= b.position.y then return a.position.y < b.position.y end
    return a.name < b.name
  end)

  local nearest
  local chosen_spot
  local checked = 0
  for _, res in ipairs(res_ents) do
    if dist2(res) <= radius ^ 2 and not is_protected(res, args.protected or {}) then
      local rtarget = {
        name = res.name,
        resource_category = util.try_get(res.prototype, "resource_category"),
        position = res.position,
      }
      nearest = nearest or rtarget
      if not chosen_spot and checked < 64 and has_construction_robot(surface, force, res.position) then
        checked = checked + 1
        local res_cat = util.try_get(res.prototype, "resource_category") or "basic-solid"
        for _, entry in ipairs(compatible) do
          if entry.unlocked and drill_supports_categories(entry.proto, { [res_cat] = true }) then
            local item_name, item_cnt = util.item_to_place(entry.name)
            local avail = construction_network_item_count(surface, force, res.position, item_name)
            if item_name and avail >= (item_cnt or 1) then
              local pos = is_fluid and res.position or align_pos_for_proto(entry.proto, res.position.x, res.position.y)
              for _, dir in ipairs(CARDINAL_DIRS) do
                if can_place_ghost(surface, force, entry.proto, pos, dir, args.protected or {}) then
                  chosen_spot = {
                    extractor = entry.name,
                    item = item_name,
                    available_items = avail,
                    position = pos,
                    direction = dir,
                    resource = res.name,
                    has_power_coverage = has_nearby_power_pole(surface, force, pos),
                  }
                  break
                end
              end
              if chosen_spot then break end
            end
          end
        end
      end
      if chosen_spot then break end
    end
  end

  if not nearest then
    return report("no_mineable_resource", false)
  end

  if chosen_spot then
    local target = {
      name = chosen_spot.extractor,
      resource = chosen_spot.resource,
      position = chosen_spot.position,
      direction = chosen_spot.direction,
    }
    answer.extractor = chosen_spot.extractor
    answer.item = chosen_spot.item
    answer.available_items = chosen_spot.available_items
    answer.has_power_coverage = chosen_spot.has_power_coverage
    if args.dry_run then
      return report("ready", true, target)
    end
    local ghost = surface.create_entity {
      name = "entity-ghost",
      inner_name = chosen_spot.extractor,
      position = chosen_spot.position,
      direction = chosen_spot.direction,
      force = force,
      tags = { fai_trigger = tech.name },
    }
    if ghost then
      storage.research_trigger_orders = orders or {}
      storage.research_trigger_orders[key] = {
        kind = "mine-resource",
        ghost = ghost,
        target = target,
        force = force.index,
      }
      answer.placed_ghost = true
      return report("awaiting_extractor_build", true, target)
    end
  end

  return report("mining_machine_required", false, nearest)
end

local function find_platform_ghost_spot(surface, force, proto, protected)
  local tiles = surface.find_tiles_filtered {
    name = "space-platform-foundation",
    area = { { -40, -40 }, { 40, 40 } },
  }
  local min_x, max_x, min_y, max_y = 0, 0, 0, 0
  if #tiles > 0 then
    min_x, max_x = tiles[1].position.x, tiles[1].position.x
    min_y, max_y = tiles[1].position.y, tiles[1].position.y
    for i = 2, #tiles do
      local p = tiles[i].position
      if p.x < min_x then min_x = p.x end
      if p.x > max_x then max_x = p.x end
      if p.y < min_y then min_y = p.y end
      if p.y > max_y then max_y = p.y end
    end
  else
    min_x, max_x, min_y, max_y = -10, 10, -10, 10
  end

  local candidates = {}
  for y = min_y - 2, max_y + 2 do
    for x = min_x - 2, max_x + 2 do
      if not (x >= -4 and x <= 3 and y >= -4 and y <= 3) then
        candidates[#candidates + 1] = { x = x, y = y, d = x * x + y * y }
      end
    end
  end
  table.sort(candidates, function(a, b)
    if a.d ~= b.d then return a.d < b.d end
    if a.x ~= b.x then return a.x < b.x end
    return a.y < b.y
  end)

  local probes = 0
  for i = 1, #candidates do
    if probes >= 800 then break end
    local c = candidates[i]
    local pos = align_pos_for_proto(proto, c.x, c.y)
    for _, dir in ipairs(CARDINAL_DIRS) do
      probes = probes + 1
      if can_place_ghost(surface, force, proto, pos, dir, protected) then
        return { position = pos, direction = dir }
      end
    end
  end
  return nil
end

local function find_planet_ghost_spot(surface, force, proto, center, radius, protected)
  local anchors = {}
  local ports = surface.find_entities_filtered {
    type = "roboport",
    force = force,
    area = { { center.x - radius, center.y - radius }, { center.x + radius, center.y + radius } },
  }
  table.sort(ports, function(a, b)
    local da = (a.position.x - center.x) ^ 2 + (a.position.y - center.y) ^ 2
    local db = (b.position.x - center.x) ^ 2 + (b.position.y - center.y) ^ 2
    if da ~= db then return da < db end
    if a.position.x ~= b.position.x then return a.position.x < b.position.x end
    return a.position.y < b.position.y
  end)
  if has_construction_robot(surface, force, center) then
    anchors[#anchors + 1] = center
  end
  for i = 1, math.min(#ports, 8) do
    anchors[#anchors + 1] = ports[i].position
  end
  if #anchors == 0 then
    return nil, false
  end

  local has_net = false
  for _, anchor in ipairs(anchors) do
    if has_construction_robot(surface, force, anchor) then
      has_net = true
      for r = 0, 24, 2 do
        for dy = -r, r, 2 do
          for dx = -r, r, 2 do
            if math.abs(dx) == r or math.abs(dy) == r then
              local pos = align_pos_for_proto(proto, anchor.x + dx, anchor.y + dy)
              if has_construction_robot(surface, force, pos) then
                if can_place_ghost(surface, force, proto, pos, defines.direction.north, protected) then
                  return { position = pos, direction = defines.direction.north }, true
                end
              end
            end
          end
        end
      end
    end
  end
  return nil, has_net
end

local function handle_build_entity_trigger(args, surface, force, tech, orders, answer, report, trigger)
  local entity_name = extract_proto_name(trigger.entity)
  local req_count = math.max(1, tonumber(trigger.count) or 1)
  local proto = entity_name and prototypes.entity[entity_name] or nil
  if not proto then
    answer.entity = entity_name
    return report("unknown_trigger_entity", false)
  end

  local item_name, per_item = util.item_to_place(entity_name)
  local needed_items = (per_item or 1) * req_count
  answer.entity = entity_name
  answer.required_count = req_count
  answer.item = item_name
  answer.needed_items = needed_items

  local target_surface = surface
  local target_platform = util.try_get(surface, "platform")
  if target_platform and not target_platform.valid then target_platform = nil end

  if not target_platform and is_space_only_entity(proto) then
    local platforms = {}
    for _, p in pairs(force.platforms or {}) do
      if p.valid and p.surface and p.surface.valid and p.hub and p.hub.valid then
        platforms[#platforms + 1] = p
      end
    end
    table.sort(platforms, function(a, b) return a.index < b.index end)
    local best_plat
    for _, p in ipairs(platforms) do
      local has_ghost = p.surface.count_entities_filtered {
        type = "entity-ghost", ghost_name = entity_name, force = force, limit = 1,
      } > 0
      if has_ghost then best_plat = p; break end
      if not best_plat and hub_item_count(p.hub, item_name) >= needed_items then
        best_plat = p
      end
    end
    best_plat = best_plat or platforms[1]
    if not best_plat then
      answer.builder = "platform_hub"
      return report("needs_space_platform", false)
    end
    target_platform = best_plat
    target_surface = best_plat.surface
    answer.surface = target_surface.name
    answer.platform = target_platform.name
  end

  local key = force.index .. ":" .. target_surface.index .. ":" .. tech.name
  local order = orders and orders[key]
  local builder = target_platform and "platform_hub" or "construction_robot"
  local built_count = target_surface.count_entities_filtered { name = entity_name, force = force }
  local ghosts = target_surface.find_entities_filtered {
    type = "entity-ghost", ghost_name = entity_name, force = force,
  }
  answer.builder = builder
  answer.built_count = built_count
  answer.ghost_count = #ghosts

  if #ghosts > 0 then
    local ghost = ghosts[1]
    local target = { name = entity_name, position = ghost.position, direction = ghost.direction }
    local avail = target_platform
      and hub_item_count(target_platform.hub, item_name)
      or construction_network_item_count(target_surface, force, ghost.position, item_name)
    answer.available_items = avail
    if not target_platform and not has_construction_robot(target_surface, force, ghost.position) then
      return report("needs_construction_network", false, target)
    end
    if not args.dry_run then
      storage.research_trigger_orders = orders or {}
      storage.research_trigger_orders[key] = {
        kind = "build-entity",
        ghost = ghost,
        target = target,
        force = force.index,
      }
    end
    if avail >= needed_items then
      return report(args.dry_run and "ready" or "awaiting_build", true, target)
    end
    return report("missing_build_item", false, target)
  end

  if args.poll then
    if order and order.kind == "build-entity" then
      if not args.dry_run then orders[key] = nil end
      return report("ghost_removed_without_trigger", false, order.target)
    end
    return report("no_order", false)
  end

  local spot, has_net
  if target_platform then
    spot = find_platform_ghost_spot(target_surface, force, proto, args.protected or {})
    has_net = true
  else
    local center = util.pos(args.center or { 0, 0 })
    local radius = math.max(1, math.min(tonumber(args.radius) or 384, 768))
    spot, has_net = find_planet_ghost_spot(target_surface, force, proto, center, radius, args.protected or {})
  end

  if not target_platform and not has_net then
    return report("needs_construction_network", false)
  end
  if not spot then
    return report("no_build_spot", false)
  end

  local avail = target_platform
    and hub_item_count(target_platform.hub, item_name)
    or construction_network_item_count(target_surface, force, spot.position, item_name)
  answer.available_items = avail
  local target = { name = entity_name, position = spot.position, direction = spot.direction }

  if args.dry_run then
    if avail >= needed_items then
      return report("ready", true, target)
    end
    return report("missing_build_item", false, target)
  end

  -- 严守零作弊：build-entity 触发只放虚影，交由平台枢纽或建筑机器人从真实库存建造
  local ghost = target_surface.create_entity {
    name = "entity-ghost",
    inner_name = entity_name,
    position = spot.position,
    direction = spot.direction,
    force = force,
    tags = { fai_trigger = tech.name },
  }
  if not ghost then
    return report("no_build_spot", false, target)
  end
  storage.research_trigger_orders = orders or {}
  storage.research_trigger_orders[key] = {
    kind = "build-entity",
    ghost = ghost,
    target = target,
    force = force.index,
  }
  answer.placed_ghost = true
  answer.ghost_count = 1
  if avail >= needed_items then
    return report("awaiting_build", true, target)
  end
  return report("missing_build_item", false, target)
end

local function handle_craft_item_trigger(args, surface, force, tech, key, orders, answer, report, trigger)
  local item_name = extract_proto_name(trigger.item)
  local req_count = math.max(1, tonumber(trigger.count) or 1)
  if not item_name then
    return report("unknown_trigger_item", false)
  end

  local stats = force.get_item_production_statistics(surface)
  local produced_surface, produced_total = total_item_produced(force, surface, item_name)
  local rate_1m = util.round(
    util.flow_count(stats, item_name, "input", defines.flow_precision_index.one_minute) / 60,
    4
  )
  local rate_5s = util.round(
    util.flow_count(stats, item_name, "input", defines.flow_precision_index.five_seconds) / 5,
    4
  )
  local saved_progress = tonumber(util.try_get(tech, "saved_progress")) or 0
  if saved_progress < 0 then saved_progress = 0 end
  if saved_progress > 1 then saved_progress = 1 end
  local progress_count = math.floor(saved_progress * req_count + 0.0001)
  local remaining_count = math.max(1, req_count - progress_count)
  local rate_best = math.max(rate_5s, rate_1m)

  local total_m, working_m, missing_ing, output_full, unpowered_m, frozen_m, ghost_m = 0, 0, 0, 0, 0, 0, 0
  local statuses = {}
  local first_machine, first_ghost

  for _, m in ipairs(surface.find_entities_filtered {
    type = { "assembling-machine", "furnace" }, force = force,
  }) do
    if m.valid then
      local rec = nil
      local ok_r, cur_r = pcall(function() return m.get_recipe() end)
      if ok_r and cur_r then rec = cur_r end
      if not rec and m.type == "furnace" then
        rec = resolve_recipe_proto(util.try_get(m, "previous_recipe"))
      end
      if recipe_produces_item(rec, item_name) then
        total_m = total_m + 1
        local bucket = entity_status_bucket(m.status)
        statuses[bucket] = (statuses[bucket] or 0) + 1
        if bucket == "working" then
          working_m = working_m + 1
        elseif bucket == "missing_ingredients" then
          missing_ing = missing_ing + 1
        elseif bucket == "output_full" then
          output_full = output_full + 1
        elseif bucket == "unpowered" then
          unpowered_m = unpowered_m + 1
        elseif bucket == "frozen" then
          frozen_m = frozen_m + 1
        end
        if not first_machine
            or (first_machine.status ~= "working" and bucket == "working")
            or (first_machine.status ~= "working" and first_machine.status ~= "output_full" and bucket == "output_full")
        then
          first_machine = {
            name = m.name,
            recipe = rec and rec.name or nil,
            position = m.position,
            status = bucket,
          }
        end
      end
    end
  end

  for _, g in ipairs(surface.find_entities_filtered {
    type = "entity-ghost", ghost_type = { "assembling-machine", "furnace" }, force = force,
  }) do
    if g.valid then
      local ok_r, rec = pcall(function() return g.get_recipe() end)
      if ok_r and recipe_produces_item(rec, item_name) then
        ghost_m = ghost_m + 1
        if not first_ghost then
          first_ghost = { name = g.ghost_name, recipe = rec.name, position = g.position }
        end
      end
    end
  end

  local available_recipes = {}
  for _, rname in ipairs(util.sorted_keys(force.recipes)) do
    local rec = force.recipes[rname]
    if rec and rec.enabled and recipe_produces_item(rec.prototype, item_name) then
      available_recipes[#available_recipes + 1] = rname
    end
  end

  answer.item = item_name
  answer.required_count = req_count
  answer.produced_surface = produced_surface
  answer.produced_total = produced_total
  answer.saved_progress = util.round(saved_progress, 4)
  answer.progress_count = progress_count
  answer.remaining_count = remaining_count
  answer.rate_per_s = rate_1m
  answer.rate_5s_per_s = rate_5s
  answer.eta_s = rate_best > 0 and util.round(remaining_count / rate_best, 1) or nil
  answer.available_recipes = available_recipes
  answer.machines = {
    total = total_m,
    working = working_m,
    ghosts = ghost_m,
    missing_ingredients = missing_ing,
    output_full = output_full,
    unpowered = unpowered_m,
    frozen = frozen_m,
    statuses = statuses,
  }

  if working_m > 0 or rate_5s > 0 or rate_1m > 0 then
    if not args.dry_run then
      storage.research_trigger_orders = orders or {}
      storage.research_trigger_orders[key] = {
        kind = "craft-item",
        item = item_name,
        required_count = req_count,
        target = first_machine,
        force = force.index,
      }
    end
    return report(args.dry_run and "ready" or "awaiting_craft", true, first_machine)
  end

  if ghost_m > 0 then
    if not args.dry_run then
      storage.research_trigger_orders = orders or {}
      storage.research_trigger_orders[key] = {
        kind = "craft-item",
        item = item_name,
        required_count = req_count,
        target = first_ghost,
        force = force.index,
      }
    end
    return report(args.dry_run and "ready" or "awaiting_producer_build", true, first_ghost)
  end

  if total_m > 0 then
    return report("craft_stalled", false, first_machine)
  end

  return report("production_required", false)
end

local function handle_craft_fluid_trigger(args, surface, force, tech, key, orders, answer, report, trigger)
  local fluid_name = extract_proto_name(trigger.fluid)
  local req_amount = math.max(1, tonumber(trigger.amount) or 1)
  if not fluid_name then
    return report("unknown_trigger_fluid", false)
  end
  local produced_surface, produced_total = total_fluid_produced(force, surface, fluid_name)
  local saved_progress = tonumber(util.try_get(tech, "saved_progress")) or 0
  local available_recipes = {}
  for _, rname in ipairs(util.sorted_keys(force.recipes)) do
    local rec = force.recipes[rname]
    if rec and rec.enabled and recipe_produces_fluid(rec.prototype, fluid_name) then
      available_recipes[#available_recipes + 1] = rname
    end
  end
  local total_m, working_m = 0, 0
  local first_machine
  for _, m in ipairs(surface.find_entities_filtered {
    type = { "assembling-machine", "furnace" }, force = force,
  }) do
    if m.valid then
      local ok_r, rec = pcall(function() return m.get_recipe() end)
      if ok_r and recipe_produces_fluid(rec, fluid_name) then
        total_m = total_m + 1
        if entity_status_bucket(m.status) == "working" then working_m = working_m + 1 end
        first_machine = first_machine or { name = m.name, recipe = rec.name, position = m.position }
      end
    end
  end
  answer.fluid = fluid_name
  answer.required_amount = req_amount
  answer.produced_surface = produced_surface
  answer.produced_total = produced_total
  answer.saved_progress = util.round(saved_progress, 4)
  answer.available_recipes = available_recipes
  answer.machines = { total = total_m, working = working_m }
  if working_m > 0 then
    if not args.dry_run then
      storage.research_trigger_orders = orders or {}
      storage.research_trigger_orders[key] = {
        kind = "craft-fluid",
        fluid = fluid_name,
        required_amount = req_amount,
        target = first_machine,
        force = force.index,
      }
    end
    return report(args.dry_run and "ready" or "awaiting_craft", true, first_machine)
  end
  if total_m > 0 then return report("craft_stalled", false, first_machine) end
  return report("production_required", false)
end

function T.on_robot_mined(event)
  local robot = event.robot
  if not robot or not robot.valid then return end
  for _, order in pairs(storage.research_trigger_orders or {}) do
    if order.entity == event.entity and order.force == robot.force.index then
      order.mined_by_robot = true
      break
    end
  end
end

function T.mine_with_robots(args)
  local surface, force = util.surface(args.surface), util.force()
  local tech = force.technologies[args.tech]
  if not tech then error("未知科技: " .. tostring(args.tech)) end
  local orders = storage.research_trigger_orders
  local key = force.index .. ":" .. surface.index .. ":" .. tech.name
  local order = orders and orders[key]
  local trigger = util.try_get(tech.prototype, "research_trigger")
  local answer = {
    tech = tech.name,
    surface = surface.name,
    researched = tech.researched,
    trigger_type = trigger and trigger.type or nil,
  }
  local function report(state, ok, target)
    answer.state, answer.ok, answer.target = state, ok, target
    return answer
  end

  if tech.researched then
    local order_key = key
    if not order and orders then
      local suffix = ":" .. tech.name
      local slen = #suffix
      for _, k in ipairs(util.sorted_keys(orders)) do
        local candidate = orders[k]
        if candidate and candidate.force == force.index and string.sub(k, -slen) == suffix then
          order = candidate
          order_key = k
          break
        end
      end
    end
    if order and order.mined_by_robot then
      if order.entity and order.entity.valid then return report("awaiting_robot", true, order.target) end
      if not args.dry_run then orders[order_key] = nil end
      answer.mined_by_robot = true
      return report("triggered", true, order.target)
    end
    if order and (order.kind == "mine-resource" or order.kind == "build-entity"
      or order.kind == "craft-item" or order.kind == "craft-fluid") then
      local target = order.target
      if order.kind == "build-entity" then answer.built_by_ghost = true end
      if order.kind == "craft-item" and order.item then
        local ps, pt = total_item_produced(force, surface, order.item)
        answer.item = order.item
        answer.required_count = order.required_count
        answer.produced_surface = ps
        answer.produced_total = pt
      elseif order.kind == "craft-fluid" and order.fluid then
        local ps, pt = total_fluid_produced(force, surface, order.fluid)
        answer.fluid = order.fluid
        answer.required_amount = order.required_amount
        answer.produced_surface = ps
        answer.produced_total = pt
      end
      if not args.dry_run then orders[order_key] = nil end
      return report("triggered", true, target)
    end
    if order and not args.dry_run then orders[order_key] = nil end
    return report("already_researched", true)
  end

  if not trigger then
    answer.trigger = trigger
    return report("different_research_action_required", false)
  end

  local prerequisites = {}
  for name, prerequisite in pairs(tech.prerequisites) do
    if not prerequisite.researched then prerequisites[#prerequisites + 1] = name end
  end
  if #prerequisites > 0 or not tech.enabled then
    table.sort(prerequisites)
    answer.prerequisites = prerequisites
    answer.trigger = trigger_summary(trigger)
    return report("waiting_for_prerequisites", false)
  end

  if trigger.type == "build-entity" then
    return handle_build_entity_trigger(args, surface, force, tech, orders, answer, report, trigger)
  end
  if trigger.type == "craft-item" then
    return handle_craft_item_trigger(args, surface, force, tech, key, orders, answer, report, trigger)
  end
  if trigger.type == "craft-fluid" then
    return handle_craft_fluid_trigger(args, surface, force, tech, key, orders, answer, report, trigger)
  end
  if trigger.type == "create-space-platform" then
    local n_plat = 0
    for _, p in pairs(force.platforms or {}) do
      if p.valid then n_plat = n_plat + 1 end
    end
    answer.platforms = n_plat
    answer.trigger = trigger_summary(trigger)
    return report("platform_launch_required", false)
  end
  if trigger.type ~= "mine-entity" then
    answer.trigger = trigger_summary(trigger)
    return report("different_research_action_required", false)
  end

  local raw_entities = trigger.entities
  if not raw_entities then
    local single = extract_proto_name(trigger.entity)
    raw_entities = single and { single } or {}
  end
  local names, resources = {}, {}
  for _, name in ipairs(raw_entities) do
    local ename = extract_proto_name(name)
    local prototype = ename and prototypes.entity[ename] or nil
    if prototype and prototype.type == "resource" then
      resources[#resources + 1] = ename
    elseif prototype then
      names[#names + 1] = ename
    end
  end
  if #names == 0 then
    if #resources > 0 then
      return handle_resource_mine_trigger(args, surface, force, tech, key, orders, order, answer, report, resources)
    end
    answer.resources = resources
    return report("mining_machine_required", false)
  end

  answer.trigger_kind = "entity"
  if order then
    local entity = order.entity
    if entity and entity.valid and entity.to_be_deconstructed() then
      return report("awaiting_robot", true, order.target)
    end
    if not args.dry_run and not args.poll then orders[key] = nil end
    return report((entity and entity.valid) and "order_cancelled" or "removed_without_trigger", false, order.target)
  end
  if args.poll then return report("no_order", false) end

  local center = util.pos(args.center or { 0, 0 })
  local radius = math.max(1, math.min(tonumber(args.radius) or 384, 768))
  local entities = surface.find_entities_filtered {
    name = names,
    force = "neutral",
    area = { { center.x - radius, center.y - radius }, { center.x + radius, center.y + radius } },
  }
  local function distance(e)
    return (e.position.x - center.x) ^ 2 + (e.position.y - center.y) ^ 2
  end
  table.sort(entities, function(a, b)
    local da, db = distance(a), distance(b)
    if da ~= db then return da < db end
    if a.position.x ~= b.position.x then return a.position.x < b.position.x end
    if a.position.y ~= b.position.y then return a.position.y < b.position.y end
    return a.name < b.name
  end)

  local nearest
  for _, entity in ipairs(entities) do
    if distance(entity) <= radius ^ 2 and entity.minable
      and not is_protected(entity, args.protected or {}) then
      local target = { name = entity.name, position = entity.position }
      nearest = nearest or target
      if has_construction_robot(surface, force, entity.position) then
        if args.dry_run then return report("ready", true, target) end
        if entity.to_be_deconstructed() or entity.order_deconstruction(force) then
          storage.research_trigger_orders = orders or {}
          storage.research_trigger_orders[key] = {
            kind = "mine-entity",
            entity = entity,
            target = target,
            force = force.index,
          }
          return report("awaiting_robot", true, target)
        end
      end
    end
  end
  if nearest then return report("needs_construction_network", false, nearest) end
  return report("no_mineable_target", false)
end

local DEFAULT_VOLCANIC_ROCKS = {
  "big-volcanic-rock",
  "big-volcanic-rock-hot",
  "huge-volcanic-rock",
  "huge-volcanic-rock-hot",
}

function T.harvest_rocks(args)
  local surface, force = util.surface(args.surface), util.force()
  local names = args.names or DEFAULT_VOLCANIC_ROCKS
  local max_rocks = math.max(1, math.min(tonumber(args.max_rocks) or 45, 200))
  local radius = math.max(32, math.min(tonumber(args.radius) or 192, 512))
  local protected = args.protected or {}

  local ports = surface.find_entities_filtered { type = "roboport", force = force }
  local anchors = {}
  local seen_chests = {}
  local chests = {}
  local total_robots = 0
  local seen_nets = {}

  for _, rp in ipairs(ports) do
    if rp.valid then
      local net = rp.logistic_network
      if net and net.valid and net.all_construction_robots > 0 then
        anchors[#anchors + 1] = rp.position
        local nid = tostring(net)
        if not seen_nets[nid] then
          seen_nets[nid] = true
          total_robots = total_robots + net.all_construction_robots
          for _, st in ipairs(net.storages or {}) do
            if st.valid and st.name == "storage-chest" then
              local tx = math.floor(st.position.x)
              local ty = math.floor(st.position.y)
              local ckey = tx .. ":" .. ty
              if not seen_chests[ckey] then
                seen_chests[ckey] = true
                local inv = st.get_inventory(defines.inventory.chest)
                local has_item = 0
                if inv and args.item then
                  local contents = util.contents_to_map(inv.get_contents())
                  has_item = contents[args.item] or 0
                end
                chests[#chests + 1] = { x = tx, y = ty, item_count = has_item }
              end
            end
          end
        end
      end
    end
  end

  table.sort(chests, function(a, b)
    if a.x ~= b.x then return a.x < b.x end
    return a.y < b.y
  end)

  if #anchors == 0 then
    return { ok = false, surface = surface.name, reason = "needs_construction_network", chests = chests, robots = 0 }
  end

  local roboports = {}
  for _, pos in ipairs(anchors) do
    roboports[#roboports + 1] = { x = util.round(pos.x, 1), y = util.round(pos.y, 1) }
  end
  table.sort(roboports, function(a, b)
    if a.x ~= b.x then return a.x < b.x end
    return a.y < b.y
  end)

  local seen_rocks = {}
  local seen_outside = {}
  local cands = {}
  local outside = {}
  for _, anchor in ipairs(anchors) do
    local found = surface.find_entities_filtered {
      name = names,
      force = "neutral",
      area = { { anchor.x - radius, anchor.y - radius }, { anchor.x + radius, anchor.y + radius } },
    }
    for _, ent in ipairs(found) do
      if ent.valid and ent.minable and not is_protected(ent, protected) then
        local rkey = math.floor(ent.position.x * 4) .. ":" .. math.floor(ent.position.y * 4)
        local dx = ent.position.x - anchor.x
        local dy = ent.position.y - anchor.y
        local d2 = dx * dx + dy * dy
        if not seen_rocks[rkey] then
          if has_construction_robot(surface, force, ent.position) then
            seen_rocks[rkey] = true
            cands[#cands + 1] = { ent = ent, d2 = d2 }
          else
            local prev = seen_outside[rkey]
            if not prev then
              local rec = { x = util.round(ent.position.x, 1), y = util.round(ent.position.y, 1), d2 = d2 }
              seen_outside[rkey] = rec
              outside[#outside + 1] = rec
            elseif d2 < prev.d2 then
              prev.d2 = d2
            end
          end
        end
      end
    end
  end

  table.sort(cands, function(a, b)
    if a.d2 ~= b.d2 then return a.d2 < b.d2 end
    if a.ent.position.x ~= b.ent.position.x then return a.ent.position.x < b.ent.position.x end
    return a.ent.position.y < b.ent.position.y
  end)

  table.sort(outside, function(a, b)
    if a.d2 ~= b.d2 then return a.d2 < b.d2 end
    if a.x ~= b.x then return a.x < b.x end
    return a.y < b.y
  end)
  local outside_rocks = {}
  for i = 1, math.min(#outside, 120) do
    outside_rocks[i] = { x = outside[i].x, y = outside[i].y }
  end

  local ordered, already = 0, 0
  for _, item in ipairs(cands) do
    if ordered + already >= max_rocks then break end
    local ent = item.ent
    if ent.to_be_deconstructed() then
      already = already + 1
    elseif ent.order_deconstruction(force) then
      ordered = ordered + 1
    end
  end

  return {
    ok = true,
    surface = surface.name,
    ordered = ordered,
    already_ordered = already,
    available_rocks = #cands,
    chests = chests,
    robots = total_robots,
    roboports = roboports,
    outside_rocks = outside_rocks,
  }
end

T.satisfy = T.mine_with_robots

return T
