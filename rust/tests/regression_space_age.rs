//! Permanent Space Age offline regression suite.
//!
//! Captures the highest-impact historical bugs across S0–S8 in fast, deterministic,
//! self-contained Rust integration tests backed by compact JSON fixtures under
//! `rust/tests/fixtures/` (zero live Factorio / RCON dependency).

use fai::core::rcon::Bridge;
use fai::core::{BoxI, Json, Result, Settings, Tile};
use fai::execution::lane_selection::{lane_sources, starved_lanes};
use fai::execution::plan_supply::draft_ports;
use fai::geometry::bus_layout::{layout_diff, BusManager, FeedRec, TapRec};
use fai::geometry::solver::{solve, Assembler, SolveRequest};
use fai::geometry::templates::base::{
    add, check_power, make, underground_pairs, Entity, Layout, E, W,
};
use fai::geometry::templates::chemical::{self, ChemicalCell};
use fai::geometry::templates::fluids::{check_sa_fluids, role_fluid};
use fai::geometry::templates::platform::{
    check_platform, inserter_ends, overhang, platform_power, shattered_dreadnought_platform,
    HUB_HALF,
};
use fai::geometry::templates::production;
use fai::geometry::templates::sa_machines::{build_biochamber_row, build_cryogenic_row, SaSpec};
use fai::geometry::terrain_math::{cover_for_char, planet_terrain_plan, CONCRETE_ITEM, FILL_MAX};
use fai::logistics::mining::Supplier;
use fai::logistics::LogisticsContext;
use fai::perception::scanner::{is_site_free_ch, Grid, PerceptionEngine};
use fai::rules::gamedata::{bundled, bundled_space_age};
use fai::rules::tech::TechState;
use fai::world::plans::{Plan, PlanStep};
use fai::world::spatial::{CorridorLease, DistrictLease, ExternalPort};
use fai::world::{WorldSnapshot, WorldStore};
use indexmap::IndexMap;
use serde_json::json;
use std::collections::{BTreeMap, HashMap, HashSet};
use std::sync::{Arc, RwLock};

// ---------------------------------------------------------------------------
// Minimal in-memory Bridge for offline logistics routing tests
// ---------------------------------------------------------------------------

struct ChannelBridge {
    surface: String,
    channel_char: char,
    channel_cols: (i64, i64),
}

impl Bridge for ChannelBridge {
    fn call(&self, cmd: &str, args: Json) -> Result<Json> {
        match cmd {
            "get_config" => Ok(json!({
                "human_margin": 2,
                "build_mode": "instant",
                "free_materials": false,
                "allow_cheats": false,
            })),
            "read_map_tags" => Ok(json!({"tags": []})),
            "enemy_bases" => Ok(json!({"clusters": [], "points": []})),
            "demolisher_territories" => Ok(json!({"territories": []})),
            "scan_area" => {
                let area = args["area"].as_array().unwrap();
                let x0 = area[0][0].as_f64().unwrap().floor() as i64;
                let y0 = area[0][1].as_f64().unwrap().floor() as i64;
                let x1 = area[1][0].as_f64().unwrap().ceil() as i64;
                let y1 = area[1][1].as_f64().unwrap().ceil() as i64;
                let (c0, c1) = self.channel_cols;
                let rows: Vec<String> = (y0..y1)
                    .map(|_| {
                        (x0..x1)
                            .map(|x| {
                                if (c0..=c1).contains(&x) {
                                    self.channel_char
                                } else {
                                    '.'
                                }
                            })
                            .collect()
                    })
                    .collect();
                Ok(json!({
                    "surface": self.surface,
                    "x0": x0, "y0": y0,
                    "w": x1 - x0, "h": y1 - y0,
                    "rows": rows,
                    "belts": [],
                }))
            }
            _ => Ok(json!({})),
        }
    }
}

fn offline_context(surface: &str, bridge: Arc<dyn Bridge>) -> (LogisticsContext, std::path::PathBuf) {
    static SEQ: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
    let n = SEQ.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    let dir = std::env::temp_dir().join(format!(
        "fai-regression-sa-{}-{n}",
        std::process::id()
    ));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    let settings = Settings {
        surface: surface.to_string(),
        state_file: dir.join("base_state.json"),
        ..Default::default()
    };
    let store = WorldStore::new(&dir, surface);
    let settings = Arc::new(RwLock::new(settings));
    let perception = Arc::new(PerceptionEngine::new(
        settings.clone(),
        bridge,
        Some(bundled_space_age()),
        Some(TechState::everything()),
    ));
    let ctx = LogisticsContext::new(settings, perception, Some(store), None, None);
    (ctx, dir)
}

// ---------------------------------------------------------------------------
// 1. Bus layout: pipe/belt gaps, crossings, east growth, terrain boundaries
// ---------------------------------------------------------------------------

