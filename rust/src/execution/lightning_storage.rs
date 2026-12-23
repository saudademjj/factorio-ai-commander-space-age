//! Fulgora runs on lightning, and lightning strikes only around the night. Accumulators carry
//! the grid through the rest of the day, so a factory that has outgrown them goes dark every
//! day. This check compares the load of a factory grid with its accumulators and adds more.

use super::{district, plan_run, planning, power};
use crate::core::{taskctl::checkpoint, BuildMode, Json, JsonExt, Result, Tile};
use crate::geometry::templates::sa_power::{ACC_J, LIGHTNING_GAP_S, MW_PER_ACC};
use crate::logistics::LogisticsContext;
use crate::world::{PlanRecord, PlanStep};
use serde_json::json;
use std::{
    collections::{HashMap, HashSet},
    sync::{Mutex, OnceLock},
    time::Instant,
};

/// Marks the power step of a plan that nobody asked for. A later check finds the plan in the
/// ledger, also after a restart: it finishes the plan or sees that the plant feeds nobody. The
/// site search leaves reserved ground and ore alone for such a step.
pub(super) const UNASKED: &str = "_unasked";

/// A district without room for a power station is not searched again for this long.
const RETRY_S: u64 = 3600;

/// Districts where no station could be built, by state directory, surface and id.
fn failures() -> &'static Mutex<HashMap<String, Instant>> {
    static C: OnceLock<Mutex<HashMap<String, Instant>>> = OnceLock::new();
    C.get_or_init(Default::default)
}

/// Size (MW) of the lightning plant that has to be added, or None while the accumulators last.
fn missing_mw(load_w: f64, storage_j: f64) -> Option<f64> {
    if storage_j >= load_w * LIGHTNING_GAP_S {
        return None;
    }
    // The plant template puts one accumulator to every MW_PER_ACC.
    let carried = storage_j / ACC_J * MW_PER_ACC;
    Some(((load_w / 1e6 - carried) * 10.0 - 1e-6).ceil() / 10.0)
}

fn round(x: f64) -> f64 {
    (x * 10.0).round() / 10.0
}

struct FactoryGrid {
    id: i64,
    load_w: f64,
    storage_j: f64,
}

/// The grid that most poles of this district's bus stand on.
fn factory_grid(ctx: &LogisticsContext) -> Result<Option<FactoryGrid>> {
    let data = ctx.data();
    let bus: HashSet<Tile> = ctx
        .bus_entities(None)
        .iter()
        .filter(|e| data.poles.contains_key(&e.name))
        .map(|e| e.tile())
        .collect();
    if bus.is_empty() {
        return Ok(None);
    }
    let surface = ctx.surface();
    let view = ctx.bridge().call("pole_networks", json!({"surface": surface}))?;
    let on_bus = |net: &Json| power::all_network_poles(net).into_iter().filter(|&at| power::is_anchor(&bus, at)).count();
    let Some(id) = view
        .list_of("networks")
        .iter()
        .map(|net| (on_bus(net), net))
        .filter(|(count, _)| *count > 0)
        .max_by_key(|(count, _)| *count)
        .and_then(|(_, net)| net["id"].as_i64())
    else {
        return Ok(None);
    };
    let flow = ctx.bridge().call("power_flow", json!({"surface": surface, "storage": id}))?;
    // An older mod does not report the load and the storage.
    Ok(flow.list_of("networks").iter().find(|net| net["id"] == id).and_then(|net| {
        Some(FactoryGrid { id, load_w: net["lightning_load_w"].as_f64()?, storage_j: net["storage_j"].as_f64()? })
    }))
}

fn finished(step: &PlanStep) -> bool {
    matches!(step.status.as_str(), "done" | "skipped")
}

/// The plants that earlier checks asked for on this surface.
fn unasked_plans(ctx: &LogisticsContext) -> Result<Vec<PlanRecord>> {
    let marked = |step: &PlanStep| step.params.get(UNASKED) == Some(&json!(true));
    let plans = district::store(ctx)?.plans(Some(&ctx.surface()))?;
    Ok(plans.into_values().filter(|r| r.status != "abandoned" && r.plan.steps.iter().any(marked)).collect())
}

