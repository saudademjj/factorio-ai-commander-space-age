# Changelog

All notable changes to this project are documented here. The format follows
[Keep a Changelog](https://keepachangelog.com/en/1.1.0/).

## [Unreleased]

### Upgrading from 0.3.1

- Upgrade Commander and its bundled bridge together. Run `fai setup` or install `factorio_ai_bridge_0.2.10.zip` in the Factorio mods folder. Keep one bridge version installed. The Windows launcher and every multiplayer client must match the server.

### Added

- AI engineers now ignore transport belt movement by default. Change **AI engineer belt immunity** in startup settings to disable it. Existing engineers created with the ordinary character prototype adopt this behavior on respawn. Player characters are unchanged. Check `agent_status` for each engineer's `belt_immunity` flag.
- Nauvis production-science and utility-science districts now get their own planned sites. Ground is held for both once the orbital district has its site, and each site is checked again when its district is built. The cost of a site includes the belt that carries its science packs to the orbital bus. Blue-science, military and orbital sites are still chosen first, without regard to the late ones.
- `world_context(create_district)` takes an optional `width` and `depth`: the free tiles the automatic site must have east and south of the bus origin. When a plan does not fit its district, the error states both. On Vulcanus, once cliff explosives are available, a site with cliffs is accepted when no clear ground of that size is near.
- On Fulgora, `check_mines` checks whether the accumulators carry the factory through the day. Lightning strikes only around the night, so they feed the grid alone for about 115 of the 180 seconds of a day, and a factory that has outgrown them lost power every day without a word. The result now lists the load, the storage and the missing megawatts in `lightning_storage`. With repair and instant building, a lightning power station that closes the gap is built and joined to the grid of the factory, on free ground of the same island that no district has reserved. Without repair, or in another build mode, the row names the call that plans one.
- The Windows launcher accepts a Gemini or Claude API key as well as a DeepSeek one. Fill in one of the three fields, and the agent uses that provider's default model.

### Changed

- On Nauvis, gears and copper cable are made next to the machines that use them and handed over by inserters, instead of travelling on their own bus lanes. A plan keeps the shared lane for an item when any of its consumers cannot be fed this way. Modules that already stand are left as they are.
- A new district joins the power grid as soon as its modules stand, before its ore, water and crude oil lines are built. The link at the end of the plan stays as a fallback.
- An API key is no longer sent over plain `http://` to another machine, including one on your own network. The agent refuses to start with such an address. Use `https://`, or remove the key if the server does not need one. `localhost`, `127.0.0.0/8` and `::1` still accept `http://`.
- An empty `FAI_LLM_API_KEY` now clears the `api_key` in `config.toml`. It used to be ignored, so leave the variable unset if you want the key from the file.
- Out-of-range times in `config.toml` are now reported when it is loaded. `agent.timeout_s`, the `[rcon]` timeouts and `watch.poll_interval_s` must be above 0 and at most 2147483 seconds; `watch.missing_materials_rewake_s` may also be 0.

### Fixed

- On Fulgora, a lightning power station is now placed on the same island as the factory when there is room. It used to go to the nearest free spot, even across the oil sea where no power line could reach it.
- A row of casting foundries now delivers the rate it was planned for. All its inserters loaded one side of the output belt, which carries half of what the belt can, and there could be too few of them, so 19 copper cables per second came out as 15. The row now gets enough foundries, and those in its eastern half load the other side of the belt.
- Linking power grids on Fulgora no longer hides a failure. When a grid that lacks power cannot be joined to another one, or is too far away, the result says `separate_grids` with the reason, even if other grids were joined. Mining repair reports it as well.
- `check_mines` now notices a mine that is losing drills. It compared the ore of the whole field with the load, so a coal mine went from 15 to under 11 per second, as the drills at its edge ran dry, without a word. It now looks at the ore each drill can reach. A line that will fall short within two hours is listed in `low`, and repair adds the missing drills next to the ones still working. New mines report how long they hold their full rate as `full_rate_ticks`.
- The acid-steam power station on Vulcanus no longer runs out of calcite. Its use was put at a tenth of the real figure, so one drill was planned where three are needed. The station ran down the calcite on its belt, stopped, and could not start again, because its own drills had no power. Large stations also get a second neutralisation plant when one inserter cannot feed the first fast enough.
- Water fetched from behind the bus no longer takes the long way round without need. The planner looked only at the shore nearest in a straight line, and kept 192 tiles east of the bus clear even after the district had given up its room to grow. In a saved game, a pipe of 713 tiles with three pumps became one of 183 tiles without any. Shores that cannot be reached are also searched once instead of up to four times.
- Rows of electromagnetic plants, cryogenic plants and fluid-making chemical plants now get enough machines for their inserters. The count followed the recipe time alone, but an electromagnetic plant has room for only two feeding inserters. In a test game, one plant planned for 2 electronic circuits per second made 1.3. The plan now adds machines and says so in a warning.
- Ore is fetched by train when belts reach only a field that runs out early and a lasting one lies out of their reach, for example across the oil sea on Fulgora. This needs the railway techs, and the short field stays the last resort. Railways also prefer a field that lasts eight hours at the wanted rate. In a test game, scrap came from a field of 23 million instead of one of 200,000.
- The loading station of a railway on Fulgora gets as many accumulators as its drills and inserters need. It always had about a dozen, lost power and sent the train back almost empty. Its accumulators and poles also keep clear of cliffs and of the rail ramp, which is wider than its track.
- Trains carry solid goods faster. Stations use bulk inserters once they are unlocked, and both wagons unload onto both lanes of the belt instead of sharing one. When a train still cannot carry the wanted rate, the result gives the rate it reaches.
- A mine that needs more than one lane of its belt now has drills on both sides of it, where the field allows. A single row fills only the lane on its own side, so a mine planned for 25 scrap per second on a fast belt gave 15.
- A mine check with repair stops starting new extensions after five minutes, begins with the mines that run dry first and lists the rest in `repair_deferred` for the next check. On an old factory one check could run for almost 20 minutes and time out.
- Large recycling blocks deliver the planned rate. All recyclers dropped their products on one lane of the collection belt, so the last one in line could not unload and stood still. When one lane would fill up, half of them now use the other lane. Blocks that already stand keep their layout.
- A railway whose construction fails before its train is placed is taken down again, and the ore comes from the nearer field instead. The half-built line used to stop the whole plan until someone reconciled it. This applies to instant building only. A piece of elevated rail that passes over other buildings is left in place.
- A supply line that has run out of ore is fed by railway when belts reach no field that lasts. `check_mines` with repair could only extend it to another small field or give up, so a factory on Fulgora stopped once the scrap around it was gone. The railway leads to the same inlet, and the dry drills are removed only once it is built. If no railway can be built, the old belts are put back, the line is extended as before, and the result gives the reason in `rail_error`. This needs the railway techs and applies to instant building only. A line that other lines branch off from is still extended by belt. In a saved game, all 114 scrap drills had run dry and scrap flows again, most of it from a field of 11.9 million.
- Railways find a field more often. The search looks at the 48 nearest fields instead of 16 and tries up to 16 of them instead of three, because many islands on Fulgora are too small for a station. When none works, the result gives every reason for each field.
- Lightning power stations on Fulgora get twice as many accumulators. They were sized for 62 seconds without lightning, but the gap lasts about 115, so factories stood still for part of every day.
- Solar fields are sized for the sunlight and the day length of their planet. Every planet used to be planned like Nauvis, so a field on Vulcanus came out four times too large and often found no site, and one on Gleba gave half of what was asked. Away from Nauvis a large field is split into blocks of at most 54 x 36 tiles, which fit between cliffs and lava.
- Power plants that were built before their factory now all join its grid when the factory is finished. Only the nearest one was linked. The others stayed separate until something ran short of power, although planning already counted their output.
- A solar field that is built away from the factory now joins its power grid. Its substations cover 2 x 2 tiles and were not recognised as the new plant, so the grids counted as joined and the panels stood idle.
- Plans on Fulgora no longer choose recipes that need calcite when none is on hand. Utility science used to ask for calcite and iron ore from another planet, just to cast a few pipes.
- A power pole that stands where a new belt has to go is replaced by two poles, one on each side of the belt, when no single tile keeps the line connected. Placement used to give up there.
- When no shore on the near side of a bus can be piped to an inlet, for example because modules close it in, water is now taken from a shore behind the bus. Shore spots whose outlet lies inside a module are skipped.
- A planned ore field that is rich enough but too short for one mine with all its drills is now worked by several smaller mines. Planning used to give up on it. Site costs count one belt for each of those mines, and one for every 15 items per second.
- Checking how much ore is left no longer fails when one line draws on fields more than 256 tiles apart.
- The default OpenAI model is now `gpt-6-luna`, because OpenAI shuts down `gpt-4.1` on January 14, 2027. Requests to it turn reasoning off, which it needs for tool calls, and send the output limit as `max_completion_tokens`. Requests for other models are unchanged.
- The `bootstrap_starter` stage check counts buildings inside the stage's own district. It used to look only near the map origin, so a finished silo in a far district was reported as missing.
- Large replies from the game no longer fail when they are split next to a space, and a request that ends in `]` is quoted correctly.
- A warning on one planet no longer holds back or repeats the same warning on another. Events left over from a full batch wait for their normal delay instead of waking the agent at once, and a job that is still blocked keeps its wake-up when it is left over.
- `fai doctor` picks the newest mod ZIP by version number, so `0.2.10` counts as newer than `0.2.9`.
- The agent no longer repeats its last reply in game chat when it has already sent it with a tool. A message that never reached the game can be sent again, and one that may have arrived is not sent twice.

## [0.3.1] - 2026-12-23

This patch release replaces retired default models. The game mod is unchanged: it is still `factorio_ai_bridge` 0.2.8, so saves and servers need no change.

### Fixed

- The default models for Anthropic, Gemini and OpenRouter were retired or deprecated. They are now `claude-sonnet-5-6`, `gemini-3.8-flash` and `anthropic/claude-sonnet-5.6`.
- Requests to Anthropic no longer send `temperature`, which current Claude models reject. Thinking from earlier turns is no longer sent back to Claude, directly or through OpenRouter, because that fails once old history is trimmed. Refused and cut-off replies are reported and none of their tool calls run.

## [0.3.0] - 2026-12-23

This release brings joint planning of Nauvis districts, a compact red science start, electric smelting, and the repairs made while playing the first 14 of 16 Space Age campaign stages.

### Upgrading from 0.2.1

- Replace the program and the mod together. The mod is now `factorio_ai_bridge` 0.2.8, and the Windows launcher refuses to connect to a server that still runs 0.2.7. Run `fai setup`, or put `factorio_ai_bridge_0.2.8.zip` in the `mods` folder. Either way, delete any `factorio_ai_bridge_0.2.7.zip` left there. In multiplayer, every player needs the same mod version.
- Back up the save and the `server/` folder first.

### Added

- `evolve_factory(action='electrify_smelting')` rebuilds a burner smelting line as a one-column electric line in its own bus slot. The module keeps its id, x, bus taps and feeds, so no lane or other module moves. The line's own mines and belts come down unless another line still taps them; in that case only the part in the new module's way is removed. A new ore mine is then built for the new inlet: right away in instant mode, otherwise the reply names the follow-up call. Belts and inserters that stay where the old module had them are rebuilt empty in instant mode, so leftover coal cannot block the ore. Call it without `module_id` to list candidates; pass `apply=false` to preview. The new line starts without modules or beacons, as the burner line had. It checks power headroom, district bounds and registered corridors first.
- The `plan_upgrade` / `upgrade_factory` report lists smelting lines that still burn coal once electric furnaces are researched (`electrify`).
- Dashboard: `unfed` lists built lines whose ore or coal inlets have no supply; `blocked` lists lines whose output nobody takes. `pwr` reports `spare_mw` at full load, dry boilers (`nofuel`, `nofuel_at`), and a `pwr_fix` hint naming the tool calls that fix them.
- `set_research` no longer fails when a prerequisite chain does not fit the queue. It queues what fits, keeps the target as a research goal, and tops up the queue as research finishes. Techs that a `front` request pushes out of the queue become goals too. `research_status` reports `goals`.
- A red-science request on Nauvis of at most 0.5 packs per second, with no bus yet, builds a compact starter line next to the ore (`plan_factory` production `form="auto"`; `compact` or `bus` forces a form). Between jobs the agent refills it with coal and copper plate taken from real stock. `world_events` `cancel_task` with `refill:<plan>` stops the refills and `resume_refill` starts them again. `bootstrap_starter(stage="red_science", options={"prepare_only":true})` stops after power, research and the mall. `execute_plan` with `retire_starter` takes the starter down once the bus labs receive red packs.
- Nauvis blue-science, military and orbital districts are now planned together before the first of them is leased. Demand is forecast from the research, silo and depot inputs. Sites are ranked by material flow times distance, including detours around other planned districts, by the capacity of the oil field each district is assigned, and by width. The plan is kept in the ledger and checked again before each district is built. If it no longer holds, the planner tries a single-district plan, then the nearest valid origin, and records why.
- Before a district is reserved, its expansion is simulated with the same rule construction uses: the modules of every later batch must fit within the 64-tile detour limit around water and cliffs, and the bus lanes must not cross more than 4 tiles of open water before landfill.
- Nauvis districts keep a soft reserve to the east. Supply belts and pipes route around planned districts, and a reserve is released when nothing needs it any more.
- `plan_logistics` with `kind="check_mines"` checks the current district in detail and reports depleted or underperforming mines elsewhere. Set `spec.all=true` for a full check across districts. With `repair=true`, this also expands the repair scope.
- [`docs/LLM_PROVIDERS.md`](https://github.com/saudademjj/factorio-ai-commander-space-age/blob/main/docs/LLM_PROVIDERS.md) covers setup for each LLM provider, token limits and switching between providers (#22 by [suirindo](https://github.com/suirindo), #29).
- More unit tests for command-line argument parsing (#21 by [Aadithya-kl](https://github.com/Aadithya-kl)).
- `cargo run --example site_plan` scores Nauvis sites offline from a ledger and a chunk survey, without connecting to the game.

### Changed

- Freighters check supplies before departure and can borrow stock reserved for other ships parked at the same home planet.
- Smelting plans use electric furnaces by default once they are researched and the grid has headroom for them, counting requested modules and beacons. The plan warns when its electric furnaces need more power than is spare. The tech state is refreshed before planning.
- Both furnace columns of a smelting module can take ore and coal from one external inlet through a splitter, so one mine serves the module. Modules with beacons, heated rows, bus inputs, one column, or more input than one belt carries keep two inlets.
- Mining supply keeps a pocket in front of every unfed external inlet, so poles, belts and drills no longer block the inlets of neighbouring lines.
- While cliff explosives are locked, columns with cliffs count as taken when checking bus room.
- The research lab guard lets a plan through, with a warning, when an untapped science-pack lane already has enough spare for the new labs.
- New Nauvis steam plants are placed next to a coal field that lasts at least 50 hours at full load, or share an existing field that does, near the shore. Their link to the main grid is checked first, and their mining area is locked.
- Crude oil wells are picked by unmet demand and field capacity, from the field the district plan assigned. Wells inside another district's lease or reserve are never taken. When the assigned field runs short, the extra wells and the reason are recorded in the ledger.
- In character mode, the engineer checks the full recipe chain again after gathering construction materials, so wood burned as fuel no longer leaves it short.
- Nauvis district sites are priced by the surveyed terrain distance of each supply route times its lanes, plus a small term for the first power link. A coal, water or crude line that several inlets share is priced once. A district is only placed where its first link to the main grid stays within 400 tiles, and its solid ore comes from clusters that last 50 hours for the district's whole demand.
- On instant builds, inlets of one Nauvis district that take the same ore from one field tap the field's first belt through a splitter, when the branch is shorter than a new line and the belt carries the combined load. The first mine on a field gets drills for the district's whole demand of that ore, up to what its belt carries. A shared belt is upgraded as one piece, and mine checks count the load of every tap.
- Mines are built on the ore cluster the district plan assigned. Construction moves to another cluster only when the assigned one cannot last 50 hours or cannot be reached, and records why. When only one large mine does not fit, smaller mines that follow still use the assigned cluster.
- Steam plant coal fields and the coal that districts reserve now count against each other.
- New Nauvis mine feeds that would detour far around the bus compare the detour with a short crossing over dry bus lanes, in every build mode. The crossings move with the bus as it grows and are removed with the feed.
- Each pending Nauvis district is planned again with the current map, grid and consumers before it is leased. It moves only when the new site is at least 5% and 300 tiles cheaper, or when the old site is no longer valid, for example because its area was taken, its power link is out of reach, or its ore or oil falls short. A failed replan keeps the old site. Each decision is recorded as kept, switched or forced.
- Ore clusters are assigned per inlet group of a district, so inlets on different roots can use different nearby fields. Fields that buildings or other districts already occupy are left out before alternatives are ranked.
- Supply belts and pipes that run into a pending district search for a way around it within the district's box plus 32 tiles, and their route budget grows to match.
- New Nauvis steam plants look for a shore up to 288 tiles from their coal field, up from 144. Pending districts are only a soft preference for plant sites. When a plant takes a field inside one, that district is replanned before it is leased.
- Water and crude lines of Nauvis districts are priced by routing them in the order construction builds them. The same router, search budgets and tee rules are used, and later inlets tee into the network already laid. The shore search reaches 268 tiles past the surveyed grid to the west, north and south, so it also finds pumps outside that grid. The best candidates of each rank and one runner-up for each district with water are priced this way. A candidate is skipped only when even a lower bound, with every unpriced line at zero length, cannot win. Up to 4 threads do the routing, leaving one CPU free, and the result does not depend on the thread count. The plan history records the route estimate and the time of each phase.

### Fixed

- Repairs clear lab spoilage, drain surplus stone into lava on Vulcanus and unblock scrap recycling loops on Fulgora.
- Planning room checks no longer treat a pipeline that the program laid for another district as a wall: bus lanes jump it and modules go around it.
- Retrofitting an output meter reserves the tiles of existing supply buildings first, so a matching pole already in place no longer stops the retrofit. The mod's placement check can report which planned entities already exist.
- `space_ops` `plan_platform` stops before building anything when the silo's district cannot grow far enough for the supply lines, and names the next step.
- Silo logistic coverage goes by the silo's center, as the game does. A finished depot link that stops short of the silo is now continued instead of being reported as done.
- Demolishing a chemical cell also clears the manifold pipes that led only to it. A fluid port is no longer placed against a pipe that already stands there.
- `evolve_factory` belt upgrades include belts that only the ledger records, such as the coal feeds of power stations. Repair accepts the upgraded tier.
- The mod's demolition step for character-mode jobs no longer calls `table.deepcopy`, which the mod does not load at runtime, and keeps the job's area list intact for retries.

## [0.2.1] - 2026-12-06

- Add Linux x64 (`linux-x64.tar.gz`) and macOS arm64 (`macos-arm64.tar.gz`) prebuilt CLI and MCP packages to GitHub Releases alongside Windows x64 and the standalone mod zip.
- Strip release symbols (`strip = "symbols"`) and fill out `rust/Cargo.toml` package metadata.
- Reject explicit `--flag=value` syntax on boolean CLI flags in `core::argparse` instead of silently ignoring the value, with unit tests.
- Update `mod/factorio_ai_bridge/info.json` with an English description and `homepage` link for Factorio Mod Portal readiness.
- Add `docs/WINDOWS_LAUNCHER.zh-CN.md` (with all 24 UI labels verified against `window.rs`, contributed in #17) and align the English and Traditional Chinese launcher guides to the same exact labels.
- Add `docs/MCP_CLIENTS.md`, `docs/EXAMPLES.md`, `docs/TROUBLESHOOTING.md`, `CONTRIBUTING.zh-CN.md`, and `.devcontainer/devcontainer.json` for one-click GitHub Codespaces setup.
- Expand CI with macOS verification, Clippy checks, faster Windows dev builds (`lld-link`), and docs-only fast paths.

## [0.2.0] - 2026-12-05

First public version of the Rust implementation.

- Native `fai` CLI, MCP server (`fai-mcp`), in-game agent (`fai-agent`), RCON self-test (`fai-rcon`) and Windows
  launcher (`fai-launcher`).
- `factorio_ai_bridge` mod 0.2.7 for Factorio 2.1 and Space Age.
- 15 tools shared by MCP and the agent, covering observation, planning, logistics, terrain, defense, upgrades,
  space platforms and execution.
- Windows x64 package `factorio-ai-commander-space-age-<version>-windows-x64.zip`, built and published by the
  release workflow when a version tag is pushed.
- `docs/BENCHMARKS.md` and `bench/mcp-bench.sh`: startup time, memory and install size compared with the
  Python version, with steps to reproduce.

[Unreleased]: https://github.com/saudademjj/factorio-ai-commander-space-age/compare/v0.3.1...HEAD
[0.3.1]: https://github.com/saudademjj/factorio-ai-commander-space-age/compare/v0.3.0...v0.3.1
[0.3.0]: https://github.com/saudademjj/factorio-ai-commander-space-age/compare/v0.2.1...v0.3.0
[0.2.1]: https://github.com/saudademjj/factorio-ai-commander-space-age/compare/v0.2.0...v0.2.1
[0.2.0]: https://github.com/saudademjj/factorio-ai-commander-space-age/releases/tag/v0.2.0