#[test]
fn bus_lane_gaps_trunk_gaps_and_pipe_crossing_preserve_bus_integrity() {
    let fx: Json = serde_json::from_str(include_str!("fixtures/bus_gaps_and_crossing.json")).unwrap();
    let data = bundled_space_age();
    let bfx = &fx["bus"];
    let lanes: Vec<String> = bfx["lanes"]
        .as_array()
        .unwrap()
        .iter()
        .map(|v| v.as_str().unwrap().to_string())
        .collect();
    let supply: IndexMap<String, f64> = lanes.iter().map(|i| (i.clone(), 15.0)).collect();
    let mut bus = BusManager::create(
        bfx["x0"].as_i64().unwrap(),
        bfx["b"].as_i64().unwrap(),
        &lanes,
        "transport-belt",
        6,
        4,
        "small-electric-pole",
        &supply,
        data.clone(),
        false,
    )
    .unwrap();
    bus.state.end_x = bfx["end_x"].as_i64().unwrap();

    // p10 regression: a per-lane gap on lane 1 at x=10 can coexist with a tap on lane 0 at x=10.
    let tap = &bfx["tap"];
    bus.state.taps.push(TapRec {
        lane: tap["lane"].as_i64().unwrap(),
        x: tap["x"].as_i64().unwrap(),
        module: tap["module"].as_str().unwrap().into(),
        port: tap["port"].as_str().unwrap().into(),
        rate: tap["rate"].as_f64().unwrap(),
        share_output: false,
    });
    let before = bus.bus_entities(&bus.state, true).unwrap();
    let lg = &bfx["lane_gap"];
    let lg_lane = lg["lane"].as_i64().unwrap();
    let lg_span = (
        lg["span"][0].as_i64().unwrap(),
        lg["span"][1].as_i64().unwrap(),
    );
    bus.state.lane_gaps.insert(lg_lane, vec![lg_span]);
    let after = bus.bus_entities(&bus.state, true).unwrap();
    let y1 = bus.state.geom().lane_row(lg_lane);
    let diff = layout_diff(&Layout::with_entities(before), &Layout::with_entities(after));
    assert_eq!(
        diff.add
            .iter()
            .map(|e| (e.x, e.y, e.ug.as_deref()))
            .collect::<Vec<_>>(),
        [(lg_span.0 - 1, y1, Some("input")), (lg_span.1 + 1, y1, Some("output"))]
    );
    assert_eq!(
        diff.remove.iter().map(Entity::tile).collect::<Vec<_>>(),
        [(lg_span.0 - 1, y1), (lg_span.0, y1), (lg_span.1 + 1, y1)]
    );

    // Trunk gap spanning columns [18, 20] opens underground tunnels on every lane.
    let tg = (
        bfx["trunk_gap"][0].as_i64().unwrap(),
        bfx["trunk_gap"][1].as_i64().unwrap(),
    );
    bus.state.gaps.push(tg);
    let ents = bus.bus_entities(&bus.state, true).unwrap();
    for lane in &bus.state.lanes {
        let row = bus.state.geom().lane_row(lane.index);
        for x in tg.0..=tg.1 {
            assert!(
                !ents.iter().any(|e| e.tile() == (x, row)),
                "lane {} should leave gap column {x} open",
                lane.index
            );
        }
    }

    // Pipe-to-ground north-south bus crossing at col 28 must validate with zero fluid/collision issues.
    let pcr = &bfx["pipe_crossing"];
    let col = pcr["col"].as_i64().unwrap();
    let crossing = bus
        .plan_pipe_crossing(
            col,
            pcr["id"].as_str().unwrap(),
            pcr["fluid"].as_str().unwrap(),
            None,
        )
        .unwrap()
        .expect("pipe crossing should fit in clear column");
    assert!(crossing
        .entities
        .iter()
        .any(|e| e.name == "pipe-to-ground" && e.x == col));
    bus.commit_crossing(crossing).unwrap();
    let report = bus.validate(&bus.state);
    assert!(
        report.collisions.is_empty() && report.issues.is_empty(),
        "collisions={:?} issues={:?}",
        report.collisions,
        report.issues
    );

    // Adding enough extra lanes past existing stub height must trigger crossing_stub_shortfalls
    // and plan_extend_crossing must extend the crossing cleanly.
    let shortfalls = bus.crossing_stub_shortfalls(&bus.state, 20);
    assert!(!shortfalls.is_empty());
    let target_stub = shortfalls[0]["target_stub"].as_i64().unwrap();
    let extended = bus
        .plan_extend_crossing(col, target_stub)
        .unwrap()
        .expect("pipe crossing should extend northward");
    assert!(extended.0.top.1 < bus.state.crossings[0].top.1);
    assert!(!extended.1.is_empty());
}

#[test]
fn district_east_growth_blocks_neighbor_collision_and_allows_traversable_pipe() {
    let fx: Json = serde_json::from_str(include_str!("fixtures/bus_gaps_and_crossing.json")).unwrap();
    let eg = &fx["district_east_growth"];
    let box_of = |key: &str| {
        let a = eg[key].as_array().unwrap();
        BoxI::new(
            a[0].as_i64().unwrap(),
            a[1].as_i64().unwrap(),
            a[2].as_i64().unwrap(),
            a[3].as_i64().unwrap(),
        )
    };
    let bounds = box_of("bounds");
    let neighbor = box_of("neighbor_blocking");
    let pipe_box = box_of("managed_pipe_corridor");

    let mut snap = WorldSnapshot::default();
    snap.spatial.districts.insert(
        "bus-main".into(),
        DistrictLease {
            district_id: "bus-main".into(),
            kind: "bus".into(),
            bounds: BoxI::new(bounds.x0, bounds.y0, 270, bounds.y1),
            ports: vec![],
            allow_internal_traversal: true,
            metadata: Default::default(),
        },
    );
    snap.spatial.districts.insert(
        "bus-east".into(),
        DistrictLease {
            district_id: "bus-east".into(),
            kind: "bus".into(),
            bounds: neighbor,
            ports: vec![],
            allow_internal_traversal: true,
            metadata: Default::default(),
        },
    );
    let check_set: HashSet<String> = ["bus-main".to_string()].into();
    let prev: HashMap<String, BoxI> = [("bus-main".to_string(), bounds)].into();
    // Growing east into another district's lease must be rejected.
    let err = snap
        .spatial_registry()
        .assert_no_overlap(&[], &[], None, Some(&check_set), None, &prev)
        .unwrap_err()
        .to_string();
    assert!(!err.is_empty());

    // Removing the neighbor and keeping only a managed pipe corridor inside the
    // traversable district must succeed when excluded as passable.
    snap.spatial.districts.shift_remove("bus-east");
    snap.spatial.corridors.insert(
        "cor:pipe:oil".into(),
        CorridorLease {
            corridor_id: "cor:pipe:oil".into(),
            kind: "pipe_trunk".into(),
            boxes: vec![pipe_box],
            metadata: Default::default(),
        },
    );
    let obstacles_ignoring_own_pipe = snap.spatial_registry().query_obstacles(
        None,
        &["bus-main".into()],
        &["cor:pipe:oil".into()],
        true,
        true,
    );
    assert!(obstacles_ignoring_own_pipe.is_empty());
    let obstacles_with_foreign_pipe =
        snap.spatial_registry()
            .query_obstacles(None, &["bus-main".into()], &[], true, true);
    assert!(obstacles_with_foreign_pipe
        .iter()
        .any(|b| b.overlaps(&BoxI::new(bounds.x1, bounds.y0, 270, bounds.y1))));
}