/// Whether one of these plants stands on a grid without a single consumer.
fn feeds_nobody(ctx: &LogisticsContext, plans: &[PlanRecord]) -> Result<bool> {
    let poles: HashSet<Tile> = plans
        .iter()
        .flat_map(|record| &record.plan.steps)
        .filter_map(|step| serde_json::from_value::<Vec<Tile>>(step.params.get("_anchors")?.clone()).ok())
        .flatten()
        .collect();
    if poles.is_empty() {
        return Ok(false);
    }
    let view = ctx.bridge().call("pole_networks", json!({"surface": ctx.surface()}))?;
    Ok(view.list_of("networks").iter().any(|net| {
        net.i64_or("consumers", 0) == 0 && power::all_network_poles(net).into_iter().any(|at| power::is_anchor(&poles, at))
    }))
}

/// Measure the grid again after a change and say whether the factory gets through the day now.
fn verdict(ctx: &LogisticsContext, mut out: Json, before: &FactoryGrid) -> Result<Json> {
    let now = factory_grid(ctx)?.map_or(0.0, |grid| grid.storage_j);
    out["storage_mj"] = json!(round(now / 1e6));
    // The reading of the load may start anew when two grids become one.
    let enough = missing_mw(before.load_w, now).is_none();
    out["ok"] = json!(enough);
    if !enough {
        out["reason"] = json!(if now > before.storage_j { "已接上，但蓄电池还不够，下次检查再补" } else { "电站没有接上工厂的电网" });
    }
    Ok(out)
}

fn failure_key(ctx: &LogisticsContext) -> String {
    let root = ctx.store.as_ref().map(|s| s.state_root.to_string_lossy().to_string()).unwrap_or_default();
    format!("{root}|{}|{}", ctx.surface(), ctx.active_district_id())
}

/// Carry out a plan of this check, a new one or one that an earlier check left unfinished.
fn carry_out(ctx: &LogisticsContext, record: PlanRecord, mode: &str, mut out: Json, before: &FactoryGrid) -> Result<Json> {
    let owner = ctx.with_district(&record.plan.district_id);
    let id = record.plan_id.clone();
    out["plan"] = json!(id);
    let options = plan_run::Options { mode: BuildMode::parse(mode), max_steps: 8, wait: true, timeout: 120.0 };
    let run = match plan_run::run_locked(&owner, record, options) {
        Err(err) if err.is_rcon() => return Err(err),
        Err(err) => {
            // A cancelled call says nothing about the site.
            checkpoint()?;
            json!({"results": [{"reason": err.to_string()}]})
        }
        Ok(run) => run,
    };
    // The plant may stand although a later part of the run failed.
    if plan_run::record(&owner, &id)?.plan.steps.iter().all(finished) {
        let mut out = verdict(ctx, out, before)?;
        if out["ok"] != true {
            out["power_link"] = run["power_link"].clone();
        }
        return Ok(out);
    }
    failures().lock().unwrap().insert(failure_key(&owner), Instant::now());
    out["ok"] = json!(false);
    out["reason"] = run.list_of("results").iter().rev().find_map(|row| row.get("reason").cloned()).unwrap_or(json!("电站没有建成"));
    match plan_run::abandon_locked(&owner, &id) {
        Err(err) if err.is_rcon() => return Err(err),
        // The next check takes the plan up again.
        Err(err) => out["in_progress"] = json!(err.to_string()),
        Ok(_) => {}
    }
    Ok(out)
}

