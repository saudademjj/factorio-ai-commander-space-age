# `@ai` prompt cookbook

Practical prompts for in-game chat (`@ai ...`) and MCP clients, organized by progression stage. All tool names match [docs/TOOLS.md](TOOLS.md).

## Before sending build prompts

- **Pick your build mode**: in *Settings -> Mod settings -> Map -> Default build mode* (or `build_mode` in `server/config.toml`), choose `ghost` to review blueprints before building, or `character` to let the AI engineer gather and build without cheats.
- **Protect player areas**: check `fai-human-margin` in map settings (tiles kept clear around player entities), and place `[NO_AI]` map tags on zones the AI should never touch or `[AI_ZONE]` tags where you want it to build.
- **Mark existing supply lines**: drop a `[TAP:iron-plate]` or `[TAP:copper-plate]` map tag next to a belt or chest so new production lines tap into it instead of building from scratch.

---

## Early game (Nauvis starter)

### 1. Bootstrap steam power and basic smelting

```text
@ai bootstrap starter power and stone furnace smelting for iron and copper
```

- **Check beforehand**: make sure coal, iron ore, copper ore, and water are visible on the map near spawn. In `character` mode, the engineer can mine and hand-craft starter drills and furnaces (`bootstrap_starter` with `stage: "power"`).

### 2. First red and green science

```text
@ai build 30/min red science and 30/min green science, keep clear of my starter mall
```

- **Check beforehand**: verify iron and copper plate output is enough (ask `@ai check ratios for 30/min red and green science` first to run `calc_ratio` without placing anything). Start with `ghost` mode if you want to preview the footprint.

For a small first line beside the ore, before there is a main bus, say so in the request:

```text
@ai build a compact 30/min red science line
```

![Time-lapse of a compact red science line being built beside an iron ore field, then running at normal speed](assets/compact-red-science.webp)

Without "compact", the same request may produce a larger line fed from a main bus.

### 3. Complete a trigger technology without cheats

```text
@ai satisfy the trigger for steam-power research without cheats
```

- **Check beforehand**: use this in *Space Age* / Factorio 2.1 when a technology requires mining, crafting, or building a specific item (`satisfy_research_trigger`).

---

## Mid game (main bus, oil, rails, defense)

### 4. Initialize a main bus and expand electronics

```text
@ai initialize a main bus going east from my smelters, then build 90/min green circuits tapped from the bus
```

- **Check beforehand**: clear trees or cliffs along the planned direction or let the AI run `plan_terrain` first. Mark existing plate belts with `[TAP:iron-plate]` and `[TAP:copper-plate]` so `world_context` (`init_bus`) and `plan_factory` connect cleanly.

### 5. Oil processing and blue science

```text
@ai set up basic oil processing, sulfur, plastic, and 30/min blue science
```

- **Check beforehand**: confirm crude oil patches are explored and reachable (`world_observe` with `scope: "resources"`), and check whether pumpjacks and chemical plants are unlocked.

### 6. Rail outpost and mining supply

```text
@ai check which mines are running low, then build an iron mining outpost and rail station to feed the main smelter
```

- **Check beforehand**: confirm rails, train stops, signals, and locomotives are unlocked and available in supply chests (in `character` mode) or roboport coverage (in `ghost` mode). Uses `plan_logistics` (`check_mines`, `mining`, `rail_station`, `rail_dispatch`).

### 7. Perimeter defense

```text
@ai audit our base perimeter and build a turret wall along the north border
```

- **Check beforehand**: check ammo supply or laser turret power headroom first (`world_observe` with `scope: "audit"` and `plan_defense` with `action: "plan"`).

---

## Space Age planets and space platforms

### 8. Plan and launch a space platform

```text
@ai plan a starter space science platform and launch it from Nauvis
```

- **Check beforehand**: make sure a rocket silo, space platform starter pack, and launch materials are stocked (`space_ops` with `action: "plan_platform"` and `action: "launch_platform"`).

### 9. Vulcanus molten metal foundry

```text
@ai switch context to vulcanus, check demolisher territory, and build a molten iron and copper foundry line
```

- **Check beforehand**: confirm the surface is unlocked and landing pad supplies are present. The agent switches surfaces via `world_context` (`switch_surface`), checks hazards via `world_observe` (`hazard_status`), and plans via `plan_factory` (`molten_foundry`). For clearing territory, ask `@ai prepare a demolisher killbox` (`plan_defense` with `action: "demolisher_killbox"`).

### 10. Fulgora scrap recycling and quality loop

```text
@ai switch to fulgora, build a scrap recycling and sorting line with lightning protection
```

- **Check beforehand**: confirm lightning rods/collectors are available and mark safe build islands with `[AI_ZONE]` so `plan_defense` and `plan_factory` stay inside powered islands.
- **Later on**: when scrap or power runs short, ask for a mine check with repair (`plan_logistics` with `kind: "check_mines"`). In `instant` mode it builds a railway for a line that ran dry when belts reach no lasting field, and a lightning power station when the factory has outgrown its accumulators. In other modes it only reports the missing storage.

### 11. Gleba bio-processing

```text
@ai switch to gleba and bootstrap bioflux and agricultural science with spoilage handling
```

- **Check beforehand**: confirm yumako and jellynut patches are scouted and set `build_mode` to `ghost` if you want to inspect belt loops before turning on nutrients (`bootstrap_starter` with `stage: "gleba"`).

### 12. Aquilo heated outpost

```text
@ai switch to aquilo, level the build area with ice platforms and concrete, and bootstrap heated power
```

- **Check beforehand**: verify ice platforms, concrete, heat pipes, and heating towers are stocked on the landing pad (`plan_terrain` + `bootstrap_starter` with `stage: "aquilo"`).

---

## Inspection, upgrades, and recovery

### 13. Find production or research bottlenecks

```text
@ai check why research is stalled and inspect belt spare capacity
```

- **What it runs**: read-only `world_observe` (`research_bottleneck`, `lane_spare`, `audit`) and `world_events` (`summary`). Safe in any build mode.

### 14. Upgrade an existing line with modules and beacons

```text
@ai upgrade my red circuit line to assembling-machine-3 and add productivity modules
```

- **Check beforehand**: confirm power capacity and module stock; runs through the contract ledger via `evolve_factory` (`upgrade_factory`, `fill_modules`).

### 15. Check active jobs or cancel a stuck background task

```text
@ai show active build tasks and pause or cancel the stalled mining job
```

- **What it runs**: `world_events` (`tasks`, `cancel_task`) and `execute_plan`. You can also type `/fai-status` directly in game chat for an instant status check without calling the LLM.

### 16. Abandon an unfinished plan cleanly

```text
@ai abandon plan <plan_id> and leave already built machines in place
```

- **What it runs**: calls `execute_plan` with `plan_id` and `options: { "action": "abandon_plan" }`. Already constructed entities remain untouched in the world while the ledger releases the unfinished plan.