#[test]
fn terrain_wetland_vs_lava_boundaries_and_fill_limits() {
    let fx: Json = serde_json::from_str(include_str!("fixtures/bus_gaps_and_crossing.json")).unwrap();
    let td = &fx["terrain_detour"];
    let puddle_c0 = td["wetland_puddle_cols"][0].as_i64().unwrap();
    let puddle_c1 = td["wetland_puddle_cols"][1].as_i64().unwrap();
    let lava_c0 = td["lava_sea_cols"][0].as_i64().unwrap();
    let lava_c1 = td["lava_sea_cols"][1].as_i64().unwrap();

    // Small wetland puddle on Gleba needs landfill (not foundation).
    let wetland: BTreeMap<Tile, char> = (puddle_c0..puddle_c1).map(|x| ((x, 8), 'W')).collect();
    let wet_plan = planet_terrain_plan("gleba", &wetland, &[], CONCRETE_ITEM, false).unwrap();
    assert_eq!(wet_plan["bom"], json!({"landfill": puddle_c1 - puddle_c0}));

    // Wide lava sea on Vulcanus requires late-game foundation and exceeds a 64-tile detour.
    let lava: BTreeMap<Tile, char> = (lava_c0..lava_c1).map(|x| ((x, 8), 'L')).collect();
    assert!(lava_c1 - lava_c0 > 64);
    let lava_plan = planet_terrain_plan("vulcanus", &lava, &[], CONCRETE_ITEM, false).unwrap();
    assert_eq!(lava_plan["bom"], json!({"foundation": lava_c1 - lava_c0}));

    // Exceeding FILL_MAX is caught cleanly by tile counts.
    const {
        assert!(FILL_MAX == 4000);
    }
    assert!(lava_plan["bom"]["foundation"].as_i64().unwrap() < FILL_MAX);
}

// ---------------------------------------------------------------------------
// 2. Cross-district lane selection, underground direction & chemical ports
// ---------------------------------------------------------------------------

#[test]
fn cross_district_lane_selection_underground_direction_and_chemical_supply_ports() {
    let data = bundled_space_age();
    let mut src_bus = BusManager::create(
        0,
        0,
        &["chemical-science-pack".into()],
        "fast-transport-belt",
        6,
        4,
        "medium-electric-pole",
        &IndexMap::from([("chemical-science-pack".into(), 0.5)]),
        data.clone(),
        false,
    )
    .unwrap();
    src_bus.state.end_x = 30;
    // Mark source lane as produced (not west-imported) with a live feed at fc=12 so it qualifies as a donor.
    src_bus.state.lanes[0].from_west = false;
    src_bus.state.lanes[0].fc = 12;
    src_bus.state.feeds.push(FeedRec {
        lane: 0,
        c: 12,
        module: "p1:chem-sci".into(),
        port: "out".into(),
        rate: 0.5,
    });

    let mut dst_bus = BusManager::create(
        100,
        0,
        &["chemical-science-pack".into()],
        "fast-transport-belt",
        6,
        4,
        "medium-electric-pole",
        &IndexMap::from([("chemical-science-pack".into(), 0.0)]),
        data.clone(),
        false,
    )
    .unwrap();
    dst_bus.state.end_x = 130;
    dst_bus.state.taps.push(TapRec {
        lane: 0,
        x: 112,
        module: "p2:labs".into(),
        port: "chemical-science-pack".into(),
        rate: 0.25,
        share_output: false,
    });

    let mut snap = WorldSnapshot {
        active_district: "bus-target".into(),
        ..Default::default()
    };
    snap.district_data.insert(
        "bus-source".into(),
        json!({"bus_state": src_bus.to_value()}),
    );
    snap.district_data.insert(
        "bus-target".into(),
        json!({"bus_state": dst_bus.to_value()}),
    );
    snap.spatial.districts.insert(
        "bus-source".into(),
        DistrictLease {
            district_id: "bus-source".into(),
            kind: "bus".into(),
            bounds: BoxI::new(-12, -36, 40, 60),
            ports: vec![],
            allow_internal_traversal: true,
            metadata: Default::default(),
        },
    );
    let head = (99, dst_bus.state.geom().lane_row(0));
    let mut meta = fai::core::Map::new();
    meta.insert("from_west".into(), json!(true));
    meta.insert("lane_index".into(), json!(0));
    meta.insert("internal_tile".into(), json!([head.0, head.1]));
    snap.spatial.districts.insert(
        "bus-target".into(),
        DistrictLease {
            district_id: "bus-target".into(),
            kind: "bus".into(),
            bounds: BoxI::new(88, -36, 328, 60),
            ports: vec![ExternalPort {
                port_id: "port:bus-target:lane0".into(),
                district_id: "bus-target".into(),
                kind: "belt".into(),
                direction: "E".into(),
                flow: "in".into(),
                resource: "chemical-science-pack".into(),
                tile: head,
                edge: "W".into(),
                rate: 0.25,
                connected_by: None,
                metadata: meta,
            }],
            allow_internal_traversal: true,
            metadata: Default::default(),
        },
    );

    let starved = starved_lanes(&snap, Some("chemical-science-pack"), None);
    assert_eq!(starved.len(), 1);
    assert_eq!(starved[0].district_id, "bus-target");
    assert_eq!(starved[0].goal, head);

    let sources = lane_sources(&snap, data.clone(), "chemical-science-pack", "bus-target");
    assert_eq!(sources.len(), 1);
    assert_eq!(sources[0].district_id, "bus-source");
    assert!((sources[0].spare - 0.5).abs() < 1e-6);

    // Underground belt pair verification: matching input->output passes; two inputs or reversed
    // direction must be flagged by underground_pairs.
    let ug_in = make(&data, "fast-underground-belt", 50, 0, E)
        .unwrap()
        .ug_kind("input");
    let ug_out_ok = make(&data, "fast-underground-belt", 54, 0, E)
        .unwrap()
        .ug_kind("output");
    let (pairs_ok, issues_ok) =
        underground_pairs(&Layout::with_entities(vec![ug_in.clone(), ug_out_ok]), &data);
    assert_eq!(pairs_ok.len(), 1);
    assert!(issues_ok.is_empty(), "{issues_ok:?}");

    let ug_wrong_end = make(&data, "fast-underground-belt", 54, 0, E)
        .unwrap()
        .ug_kind("input");
    let (_, issues_bad_end) = underground_pairs(
        &Layout::with_entities(vec![ug_in.clone(), ug_wrong_end]),
        &data,
    );
    assert!(
        !issues_bad_end.is_empty(),
        "two underground inputs facing east must report an unpaired issue"
    );

    let ug_wrong_dir = make(&data, "fast-underground-belt", 54, 0, W)
        .unwrap()
        .ug_kind("output");
    let (_, issues_bad_dir) =
        underground_pairs(&Layout::with_entities(vec![ug_in, ug_wrong_dir]), &data);
    assert!(
        !issues_bad_dir.is_empty(),
        "opposite-direction underground output must not pair with east input"
    );

    // Colon-containing chemical port names (e.g. `in:coal`) must match recorded supply IDs
    // without triggering duplicate mining steps.
    let mut plan = Plan::new("p7", "plastic-bar", 1.0);
    let mut cell = PlanStep::new("s3", "chemical_cell", "plastic-bar");
    cell.status = "done".into();
    cell.item = Some("plastic-bar".into());
    cell.params.insert(
        "_ports".into(),
        json!([
            {"port": "in:coal", "items": ["coal"], "at": [12, 4]},
            {"port": "in:tungsten-ore", "items": ["tungsten-ore"], "at": [16, 4]}
        ]),
    );
    plan.steps.push(cell);
    let raw: HashSet<String> = ["coal", "tungsten-ore"]
        .into_iter()
        .map(str::to_owned)
        .collect();
    let recorded: HashSet<String> = ["p7:s3:in:coal".into()].into();
    let (_, draft) = draft_ports(
        &plan,
        &raw,
        &recorded,
        "fast-transport-belt",
        "fast-underground-belt",
        "medium-electric-pole",
    )
    .unwrap();
    assert_eq!(draft.already_supplied, vec!["p7:s3:in:coal"]);
    assert_eq!(draft.added.len(), 1);
}

