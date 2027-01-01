# Tool reference

The MCP server (`fai-mcp`) and the in-game agent (`fai agent`) expose the same tools. This page lists their
parameters. The full descriptions that models see are served by the tools themselves (`tools/list` over MCP).
Most tools take a free-form `spec` or `options` object whose fields depend on the chosen action; invalid
fields are rejected with a hint that names the allowed ones.

## `satisfy_research_trigger`

Complete or verify trigger technologies (mine, build, craft and similar triggers) without cheats.

| Parameter | Type | Required | Values |
|---|---|---|---|
| `tech` | string | yes |  |
| `radius` | integer |  |  |
| `wait_s` | integer |  |  |
| `dry_run` | boolean |  |  |

## `world_observe`

On Nauvis, `world_observe(scope="research_bottleneck")` includes a read-only `consumer_projection` for positive red or red-and-green pack demand. It uses the research report's required rates, including any adjustments for lab blocks. A single joint solve shares intermediate recipes. Output lists input demand by consuming recipe, whole assembler counts and installed assembly power for the current target and a scenario at twice that rate.

This is a reference build using assembling machine 1, no modules and supplied plates. Rates are per minute. Inputs at different stages overlap and must not be summed into a raw resource total. The forecast excludes labs, inserters, mining, smelting and unrelated loads. It is neither an incremental construction order nor a measurement of grid headroom. Check existing capacity and routes before building. No projection is included without positive demand or for other surfaces and pack sets. A solver error leaves the observed rates available.

Factory and planet observation: a dashboard of at most about 500 tokens, plus focused queries.

| Parameter | Type | Required | Values |
|---|---|---|---|
| `scope` | string |  | `dashboard`, `resources`, `audit`, `supply_points`, `map_tags`, `lane_spare`, `research_bottleneck`, `planet_status`, `hazard_status`, `surfaces`, `districts`, `capability` |
| `params` | null / object |  |  |

## `world_events`

Pull the debounced event queue (chat, build progress, shortages, attacks, research, hazards) and manage background tasks.

| Parameter | Type | Required | Values |
|---|---|---|---|
| `action` | string |  | `poll`, `summary`, `tasks`, `cancel_task`, `resume_refill`, `prioritize_task` |
| `max_events` | integer |  |  |
| `task_id` | null / string |  |  |

## `world_context`

Switch surface or district, list and create districts, and initialise a main bus.

| Parameter | Type | Required | Values |
|---|---|---|---|
| `action` | string | yes | `switch_surface`, `list_districts`, `create_district`, `switch_district`, `init_bus` |
| `surface` | null / string |  |  |
| `district` | null / string |  |  |
| `params` | null / object |  |  |

## `calc_ratio`

Pure calculation of machine counts, input rates, belt usage, module and beacon effects and power for a product and rate.

| Parameter | Type | Required | Values |
|---|---|---|---|
| `product` | string | yes |  |
| `rate` | number | yes |  |
| `machine_tier` | null / number / string |  |  |
| `belt_tier` | null / number |  |  |
| `modules` | string |  | `none`, `speed`, `prod`, `efficiency` |
| `beacons` | integer |  |  |

## `plan_factory`

Plan or build production, research, nuclear, power, malls, robot cells, quality upcycling, smelting, module and beacon blocks, and molten foundries.

| Parameter | Type | Required | Values |
|---|---|---|---|
| `goal_type` | string |  | `production`, `research`, `nuclear`, `mall`, `bot_cell`, `quality_upcycle`, `smelting`, `module`, `high_beacon`, `molten_foundry`, `power` |
| `spec` | null / object |  |  |

## `plan_logistics`

Logistics between districts: mining, mine checks, power links, supply ports, direct rail, rail stations and dispatch, robot networks and train status.

| Parameter | Type | Required | Values |
|---|---|---|---|
| `kind` | string | yes | `mining`, `check_mines`, `power_link`, `supply_ports`, `rail_direct`, `rail_station`, `rail_segment`, `rail_dispatch`, `robonet`, `trains_status`, `rail_network_status` |
| `spec` | null / object |  |  |

## `plan_terrain`

Level an area: landfill, foundations, and planet-specific flooring such as ice platforms and concrete on Aquilo.

| Parameter | Type | Required | Values |
|---|---|---|---|
| `area` | array | yes |  |
| `clear_cliffs` | boolean |  |  |
| `tile_item` | null / string |  |  |
| `build_mode` | null / string |  |  |

## `plan_defense`

Defense and hazard protection for every planet and for space platforms: plan, demolisher kill boxes, status, resupply, repair and maintenance.

| Parameter | Type | Required | Values |
|---|---|---|---|
| `action` | string |  | `plan`, `demolisher_killbox`, `status`, `resupply`, `repair`, `maintain` |
| `spec` | null / object |  |  |

## `evolve_factory`

Change existing builds through the contract ledger: research and factory upgrades, modules, beacons, gas sinks and meters.

| Parameter | Type | Required | Values |
|---|---|---|---|
| `action` | string | yes | `upgrade_research`, `plan_upgrade`, `upgrade_factory`, `plan_modules`, `fill_modules`, `plan_beacons`, `add_beacons`, `add_gas_sink`, `add_meters`, `electrify_smelting` |
| `spec` | null / object |  |  |

## `space_ops`

Space platforms and interplanetary logistics: plan and launch platforms, status, schedules, routes and quotas.

| Parameter | Type | Required | Values |
|---|---|---|---|
| `action` | string | yes | `plan_platform`, `launch_platform`, `status`, `set_schedule`, `setup_route`, `quotas`, `quota_add` |
| `spec` | null / object |  |  |

## `execute_plan`

Advance a plan by id through barriers and completion hooks; `options.action` also covers ghost status, trains, research, hooks, resuming and abandoning plans.

| Parameter | Type | Required | Values |
|---|---|---|---|
| `plan_id` | null / string |  |  |
| `options` | null / object |  |  |

## `bootstrap_starter`

Build a self-sufficient start from nothing without cheats, from power and red science up to planet bases.

| Parameter | Type | Required | Values |
|---|---|---|---|
| `stage` | string |  | `power`, `red_science`, `green_science`, `blue_science`, `rocket`, `platform`, `vulcanus`, `fulgora`, `gleba`, `aquilo` |
| `options` | null / object |  |  |

## `manage_engineers`

Player-authorised virtual engineers and single-character control; engineers are never spawned without the player asking.

| Parameter | Type | Required | Values |
|---|---|---|---|
| `action` | string |  | `status`, `configure`, `spawn`, `add`, `assign`, `remove`, `control_agent` |
| `spec` | null / object |  |  |

## `chat_player`

Send a short message to players in game chat: progress, shortages, site choices or a question.

| Parameter | Type | Required | Values |
|---|---|---|---|
| `message` | string | yes |  |