/// Check the grid of the active district; None when there is nothing to report. With `repair`
/// in instant mode a lightning plant that closes the gap is built next to the factory.
/// The caller holds the game mutation lock when it asks for a repair.
pub(super) fn check(ctx: &LogisticsContext, repair: bool, mode: &str) -> Result<Option<Json>> {
    if crate::rules::surface_ctx::canonical_planet(&ctx.surface()) != "fulgora" {
        return Ok(None);
    }
    let Some(grid) = factory_grid(ctx)? else { return Ok(None) };
    let Some(mw) = missing_mw(grid.load_w, grid.storage_j) else { return Ok(None) };
    let mut out = json!({"district": ctx.active_district_id(), "net": grid.id, "load_mw": round(grid.load_w / 1e6),
        "storage_mj": round(grid.storage_j / 1e6), "need_mj": round(grid.load_w * LIGHTNING_GAP_S / 1e6), "add_mw": mw});
    if !repair || mode != "instant" {
        out["ok"] = json!(false);
        out["fix"] = json!(format!("蓄电池撑不过没有闪电的白天，工厂每天会停电：plan_factory(goal_type='power', spec={{'kind': 'fulgora_lightning', 'target_mw': {mw}}})"));
        return Ok(Some(out));
    }
    // One plant at a time: the last one has to stand and to feed the factory before the next.
    let (standing, unfinished): (Vec<_>, Vec<_>) =
        unasked_plans(ctx)?.into_iter().partition(|record| record.plan.steps.iter().all(finished));
    if let Some(record) = unfinished.into_iter().next() {
        return carry_out(ctx, record, mode, out, &grid).map(Some);
    }
    let merged = power::merge_generator_grids(ctx, mode, 512.0, &[])?;
    if merged.list_of("links").iter().any(|link| link["state"] == "done") {
        out["joined"] = merged["links"].clone();
        return verdict(ctx, out, &grid).map(Some);
    }
    if !merged.list_of("links").is_empty() {
        out["not_joined"] = merged["links"].clone();
    }
    if feeds_nobody(ctx, &standing)? {
        out["ok"] = json!(false);
        out["reason"] = json!("上次建的电站还没有接上工厂的电网，没有再建");
        return Ok(Some(out));
    }
    if failures().lock().unwrap().get(&failure_key(ctx)).is_some_and(|at| at.elapsed().as_secs() < RETRY_S) {
        out["ok"] = json!(false);
        out["reason"] = json!("不久前已试过，扩建没有成功");
        return Ok(Some(out));
    }
    let plans = district::store(ctx)?.plans(Some(&ctx.surface()))?;
    let mut plan = planning::new_plan(ctx, "direct:power:power", mw, &plans);
    planning::append_power(ctx, &mut plan, mw, "lightning", BuildMode::parse(mode))?;
    for step in &mut plan.steps {
        step.params.insert(UNASKED.into(), json!(true));
    }
    let id = plan.id.clone();
    planning::persist(ctx, plan)?;
    carry_out(ctx, plan_run::record(ctx, &id)?, mode, out, &grid).map(Some)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::core::{Bridge, Error, Settings};
    use crate::geometry::{bus_layout::BusManager, templates::base::make};
    use crate::world::{WorldStore, WorldTransaction};
    use std::sync::{Arc, RwLock};

    #[test]
    fn a_grid_needs_storage_for_the_time_without_lightning() {
        // 200 accumulators hold 1000 MJ, enough for 115 s at 8.6 MW but not at 9.5 MW.
        assert_eq!(missing_mw(8.6e6, 1000e6), None);
        assert_eq!(missing_mw(9.5e6, 1000e6), Some(1.5));
        assert_eq!(missing_mw(8.3e6, 500e6), Some(4.3));
        assert_eq!(missing_mw(2.0e6, 0.0), Some(2.0));
        assert_eq!(missing_mw(0.0, 0.0), None);
    }

    /// A factory grid with 500 MJ and a remote mine with a grid of its own. A new plant is an
    /// island until a pole line joins it.
    #[derive(Default)]
    struct Island {
        bus: (f64, f64),
        load_w: f64,
        old_mod: bool,
        /// What the ground consists of.
        ground: &'static str,
        /// No pole line can be built.
        cut_off: Mutex<bool>,
        /// What becomes of a job: "done" unless set.
        fate: Mutex<&'static str>,
        /// Poles and accumulators of the plant, and whether it is joined.
        plant: Mutex<(Vec<Json>, usize, bool)>,
        label: Mutex<String>,
        calls: Mutex<Vec<String>>,
    }

    impl Island {
        fn count(&self, cmd: &str) -> usize {
            self.calls.lock().unwrap().iter().filter(|c| *c == cmd).count()
        }
    }

    impl Bridge for Island {
        fn call(&self, cmd: &str, args: Json) -> Result<Json> {
            self.calls.lock().unwrap().push(cmd.to_owned());
            let (x, y) = self.bus;
            let parts = args.list_of("entities");
            let line = !parts.is_empty() && parts.iter().all(|e| e["n"].as_str().is_some_and(|n| n.ends_with("pole") || n == "substation"));
            let refused = line && *self.cut_off.lock().unwrap();
            Ok(match cmd {
                "generate_chunks" => json!({"missing": 0, "chunks": 1}),
                "read_map_tags" => json!({"zones": [], "no_ai": []}),
                "get_config" => json!({"human_margin": 2, "build_mode": "instant", "free_materials": false}),
                "export_prototypes" | "set_config" | "get_tech_state" => json!({}),
                "lightning_coverage" => json!({"attractors": [{"name": "lightning-collector", "x": 0.0, "y": 0.0, "range": 100000.0}]}),
                "pole_networks" => {
                    let plant = self.plant.lock().unwrap();
                    let mut own = vec![json!([x, y])];
                    let mut nets = vec![json!({"id": 9, "poles": [[x + 700.0, y], [x + 706.0, y], [x + 712.0, y]],
                        "gen_ready": 30, "consumers": 20, "starved": 0})];
                    if plant.2 {
                        own.extend(plant.0.iter().cloned());
                    } else if !plant.0.is_empty() {
                        nets.push(json!({"id": 2, "poles": plant.0, "gen_ready": 3, "consumers": 0, "starved": 0}));
                    }
                    nets.push(json!({"id": 1, "poles": own, "gen_ready": 50, "consumers": 200, "starved": 0}));
                    json!({"networks": nets})
                }
                "power_flow" => {
                    assert_eq!(args["storage"], 1, "only the grid of the factory is measured");
                    let plant = self.plant.lock().unwrap();
                    let storage = 500e6 + if plant.2 { plant.1 as f64 * 5e6 } else { 0.0 };
                    let mut net = json!({"id": 1, "production_w": 1.0, "consumption_w": 1.0});
                    if !self.old_mod {
                        net["storage_j"] = json!(storage);
                        net["lightning_load_w"] = json!(self.load_w);
                    }
                    json!({"networks": [{"id": 9, "production_w": 1.0, "consumption_w": 1.0}, net]})
                }
                "scan_area" => {
                    let at = |i: usize, j: usize| args["area"][i][j].as_i64().unwrap();
                    let (x0, y0, x1, y1) = (at(0, 0), at(0, 1), at(1, 0), at(1, 1));
                    let row = self.ground.repeat((x1 - x0) as usize);
                    json!({"surface": "fulgora", "x0": x0, "y0": y0, "w": x1 - x0, "h": y1 - y0,
                        "rows": vec![row; (y1 - y0) as usize], "belts": []})
                }
                "check_placement" => json!({"preflight": {"ok": parts.len(), "conflict": usize::from(refused)}, "conflicts": []}),
                "build" => {
                    assert!(!refused);
                    *self.label.lock().unwrap() = args["label"].as_str().unwrap_or_default().to_owned();
                    let done = matches!(*self.fate.lock().unwrap(), "" | "done");
                    let mut plant = self.plant.lock().unwrap();
                    if line {
                        plant.2 = done;
                    } else if done {
                        let named = |suffix: &'static str| parts.iter().filter(move |e| e["n"].as_str().unwrap().ends_with(suffix));
                        plant.0 = named("pole").chain(named("substation")).map(|e| json!([e["x"], e["y"]])).collect();
                        plant.1 = named("accumulator").count();
                    }
                    json!({"accepted": true, "job": 7})
                }
                "job_status" => {
                    let fate = *self.fate.lock().unwrap();
                    json!({"id": 7, "state": if fate.is_empty() { "done" } else { fate }, "label": *self.label.lock().unwrap()})
                }
                other => return Err(Error::Command(format!("unexpected call: {other}"))),
            })
        }
    }

    fn island(name: &str, surface: &str, edit: impl FnOnce(&mut Island)) -> (LogisticsContext, Arc<Island>, std::path::PathBuf) {
        let dir = std::env::temp_dir().join(format!("fai-lightning-storage-{name}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let store = WorldStore::new(&dir, surface);
        let data = crate::rules::gamedata::bundled_space_age();
        let mut bus = BusManager::create(
            0, 0, &[], "transport-belt", 6, 4, "small-electric-pole", &indexmap::IndexMap::new(), data.clone(), true,
        ).unwrap();
        bus.state.poles.push(make(&data, "small-electric-pole", 4, 4, 0).unwrap());
        let at = bus.full_layout().unwrap().entities.iter()
            .find(|e| data.poles.contains_key(&e.name)).unwrap().center();
        let mut tx = WorldTransaction::new("seed");
        tx.district_data_updates.insert("bus-main".into(), json!({"bus_state": bus.to_value()}));
        store.commit(&tx, Some(surface)).unwrap();
        let mut game = Island { bus: at, load_w: 8.3e6, ground: ".", ..Default::default() };
        edit(&mut game);
        let game = Arc::new(game);
        let settings = Arc::new(RwLock::new(Settings { surface: surface.into(), ..Settings::default() }));
        let perception = Arc::new(crate::perception::PerceptionEngine::new(
            settings.clone(), game.clone(), Some(data), Some(crate::rules::TechState::everything()),
        ));
        (LogisticsContext::new(settings, perception, Some(store), Some("bus-main".into()), None), game, dir)
    }

    fn repair(ctx: &LogisticsContext) -> Option<Json> {
        // The callers hold the lock, so nothing in here may ask for it again.
        let _lock = district::store(ctx).unwrap().lock_game_mutation(Some("fulgora")).unwrap();
        check(ctx, true, "instant").unwrap()
    }

    fn plans(ctx: &LogisticsContext) -> Vec<String> {
        district::store(ctx).unwrap().plans(Some("fulgora")).unwrap().into_values().map(|p| p.status).collect()
    }

    #[test]
    fn a_factory_that_outgrew_its_accumulators_is_reported() {
        let (ctx, game, dir) = island("report", "fulgora", |_| {});
        let row = check(&ctx, false, "instant").unwrap().expect("500 MJ do not last 115 s at 8.3 MW");
        // The remote mine has no storage at all, but it is not on the grid of the factory.
        assert_eq!((&row["net"], &row["ok"]), (&json!(1), &json!(false)), "{row}");
        assert_eq!((&row["need_mj"], &row["add_mw"]), (&json!(954.5), &json!(4.3)), "{row}");
        let whole = crate::execution::mining::check(&ctx, false, Some("instant")).unwrap();
        assert_eq!(whole["lightning_storage"], json!([row]), "{whole}");
        assert!(row["fix"].as_str().unwrap().contains("'target_mw': 4.3"), "{row}");
        // Only instant mode builds by itself.
        assert_eq!(check(&ctx, true, "character").unwrap().unwrap()["fix"], row["fix"]);
        assert_eq!(game.count("build"), 0);
        std::fs::remove_dir_all(&dir).unwrap();

        for (name, surface, edit) in [
            ("enough", "fulgora", (|g| g.load_w = 4.0e6) as fn(&mut Island)),
            ("oldmod", "fulgora", |g| g.old_mod = true),
            ("nauvis", "nauvis", |_| {}),
        ] {
            let (ctx, game, dir) = island(name, surface, edit);
            assert!(check(&ctx, true, "instant").unwrap().is_none(), "{name}");
            assert_eq!(game.count("build"), 0, "{name}");
            std::fs::remove_dir_all(&dir).unwrap();
        }
    }

    #[test]
    fn the_missing_storage_is_built_and_joined_once() {
        let (ctx, game, dir) = island("build", "fulgora", |_| {});
        let row = repair(&ctx).unwrap();
        assert_eq!((&row["ok"], &row["plan"]), (&json!(true), &json!("p1")), "{row}");
        assert!(row["storage_mj"].as_f64().unwrap() >= 954.5 && row.get("power_link").is_none(), "{row}");
        assert_eq!(game.count("build"), 2, "the plant and its pole line");
        assert_eq!(plans(&ctx), ["done"]);
        assert!(repair(&ctx).is_none());
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn no_second_plant_is_built_while_the_first_feeds_nobody() {
        let (ctx, game, dir) = island("cut", "fulgora", |g| *g.cut_off.lock().unwrap() = true);
        let row = repair(&ctx).unwrap();
        assert_eq!((&row["ok"], &row["reason"]), (&json!(false), &json!("电站没有接上工厂的电网")), "{row}");
        for _ in 0..2 {
            let row = repair(&ctx).unwrap();
            assert_eq!(row["reason"], "上次建的电站还没有接上工厂的电网，没有再建", "{row}");
        }
        assert_eq!((game.count("build"), plans(&ctx).len()), (1, 1));
        // As soon as a line can be built the plant is joined, and that is all it takes.
        *game.cut_off.lock().unwrap() = false;
        let row = repair(&ctx).unwrap();
        assert_eq!((&row["ok"], &row["joined"][0]["from_net"]), (&json!(true), &json!(2)), "{row}");
        assert_eq!((game.count("build"), plans(&ctx).len()), (2, 1));
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn a_plan_that_was_left_unfinished_is_taken_up_again() {
        let (ctx, game, dir) = island("half", "fulgora", |g| *g.fate.lock().unwrap() = "needs_reconciliation");
        let row = repair(&ctx).unwrap();
        assert_eq!((&row["ok"], &row["plan"]), (&json!(false), &json!("p1")), "{row}");
        assert!(row["in_progress"].is_string(), "{row}");
        let row = repair(&ctx).unwrap();
        assert_eq!((&row["plan"], game.count("build")), (&json!("p1"), 1), "{row}");

        // A job that failed for good is given up instead.
        let (ctx, game, gone) = island("failed", "fulgora", |g| *g.fate.lock().unwrap() = "failed");
        let row = repair(&ctx).unwrap();
        assert_eq!((&row["ok"], row.get("in_progress")), (&json!(false), None), "{row}");
        assert_eq!((plans(&ctx), game.count("build")), (vec!["abandoned".to_string()], 1));
        for dir in [dir, gone] {
            std::fs::remove_dir_all(&dir).unwrap();
        }
    }

    #[test]
    fn an_island_without_room_is_left_alone_for_a_while() {
        // Ore and the ground of a district are nothing for a plant that nobody asked for.
        for (name, ground) in [("sea", "W"), ("ore", "R"), ("leased", ".")] {
            let (ctx, game, dir) = island(name, "fulgora", |g| g.ground = ground);
            if name == "leased" {
                let mut tx = WorldTransaction::new("lease");
                tx.lease_districts.push(serde_json::from_value(json!({"district_id": "bus-main", "kind": "bus",
                    "bounds": {"x0": -900, "y0": -900, "x1": 900, "y1": 900}})).unwrap());
                district::store(&ctx).unwrap().commit(&tx, Some("fulgora")).unwrap();
            }
            let row = repair(&ctx).unwrap();
            assert_eq!(row["ok"], false, "{row}");
            assert!(row["reason"].as_str().is_some_and(|why| why.contains("找不到可施工的发电位置")), "{row}");
            assert_eq!(plans(&ctx), ["abandoned"], "{row}");
            let before = game.count("scan_area");
            assert!(before > 0);
            let again = repair(&ctx).unwrap();
            assert_eq!(again["reason"], "不久前已试过，扩建没有成功", "{again}");
            assert_eq!((game.count("scan_area"), plans(&ctx).len(), game.count("build")), (before, 1, 0));
            std::fs::remove_dir_all(&dir).unwrap();
        }
    }
}