// ---------------------------------------------------------------------------
// 3. S4 Vulcanus: fluid assemblers, chemical solid outputs, lava tunnel limit
// ---------------------------------------------------------------------------

#[test]
fn s4_vulcanus_fluid_cells_for_tungsten_carbide_and_carbon() {
    let fx: Json =
        serde_json::from_str(include_str!("fixtures/s4_vulcanus_lava_and_fluid.json")).unwrap();
    let data = bundled_space_age();

    for entry in fx["fluid_cells"].as_array().unwrap() {
        let recipe_name = entry["recipe"].as_str().unwrap();
        let machine = entry["machine"].as_str().unwrap();
        let expected_fluid = entry["expected_fluid_in"].as_str().unwrap();
        let expected_solid = entry["expected_solid_out"].as_str().unwrap();

        let recipe = &data.recipes[recipe_name];
        let spec = ChemicalCell {
            recipe: recipe_name.into(),
            machine: machine.into(),
            inputs: recipe
                .ingredients
                .iter()
                .map(|a| (a.name.clone(), a.amount * 0.2))
                .collect(),
            outputs: recipe
                .products
                .iter()
                .map(|a| (a.name.clone(), a.amount * 0.2))
                .collect(),
            belt: "fast-transport-belt".into(),
            inserter: "fast-inserter".into(),
            pole: "medium-electric-pole".into(),
            modules: vec![],
        };
        let layout = chemical::build(&spec, &data)
            .unwrap_or_else(|e| panic!("{recipe_name} ({machine}): {e}"));
        assert!(layout.collisions().is_empty(), "{recipe_name}");
        assert!(
            check_sa_fluids(&layout.entities, &data, true)
                .issues
                .is_empty(),
            "{recipe_name}"
        );
        let power = check_power(&layout, &data, &[]);
        assert!(power.ok(), "{recipe_name}: {power:?}");

        let fluid_port = layout
            .ports
            .iter()
            .find(|p| p.kind == "in" && p.items == vec![expected_fluid])
            .unwrap_or_else(|| panic!("{recipe_name}: missing fluid input port {expected_fluid}"));
        assert!(fluid_port.external);
        assert!(!layout.occupied(fluid_port.outside()));

        let solid_out = layout
            .ports
            .iter()
            .find(|p| p.kind == "out" && p.items == vec![expected_solid])
            .unwrap_or_else(|| panic!("{recipe_name}: missing solid output port {expected_solid}"));
        assert!(!solid_out.external);
        assert_eq!(solid_out.y, 0);

        // Must attach cleanly onto a bus with solid inputs fed from lanes.
        let solid_inputs: Vec<String> = recipe
            .ingredients
            .iter()
            .filter(|a| a.kind == "item")
            .map(|a| a.name.clone())
            .collect();
        let supply: IndexMap<String, f64> =
            solid_inputs.iter().map(|i| (i.clone(), 15.0)).collect();
        let mut bus = BusManager::create(
            0,
            0,
            &solid_inputs,
            "fast-transport-belt",
            6,
            4,
            "medium-electric-pole",
            &supply,
            data.clone(),
            true,
        )
        .unwrap();
        let placed = bus
            .add_module(&layout, Some(recipe_name), "chemical_cell", None)
            .unwrap();
        assert!(placed.report.ok(), "{recipe_name}: {:?}", placed.report);
        assert!(placed
            .new_lanes
            .iter()
            .any(|l| l.item == expected_solid));
    }

    // Vulcanus acid power supports both early steam-engine+solar startup and steam-turbine mode.
    for (steam_engine, startup_solar) in [(true, true), (false, false)] {
        let layout = production::layout(
            "vulcanus_acid_power",
            &json!({
                "target_mw": 12.0,
                "belt": "fast-transport-belt",
                "inserter": "fast-inserter",
                "pole": "medium-electric-pole",
                "acid_steam_engine": steam_engine,
                "acid_startup_solar": startup_solar,
            }),
            &data,
        )
        .unwrap();
        assert!(layout.collisions().is_empty());
        assert!(check_power(&layout, &data, &[]).ok());
        assert_eq!(layout.count().contains_key("solar-panel"), startup_solar);
        assert_eq!(layout.count().contains_key("steam-engine"), steam_engine);
    }
}

#[test]
fn s4_vulcanus_underground_belt_cannot_tunnel_under_lava_but_can_under_water() {
    let fx: Json =
        serde_json::from_str(include_str!("fixtures/s4_vulcanus_lava_and_fluid.json")).unwrap();
    let start: Tile = serde_json::from_value(fx["lava_channel"]["start"].clone()).unwrap();
    let goal: Tile = serde_json::from_value(fx["lava_channel"]["goal"].clone()).unwrap();

    // Water channel across columns 6..=8: underground belt CAN tunnel across.
    let water_bridge = Arc::new(ChannelBridge {
        surface: "nauvis".into(),
        channel_char: '~',
        channel_cols: (6, 8),
    });
    let (w_ctx, w_dir) = offline_context("nauvis", water_bridge);
    let w_sup = Supplier::new(w_ctx).unwrap();
    let w_route = w_sup
        .route_smart(
            "transport-belt",
            start,
            E,
            goal,
            E,
            &[],
            &Default::default(),
            None,
            true,
        )
        .expect("underground belt must tunnel across 3-wide water channel");
    assert!(w_route.iter().any(|e| e.name == "underground-belt"));
    let _ = std::fs::remove_dir_all(&w_dir);

    // Lava channel across columns 6..=8 on Vulcanus: underground belts MUST NOT tunnel under lava.
    let lava_bridge = Arc::new(ChannelBridge {
        surface: "vulcanus".into(),
        channel_char: 'L',
        channel_cols: (6, 8),
    });
    let (l_ctx, l_dir) = offline_context("vulcanus", lava_bridge);
    let l_sup = Supplier::new(l_ctx).unwrap();
    let l_result = l_sup.route_smart(
        "transport-belt",
        start,
        E,
        goal,
        E,
        &[],
        &Default::default(),
        None,
        true,
    );
    assert!(
        l_result.is_err(),
        "underground belt must be blocked by lava channel on Vulcanus"
    );
    let _ = std::fs::remove_dir_all(&l_dir);
}

// ---------------------------------------------------------------------------
// 4. S5 Fulgora: dry island avoids foundation loop + recycler pole coverage
// ---------------------------------------------------------------------------

#[test]
fn s5_fulgora_dry_island_avoids_foundation_loop_and_recycler_has_full_power() {
    let fx: Json =
        serde_json::from_str(include_str!("fixtures/s5_fulgora_island_and_recycler.json")).unwrap();
    let data = bundled_space_age();
    let ig = &fx["island_grid"];
    let rows = ig["rows"].as_array().unwrap();
    let w = rows[0].as_str().unwrap().len() as i64;
    let h = rows.len() as i64;
    let x0 = ig["x0"].as_i64().unwrap();
    let y0 = ig["y0"].as_i64().unwrap();
    let mut grid = Grid::new(x0, y0, x0 + w, y0 + h);
    grid.put_chunk(x0, y0, rows);

    // Dry island interior must be 100% buildable without requesting foundation tech.
    let dry = ig["dry_box"].as_array().unwrap();
    let mut dry_map = BTreeMap::new();
    for y in dry[1].as_i64().unwrap()..dry[3].as_i64().unwrap() {
        for x in dry[0].as_i64().unwrap()..dry[2].as_i64().unwrap() {
            assert!(
                is_site_free_ch(grid.at((x, y))),
                "dry island tile ({x},{y}) should be free"
            );
            dry_map.insert((x, y), grid.at_char((x, y)));
        }
    }
    let dry_plan = planet_terrain_plan("fulgora", &dry_map, &[], CONCRETE_ITEM, false).unwrap();
    assert!(
        dry_plan["bom"].as_object().unwrap().is_empty(),
        "dry Fulgora island must not trigger foundation BOM: {}",
        dry_plan["bom"]
    );

    // Touching oil ocean ('O' / 'D') DOES require foundation (confirming why dry-island siting matters).
    let oil_t: Tile = serde_json::from_value(ig["oil_tile"].clone()).unwrap();
    let deep_t: Tile = serde_json::from_value(ig["deep_oil_tile"].clone()).unwrap();
    assert_eq!(
        cover_for_char(grid.at_char(oil_t), "fulgora", CONCRETE_ITEM).unwrap(),
        (Some("foundation".into()), None)
    );
    assert_eq!(
        cover_for_char(grid.at_char(deep_t), "fulgora", CONCRETE_ITEM).unwrap(),
        (Some("foundation".into()), None)
    );

    // Scrap recycler must power all internal recyclers/inserters and bridge to the bus power spine.
    let recycler = production::layout("sa_scrap_recycler", &fx["recycler_spec"], &data).unwrap();
    assert!(recycler.collisions().is_empty(), "{:?}", recycler.collisions());
    let local_power = check_power(&recycler, &data, &[]);
    assert!(local_power.ok(), "recycler power broken: {local_power:?}");
    assert!(
        recycler
            .entities
            .iter()
            .any(|e| e.name == "medium-electric-pole" && e.tile() == (2, 0)),
        "recycler must keep bus-facing pole at (2, 0) to link to bus power spine"
    );

    let mut bus = BusManager::create(
        0,
        0,
        &[],
        "fast-transport-belt",
        6,
        4,
        "medium-electric-pole",
        &IndexMap::new(),
        data.clone(),
        true,
    )
    .unwrap();
    let placed = bus
        .add_module(&recycler, Some("p5:recycler"), "sa_scrap_recycler", None)
        .unwrap();
    assert!(placed.report.ok(), "bus recycler report: {:?}", placed.report);
    assert_eq!(placed.report.power.components, 1);
    assert!(placed.report.power.unpowered.is_empty());

    // Lightning power template on Fulgora must also validate cleanly.
    let lightning = production::layout(
        "fulgora_lightning_power",
        &json!({
            "target_mw": 10.0,
            "use_collector": true,
            "belt": "fast-transport-belt",
            "inserter": "fast-inserter",
            "pole": "medium-electric-pole"
        }),
        &data,
    )
    .unwrap();
    assert!(lightning.collisions().is_empty());
    assert!(check_power(&lightning, &data, &[]).ok());
    assert!(lightning.count().get("lightning-collector").copied().unwrap_or(0) >= 1);
}

// ---------------------------------------------------------------------------
// 5. S6 Gleba: pentapod-egg self-loop, seed return, farm & biochamber layouts
// ---------------------------------------------------------------------------

#[test]
fn s6_gleba_pentapod_egg_self_loop_and_seed_return_layouts() {
    let fx: Json = serde_json::from_str(include_str!("fixtures/s6_gleba_bio_and_seeds.json")).unwrap();
    let data = bundled_space_age();

    // Pentapod-egg recipe must be a net-positive catalyst self-loop.
    let egg_name = fx["self_loop_recipe"].as_str().unwrap();
    let egg_recipe = &data.recipes[egg_name];
    assert!(
        egg_recipe.catalyst_out.contains_key(egg_name),
        "pentapod-egg must mark catalyst_out for self-loop seeding"
    );
    assert!(
        egg_recipe.net(0.0).get(egg_name).copied().unwrap_or(0.0) > 0.0,
        "pentapod-egg recipe must produce net positive eggs"
    );

    // Gleba agricultural-science-pack solves cleanly with pentapod-egg + bioflux + fruit processing.
    let mut req = SolveRequest::new(
        fx["science_target"].as_str().unwrap(),
        fx["science_rate"].as_f64().unwrap(),
    );
    req.surface = Some("gleba".into());
    req.assembler = Assembler::Name("assembling-machine-2".into());
    let solved = solve(&req, &data).unwrap();
    for expected in [
        "pentapod-egg",
        "bioflux",
        "yumako-processing",
        "jellynut-processing",
        "agricultural-science-pack",
    ] {
        let step = solved
            .step(expected)
            .unwrap_or_else(|| panic!("Gleba science solution missing step {expected}"));
        assert_eq!(step.machine, "biochamber", "{expected}");
    }

    // Both farms and single-machine biochamber fruit processors validate with seed return + spoilage purge.
    for entry in fx["crops"].as_array().unwrap() {
        let crop = entry["crop"].as_str().unwrap();
        let recipe = entry["recipe"].as_str().unwrap();
        let seed = entry["seed"].as_str().unwrap();
        let pulp = entry["pulp"].as_str().unwrap();

        let farm = production::layout(
            "sa_ag_farm",
            &json!({
                "crop": crop,
                "towers": 2,
                "belt": "fast-transport-belt",
                "inserter": "fast-inserter",
                "pole": "medium-electric-pole",
                "compact": false,
                "aquilo_heat": false
            }),
            &data,
        )
        .unwrap();
        assert!(farm.collisions().is_empty(), "farm {crop}");
        assert!(check_power(&farm, &data, &[]).ok(), "farm {crop}");
        assert!(farm
            .ports
            .iter()
            .any(|p| p.name == "in_seed" && p.external && p.items == vec![seed]));
        assert!(farm
            .ports
            .iter()
            .any(|p| p.name == "out" && !p.external && p.items == vec![crop]));
        assert!(farm
            .ports
            .iter()
            .any(|p| p.name == "out_spoilage" && p.external && p.items == vec!["spoilage"]));
        assert!(farm
            .entities
            .iter()
            .any(|e| e.spoil_priority.as_deref() == Some("spoiled-first")));

        let mut bio_spec = SaSpec::new(recipe);
        bio_spec.machines = 1;
        bio_spec.rate = 0.5;
        bio_spec.target = Some(pulp.into());
        let bio = build_biochamber_row(&bio_spec, &data).unwrap();
        assert!(bio.collisions().is_empty(), "bio {recipe}");
        assert!(check_power(&bio, &data, &[]).ok(), "bio {recipe}");
        let seed_port = bio
            .ports
            .iter()
            .find(|p| p.name == "out_seed")
            .unwrap_or_else(|| panic!("{recipe} missing out_seed port"));
        assert!(seed_port.external);
        assert_eq!(seed_port.items, vec![seed]);
        assert!(!bio.occupied(seed_port.outside()));
        assert!(bio
            .ports
            .iter()
            .any(|p| p.name == "out" && p.items == vec![pulp]));
        assert!(bio
            .ports
            .iter()
            .any(|p| p.name == "in_nutrients" && p.items == vec!["nutrients"]));

        // End-to-end bus placement of farm + fruit processor.
        let mut bus = BusManager::create(
            0,
            0,
            &["nutrients".into()],
            "fast-transport-belt",
            6,
            4,
            "medium-electric-pole",
            &IndexMap::from([("nutrients".into(), 5.0)]),
            data.clone(),
            true,
        )
        .unwrap();
        let pf = bus
            .add_module(&farm, Some(&format!("farm-{crop}")), "sa_ag_farm", None)
            .unwrap();
        assert!(pf.report.ok());
        let pb = bus
            .add_module(&bio, Some(&format!("bio-{crop}")), "sa_biochamber", None)
            .unwrap();
        assert!(pb.report.ok());
    }
}

// ---------------------------------------------------------------------------
// 6. S7 Aquilo: cryo plant, oil balance, heating tower & heat-pipe templates
// ---------------------------------------------------------------------------

#[test]
fn s7_aquilo_cryogenic_solver_oil_balance_and_heat_templates() {
    let fx: Json = serde_json::from_str(include_str!("fixtures/s7_aquilo_cryo_and_heat.json")).unwrap();
    let data = bundled_space_age();

    // Solver on Aquilo with local ammonia solid-fuel recipe must solve cryogenic science
    // with zero heavy-oil byproduct overflow.
    let mut req = SolveRequest::new(
        fx["science_target"].as_str().unwrap(),
        fx["science_rate"].as_f64().unwrap(),
    );
    req.surface = Some("aquilo".into());
    req.assembler = Assembler::Name("assembling-machine-2".into());
    req.recipe_overrides.insert(
        "solid-fuel".into(),
        fx["local_fuel_recipe"].as_str().unwrap().into(),
    );
    let solved = solve(&req, &data).unwrap();
    assert!(solved.step("solid-fuel-from-ammonia").is_some());
    assert_eq!(
        solved.step("cryogenic-science-pack").unwrap().machine,
        "cryogenic-plant"
    );
    let heavy_oil_net: f64 = solved
        .steps
        .iter()
        .map(|s| {
            s.outputs.get("heavy-oil").copied().unwrap_or(0.0)
                - s.inputs.get("heavy-oil").copied().unwrap_or(0.0)
        })
        .sum();
    assert!(
        heavy_oil_net.abs() < 1e-6,
        "Aquilo cryogenic chain has unbalanced heavy-oil: {heavy_oil_net}"
    );

    // Cryogenic plant templates with aquilo_heat=true: zero collisions, connected power,
    // clean SA fluids, single connected heat-pipe network, zero unheated freezing entities.
    for recipe in fx["cryo_recipes"].as_array().unwrap() {
        let recipe = recipe.as_str().unwrap();
        let mut spec = SaSpec::new(recipe);
        spec.machines = 2;
        spec.rate = 0.5;
        spec.aquilo_heat = true;
        let lay = build_cryogenic_row(&spec, &data)
            .unwrap_or_else(|e| panic!("cryo {recipe}: {e}"));
        assert!(lay.collisions().is_empty(), "{recipe}: {:?}", lay.collisions());
        assert!(check_power(&lay, &data, &[]).ok(), "{recipe}");
        assert!(
            check_sa_fluids(&lay.entities, &data, true)
                .issues
                .is_empty(),
            "{recipe}"
        );
        assert_eq!(lay.info["unheated"], json!(0), "{recipe}");
        assert_eq!(lay.info["heat_components"], json!(1), "{recipe}");
        assert!(lay.info["heat_pipes"].as_u64().unwrap_or(0) > 0, "{recipe}");
    }

    // Heating tower power and fusion power with aquilo_heat=true must heat every entity
    // with one connected heat-pipe network and clean power/ports.
    for (kind, mw_key) in [
        ("heating_tower_power", "heating_tower_mw"),
        ("fusion_power", "fusion_mw"),
    ] {
        let lay = production::layout(
            kind,
            &json!({
                "target_mw": fx[mw_key].as_f64().unwrap(),
                "aquilo_heat": true,
                "belt": "fast-transport-belt",
                "inserter": "fast-inserter",
                "pole": "medium-electric-pole"
            }),
            &data,
        )
        .unwrap_or_else(|e| panic!("{kind}: {e}"));
        assert!(lay.collisions().is_empty(), "{kind}: {:?}", lay.collisions());
        assert!(check_power(&lay, &data, &[]).ok(), "{kind}");
        assert!(lay.ports.iter().all(|p| !lay.occupied(p.outside())), "{kind}");
        assert_eq!(lay.info["unheated"], json!(0), "{kind}");
        assert_eq!(lay.info["heat_components"], json!(1), "{kind}");
    }

    // Aquilo terrain rules: ammoniacal ocean ('I') needs ice-platform + concrete; meltable ice ('M')
    // needs concrete; stone-brick is strictly forbidden on Aquilo meltable ice.
    let amm_tile: Tile = serde_json::from_value(fx["terrain_samples"]["ammoniacal_tile"].clone()).unwrap();
    let ice_tile: Tile = serde_json::from_value(fx["terrain_samples"]["meltable_ice_tile"].clone()).unwrap();
    let tiles = BTreeMap::from([(amm_tile, 'I'), (ice_tile, 'M')]);
    let plan = planet_terrain_plan("aquilo", &tiles, &[], CONCRETE_ITEM, false).unwrap();
    assert_eq!(plan["bom"], json!({"concrete": 2, "ice-platform": 1}));
    assert!(planet_terrain_plan("aquilo", &tiles, &[], "stone-brick", false).is_err());
}

// ---------------------------------------------------------------------------
// 7. S8 shattered_dreadnought: strict turret targets, fusion cold-start, geometry
// ---------------------------------------------------------------------------

#[test]
fn s8_shattered_dreadnought_strict_invariants() {
    let fx: Json = serde_json::from_str(include_str!("fixtures/s8_dreadnought_contract.json")).unwrap();
    let data = bundled_space_age();
    let layout = shattered_dreadnought_platform(&data).unwrap();
    assert_eq!(layout.name, fx["layout"].as_str().unwrap());
    assert_eq!(layout.route_tier, fx["route_tier"].as_str().unwrap());

    // Full built-in platform validation must pass with zero errors.
    let errs = check_platform(&layout, &data);
    assert!(errs.is_empty(), "check_platform failed: {errs:?}");

    // Independent strict entity overlap & hub clearance check.
    let mut occupied: HashMap<Tile, String> = HashMap::new();
    for e in &layout.entities {
        for t in e.tiles() {
            assert!(
                !(-HUB_HALF <= t.0 && t.0 < HUB_HALF && -HUB_HALF <= t.1 && t.1 < HUB_HALF),
                "entity {}@{},{} overlaps hub at {:?}",
                e.name,
                e.x,
                e.y,
                t
            );
            if let Some(prev) = occupied.insert(t, format!("{}@{},{}", e.name, e.x, e.y)) {
                panic!("entity overlap at {:?}: {} vs {}", t, prev, e.name);
            }
        }
    }

    // Collector overhang tiles must be off-foundation AND 3-tile grab zone ahead must be void.
    let tile_set: HashSet<Tile> = layout.tiles.iter().copied().collect();
    let collectors: Vec<_> = layout
        .entities
        .iter()
        .filter(|e| e.name == "asteroid-collector")
        .collect();
    assert_eq!(collectors.len(), fx["collectors"].as_u64().unwrap() as usize);
    for col in collectors {
        let oh = overhang(col);
        assert!(!oh.is_empty());
        for edge in oh {
            assert!(
                !tile_set.contains(&edge),
                "collector overhang {:?} must not have foundation",
                edge
            );
            for step in 1..=3 {
                let ahead = add(edge, col.d, step);
                assert!(
                    !tile_set.contains(&ahead),
                    "collector grab clearance {:?} must stay empty",
                    ahead
                );
            }
        }
    }

    let ghosts = layout.ghost_spec();
    let ents = ghosts["entities"].as_array().unwrap();

    // Tight-centerline 9 bow/midship/mid-stern rocket turrets target medium-* only to keep the rocket swath narrow
    // and avoid wasting rockets on big-* asteroids covered by the 11 forward/flank railguns; stern (2,72)
    // prioritizes medium-* first and big-* second (iu=true) to back up huge-only stern railguns.
    let rockets: Vec<_> = ents.iter().filter(|e| e["n"] == "rocket-turret").collect();
    assert_eq!(rockets.len(), fx["rocket_turret_count"].as_u64().unwrap() as usize);
    for rt in rockets {
        assert_eq!(rt["iu"], json!(true));
        let ry = rt["y"].as_f64().unwrap();
        let expected = if ry >= 70.0 { &fx["rocket_targets"] } else { &fx["rocket_medium_targets"] };
        assert_eq!(&rt["pt"], expected);
    }

    // 13 railguns: 11 bow/shoulder/flank railguns target huge+big; 2 stern railguns (-13,77 W & 10,77 E)
    // target huge-only (iu=true) to conserve railgun shells.
    let railguns: Vec<_> = ents.iter().filter(|e| e["n"] == "railgun-turret").collect();
    assert_eq!(railguns.len(), fx["railgun_turret_count"].as_u64().unwrap() as usize);
    for rg in railguns {
        assert_eq!(rg["iu"], json!(true));
        let ry = rg["y"].as_f64().unwrap();
        let expected = if ry > 70.0 {
            &fx["railgun_huge_targets"]
        } else {
            &fx["railgun_targets"]
        };
        assert_eq!(&rg["pt"], expected);
    }

    // 13 small-only gun turrets (iu=true) conserve uranium/firearm mags against small asteroids.
    let guns: Vec<_> = ents.iter().filter(|e| e["n"] == "gun-turret").collect();
    assert_eq!(guns.len(), fx["gun_turret_count"].as_u64().unwrap() as usize);
    for gt in guns {
        assert_eq!(gt["pt"], fx["gun_targets"]);
        assert_eq!(gt["iu"], json!(true));
    }

    // Fusion cold-start: solar panels, startup accumulators, barrel unbarreling, coolant loop,
    // propellant buffers, cargo bill, and deep-space throttle limit.
    let fs = &fx["fusion_startup"];
    let mut counts: BTreeMap<String, i64> = BTreeMap::new();
    for e in &layout.entities {
        *counts.entry(e.name.clone()).or_insert(0) += 1;
    }
    assert_eq!(counts["solar-panel"], fs["solar_panels"].as_i64().unwrap());
    assert_eq!(counts["accumulator"], fs["accumulators"].as_i64().unwrap());
    assert_eq!(counts["fusion-reactor"], 1);
    assert_eq!(
        counts["fusion-generator"],
        fs["fusion_generators"].as_i64().unwrap()
    );
    assert_eq!(counts["thruster"], fx["thrusters"].as_i64().unwrap());
    assert!(layout.entities.iter().any(|e| {
        e.name == "assembling-machine-2"
            && e.recipe.as_deref() == fs["unbarrel_recipe"].as_str()
    }));
    assert!(layout.entities.iter().any(|e| {
        e.name == "cryogenic-plant" && e.recipe.as_deref() == fs["cooling_recipe"].as_str()
    }));
    assert!(layout.entities.iter().any(|e| {
        e.name == "pipe" && role_fluid(e).as_deref() == Some("fluoroketone-cold")
    }));
    assert!(layout.entities.iter().any(|e| {
        e.name == "pipe" && role_fluid(e).as_deref() == Some("fluoroketone-hot")
    }));

    assert_eq!(
        ghosts["fusion_startup"]["accumulators"].as_array().unwrap().len(),
        fs["accumulators"].as_u64().unwrap() as usize
    );
    assert_eq!(
        ghosts["fusion_startup"]["fuel_tanks"].as_array().unwrap().len(),
        fs["propellant_buffers"].as_u64().unwrap() as usize
    );
    assert_eq!(ghosts["throttle"]["limit_km_s"], fx["speed_limit_km_s"]);

    let bill = layout.bill();
    assert_eq!(
        bill["fluoroketone-cold-barrel"],
        fs["bill_coolant_barrels"].as_i64().unwrap()
    );
    assert_eq!(
        bill["fusion-power-cell"],
        fs["bill_fusion_cells"].as_i64().unwrap()
    );
    assert_eq!(
        bill["repair-pack"],
        fs["bill_repair_packs"].as_i64().unwrap()
    );
    assert!(ghosts["throttle"]["combinators"].is_object());
    assert!(ghosts["fusion_startup"]["cell_inserter"].is_array());
    assert!(ghosts["fusion_startup"]["charge_sensor"].is_array());

    // Three chunk dumpers throwing excess chunks into space void.
    let dumpers: Vec<_> = layout.entities.iter().filter(|e| e.role == "dump").collect();
    assert_eq!(dumpers.len(), fx["chunk_dumpers"].as_u64().unwrap() as usize);
    for dumper in dumpers {
        let (_, drop_tile) = inserter_ends(dumper);
        assert!(!tile_set.contains(&drop_tile));
    }

    // Power generation at solar-system-edge must cover full platform draw via fusion generators.
    let (draw_kw, gen_kw) = platform_power(&layout, "solar-system-edge");
    assert!(
        gen_kw >= draw_kw,
        "deep-space power deficit: gen={gen_kw} < draw={draw_kw}"
    );
}

// ---------------------------------------------------------------------------
// 8. Victory tech path (`rust/tests/fixtures/victory-path.json`) integrity & DAG
// ---------------------------------------------------------------------------

#[test]
fn victory_path_json_is_complete_and_topologically_valid() {
    let path = concat!(
        env!("CARGO_MANIFEST_DIR"),
        "/tests/fixtures/victory-path.json"
    );
    let raw = std::fs::read_to_string(path)
        .unwrap_or_else(|e| panic!("failed to read {path}: {e}"));
    let vp: Json = serde_json::from_str(&raw).unwrap();

    assert_eq!(vp["target"], json!("stellar-discovery-solar-system-edge"));
    let remaining = vp["remaining_in_order"].as_array().unwrap();
    assert!(!remaining.is_empty());

    let mut seen: HashMap<String, usize> = HashMap::new();
    for (idx, item) in remaining.iter().enumerate() {
        let name = item["tech"].as_str().unwrap();
        assert!(
            seen.insert(name.to_string(), idx).is_none(),
            "duplicate technology in victory-path.json: {name}"
        );
        let has_unit = item["unit"].is_object();
        let has_trigger = item["trigger"].is_object();
        assert!(
            has_unit ^ has_trigger,
            "tech {name} must specify exactly one of unit or trigger"
        );
        if has_unit {
            let unit = &item["unit"];
            assert!(unit["count"].as_u64().unwrap_or(0) > 0, "{name}");
            assert!(unit["time"].as_f64().unwrap_or(0.0) > 0.0, "{name}");
            assert!(
                !unit["ingredients"].as_object().unwrap().is_empty(),
                "{name}"
            );
        } else {
            assert!(
                item["trigger"]["type"]
                    .as_str()
                    .is_some_and(|t| !t.is_empty()),
                "{name}"
            );
        }
    }

    assert!(
        seen.contains_key("construction-robotics"),
        "victory-path.json must include construction-robotics"
    );
    assert_eq!(
        remaining.last().unwrap()["tech"],
        json!("stellar-discovery-solar-system-edge"),
        "victory-path.json must end at stellar-discovery-solar-system-edge"
    );

    // Topological validity: no prerequisite in remaining_in_order may appear at or after its dependent.
    for (idx, item) in remaining.iter().enumerate() {
        let name = item["tech"].as_str().unwrap();
        for prereq in item["prerequisites"].as_array().unwrap() {
            let pre = prereq.as_str().unwrap();
            if let Some(&pre_idx) = seen.get(pre) {
                assert!(
                    pre_idx < idx,
                    "topological violation in victory-path.json: {name} (#{idx}) depends on {pre} (#{pre_idx})"
                );
            }
        }
    }

    // `pack_left` must match the exact sum of science pack requirements across `remaining_in_order`.
    let mut computed: BTreeMap<String, u64> = BTreeMap::new();
    for item in remaining {
        if let Some(unit) = item["unit"].as_object() {
            let count = unit["count"].as_u64().unwrap();
            for (pack, mult) in unit["ingredients"].as_object().unwrap() {
                *computed.entry(pack.clone()).or_default() += count * mult.as_u64().unwrap();
            }
        }
    }
    let expected_packs: BTreeMap<String, u64> = vp["pack_left"]
        .as_object()
        .unwrap()
        .iter()
        .map(|(k, v)| (k.clone(), v.as_u64().unwrap()))
        .collect();
    assert_eq!(computed, expected_packs);

    // Sanity check bundled baseline data loads cleanly alongside Space Age data.
    assert!(!bundled().recipes.is_empty());
}
