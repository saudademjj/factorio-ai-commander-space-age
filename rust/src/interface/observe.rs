use super::registry::Parsed;
use crate::core::utils::{py_repr, py_round, truthy};
use crate::core::{Error, Json, Result};
use crate::execution::{
    lane_measure,
    planning::{analyze_research_bottleneck, attach_lab_blocks},
    Runtime,
};
use crate::geometry::{bus_layout::BusState, upgrade_math::power_capacity_w};
use crate::rules::surface_ctx::{canonical_planet, planet_profile};
use serde_json::json;

fn attach_dashboard_research_bottleneck(rt: &Runtime, out: &mut Json) {
    let has_current = out["res"]["cur"]
        .as_str()
        .is_some_and(|name| !name.trim().is_empty());
    if !has_current {
        return;
    }
    let ctx = &rt.logistics;
    let active = ctx.surface();
    let Ok(mut raw) = ctx.bridge().call("research_supply", json!({"surface": active})) else {
        return;
    };
    attach_lab_blocks(&mut raw, ctx, &active);
    let report = analyze_research_bottleneck(&raw, &ctx.tech(), &active);
    if report.status != "no_research" {
        out["research_bottleneck"] = report.to_compact_json();
    }
}

pub(super) fn run(rt: &Runtime, a: &Parsed) -> Result<Json> {
    let ctx = &rt.logistics;
    let perception = &ctx.perception;
    let active = ctx.surface();
    let surface = a.p("surface").as_str().unwrap_or(&active);
    let store = ctx.store.as_ref().expect("Runtime has a world store");
    let scope = a.get("scope").as_str().unwrap();
    match scope {
        "dashboard" => {
            let mut out = super::dashboard::run(rt)?;
            attach_dashboard_research_bottleneck(rt, &mut out);
            match crate::execution::starter_line::dashboard(ctx) {
                Ok(Some(status)) => out["starter"] = status,
                Err(err) => out["starter"] = json!({"warning":err.to_string()}),
                _ => {}
            }
            Ok(out)
        }
        "resources" | "audit" => {
            let origin = ctx.bus_state(None).map(|b| (b.x0 as f64, b.b as f64));
            let center = perception.agent_center(Some(&active), origin.unwrap_or((0.0, 0.0)));
            let radius = a.p("radius").as_i64();
            if scope == "resources" {
                perception.scan_nearby_resources(radius.unwrap_or(128), Some(center), origin.or(Some(center)), Some(&active))
            } else {
                perception.audit_existing_factory(radius, Some(center), Some(&active))
            }
        }
        "supply_points" => {
            let item = a.p("item");
            let alias = a.p("item_name");
            if truthy(item) && truthy(alias) && item != alias {
                return Err(Error::Command(format!("world_observe(scope='supply_points') 请勿同时传入不同的 item={} 与 item_name={}", py_repr(item), py_repr(alias))));
            }
            let item = item.as_str().or_else(|| alias.as_str()).ok_or_else(|| Error::Command(
                "world_observe(scope='supply_points') 缺少必填 params 字段：item（必须在 params 中提供 item；允许的键：item, item_name）".into()
            ))?;
            perception.find_supply_points(item, Some(&active))
        }
        "map_tags" => perception.read_map_tags(Some(&active)),
        "research_bottleneck" => {
            let mut raw = ctx.bridge().call("research_supply", json!({"surface": surface}))?;
            attach_lab_blocks(&mut raw, ctx, surface);
            let report = analyze_research_bottleneck(&raw, &ctx.tech(), surface);
            let mut out = report.to_json();
            if let Some(forecast) = crate::execution::research_projection::research(&report, &ctx.data()) {
                out["consumer_projection"] = forecast;
            }
            Ok(out)
        }
        "lane_spare" => lane_measure::report(ctx, a.p("samples").as_i64(), a.p("interval_s").as_f64()),
        "hazard_status" => Ok(perception.hazard_status(Some(surface))),
        "capability" => {
            let profile = ctx.capability_profile(Some(surface), a.p("build_mode").as_str());
            let instant_research = profile.build_mode == "instant" && ctx.settings().instant_research;
            let (_, free_materials) = perception.build_policy();
            let mut out = json!(profile);
            out["instant_research"] = json!(instant_research);
            out["free_materials"] = json!(free_materials);
            Ok(out)
        }
        "districts" => store.with_snapshot(Some(surface), |snap| {
            let mut districts: Vec<_> = snap.spatial.districts.iter().collect();
            districts.sort_unstable_by(|a, b| a.0.cmp(b.0));
            let rows: Vec<_> = districts.into_iter().map(|(id, lease)| {
                let bus = if lease.kind == "bus" {
                    snap.district_data.get(id).and_then(|d| d.get("bus_state")).map(|val| serde_json::from_value::<BusState>(val.clone())).transpose()?
                } else { None };
                let mut row = json!({"district_id":id,"kind":lease.kind,"active":*id == snap.active_district,
                    "bounds":lease.bounds.as_tuple(), "bounds_overflow":lease.metadata.get("bounds_overflow").is_some_and(truthy),
                    "ports":lease.ports.len(), "unconnected_ports":lease.ports.iter().filter(|p| p.connected_by.as_deref().unwrap_or("").is_empty()).count(),
                    "origin":bus.as_ref().map(|b| [b.x0,b.b]), "lanes":bus.as_ref().map_or(0,|b| b.lanes.len()),
                    "modules":bus.as_ref().map_or(0,|b| b.modules.len()+b.detached.len()),
                    "belt":bus.as_ref().map(|b| b.belt_now())});
                if let Some(m) = lease.metadata.get("overflow_modules").filter(|m| truthy(m)) { row["overflow_modules"] = m.clone(); }
                Ok::<_, serde_json::Error>(row)
            }).collect::<std::result::Result<_, _>>()?;
            Ok::<_,serde_json::Error>(json!({"surface":surface,"active":snap.active_district,"districts":rows}))
        })?.map_err(|e| Error::Command(e.to_string())),
        "surfaces" => {
            let has_active_bus = ctx.bus_state(None).is_some();
            let mut out = vec![];
            for mut row in perception.list_raw_surfaces(&store.list_known_surfaces()) {
                let Some(name) = row["name"].as_str().filter(|n| !n.is_empty()).map(str::to_owned) else { continue };
                let p = planet_profile(&name);
                let (ids, total) = store.with_snapshot(Some(&name), |snap| {
                    let ids: Vec<_> = snap.spatial.districts.values().filter(|d| d.kind == "bus").map(|d| {
                        d.metadata.get("bus_id").and_then(Json::as_str).filter(|s| !s.is_empty()).unwrap_or(&d.district_id).to_owned()
                    }).collect();
                    (ids, snap.spatial.districts.len())
                })?;
                let is_active = name == active;
                row["planet"] = json!(canonical_planet(&name));
                row["active"] = json!(is_active);
                row["world_file"] = json!(store.path_for(Some(&name)));
                row["has_bus"] = json!(!ids.is_empty() || (is_active && has_active_bus));
                row["buses"] = json!(ids);
                row["districts"] = json!(total);
                row["profile"] = json!({"fill_tile":p.fill_tile,"overlay_tile":p.overlay_tile,"offshore_fluid":p.offshore_fluid,
                    "hazards":p.hazards,"pollutant":p.pollutant,"wall_safe":p.wall_safe,
                    "requires_heat":p.requires_heat,"requires_lightning_rod":p.requires_lightning_rod});
                out.push(row);
            }
            Ok(json!({"active":active,"surfaces":out}))
        }
        "planet_status" => {
            let surface = if surface.trim().is_empty() { &active } else { surface.trim() };
            let p = planet_profile(surface);
            let pw = perception.power_status(Some(surface));
            let budget = perception.power_budget(Some(surface));
            let data = ctx.data();
            let capacity = power_capacity_w(&budget,&data,Some(surface));
            let use_w = budget["use_w"].as_f64().unwrap_or_default();
            let (has_bus, total) = store.with_snapshot(Some(surface), |snap| {
                (snap.spatial.districts.values().any(|d| d.kind == "bus"), snap.spatial.districts.len())
            })?;
            let has_bus = has_bus || (active == surface && ctx.bus_state(None).is_some());
            Ok(json!({"surface":surface,"planet":canonical_planet(surface),"active":active == surface,
                "world_file":store.path_for(Some(surface)),"has_bus":has_bus,"districts":total,
                "properties":data.surface_properties(surface),"profile":p,
                "power":{"satisfaction":pw["satisfaction"],"capacity_mw":py_round(capacity/1e6,2),
                    "full_load_mw":py_round(use_w/1e6,2),"surface_solar_mult":budget.get("surface_solar_mult").cloned().unwrap_or(json!(p.default_solar_mult))},
                "hazards":perception.hazard_status(Some(surface))}))
        }
        _ => Err(Error::Command(format!("不支持的观测范围：{scope}")))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::rules::TechState;

    #[test]
    fn research_bottleneck_reports_structured_shortage_and_idle_lab_groups() {
        let raw = json!({
            "surface": "nauvis",
            "research": "electric-engine",
            "progress": 0.54,
            "labs": 55,
            "compatible_labs": 55,
            "unpowered_labs": 0,
            "missing_pack_labs": 55,
            "bottleneck": "chemical-science-pack",
            "packs": {
                "automation-science-pack": {
                    "amount": 1, "made_per_s": 2.5, "used_per_s": 0.1,
                    "need_per_s": 1.1, "shortfall_per_s": 0.0, "missing_labs": 0
                },
                "logistic-science-pack": {
                    "amount": 1, "made_per_s": 1.6, "used_per_s": 0.1,
                    "need_per_s": 1.1, "shortfall_per_s": 0.0, "missing_labs": 3
                },
                "chemical-science-pack": {
                    "amount": 1, "made_per_s": 0.12, "used_per_s": 0.12,
                    "need_per_s": 1.1, "shortfall_per_s": 0.98, "missing_labs": 55
                }
            }
        });
        let report = analyze_research_bottleneck(&raw, &TechState::default(), "nauvis");
        let full = report.to_json();
        assert_eq!(full["status"], "shortage");
        assert_eq!(full["research"], "electric-engine");
        assert_eq!(full["progress_pct"], 54.0);
        assert_eq!(full["is_trigger_tech"], false);
        assert_eq!(
            full["required_packs"],
            json!(["automation-science-pack", "chemical-science-pack", "logistic-science-pack"])
        );
        assert_eq!(full["bottleneck"], "chemical-science-pack");
        assert_eq!(full["bottleneck_pack"], "chemical-science-pack");
        assert_eq!(full["deficit_per_s"], 0.98);
        assert_eq!(full["deficit_per_min"], 58.8);
        assert_eq!(
            full["idle_labs_by_missing_pack"],
            json!({"chemical-science-pack": 55, "logistic-science-pack": 3})
        );
        assert_eq!(full["packs"]["automation-science-pack"]["status"], "surplus");
        assert_eq!(full["packs"]["automation-science-pack"]["made_per_min"], 150.0);
        assert_eq!(full["packs"]["chemical-science-pack"]["status"], "bottleneck");
        let summary = full["summary"].as_str().unwrap();
        assert!(summary.contains("chemical-science-pack"), "{summary}");
        assert!(summary.contains("0.98/s"), "{summary}");

        let compact = report.to_compact_json();
        assert_eq!(compact["bottleneck_pack"], "chemical-science-pack");
        assert_eq!(compact["deficit_per_s"], 0.98);
        assert_eq!(compact["missing_pack_labs"], 55);
    }

    #[test]
    fn research_bottleneck_handles_idle_and_trigger_tech_edge_cases() {
        let idle = analyze_research_bottleneck(
            &json!({"surface": "nauvis", "packs": [], "labs": 12, "compatible_labs": 0, "unpowered_labs": 0, "missing_pack_labs": 0}),
            &TechState::default(),
            "nauvis",
        )
        .to_json();
        assert_eq!(idle["status"], "no_research");
        assert_eq!(idle["research"], Json::Null);
        assert_eq!(idle["required_packs"], json!([]));
        assert_eq!(idle["packs"], json!({}));
        assert_eq!(idle["bottleneck_pack"], Json::Null);
        assert_eq!(idle["deficit_per_s"], 0.0);
        assert!(idle["summary"].as_str().unwrap().contains("没有正在进行的研究"));

        let tech = TechState::from_export(
            &json!({"oil-processing": {"tr": "mine-entity", "u": ["basic-oil-processing"]}}),
            &json!({}),
        );
        let trigger = analyze_research_bottleneck(
            &json!({"surface": "nauvis", "research": "oil-processing", "progress": 0.0, "packs": [], "labs": 8}),
            &tech,
            "nauvis",
        )
        .to_json();
        assert_eq!(trigger["status"], "trigger_tech");
        assert_eq!(trigger["is_trigger_tech"], true);
        assert_eq!(trigger["trigger"], "mine-entity");
        assert_eq!(trigger["required_packs"], json!([]));
        assert_eq!(trigger["bottleneck_pack"], Json::Null);
        assert_eq!(trigger["deficit_per_s"], 0.0);
        assert!(trigger["summary"].as_str().unwrap().contains("触发式科技"));
    }

    #[test]
    fn research_bottleneck_handles_lab_availability_impending_deficit_and_healthy_states() {
        let no_labs = analyze_research_bottleneck(
            &json!({
                "surface": "vulcanus", "research": "metallurgic-science-pack", "progress": 0.0,
                "labs": 0, "compatible_labs": 0, "unpowered_labs": 0, "missing_pack_labs": 0,
                "packs": {"automation-science-pack": {"amount": 1, "made_per_s": 0.0, "used_per_s": 0.0, "need_per_s": 0.0, "missing_labs": 0}}
            }),
            &TechState::default(),
            "vulcanus",
        )
        .to_json();
        assert_eq!(no_labs["status"], "no_labs");
        assert_eq!(no_labs["bottleneck_pack"], Json::Null);

        let unpowered = analyze_research_bottleneck(
            &json!({
                "surface": "nauvis", "research": "steel-processing", "progress": 0.2,
                "labs": 6, "compatible_labs": 6, "unpowered_labs": 6, "missing_pack_labs": 0,
                "packs": {"automation-science-pack": {"amount": 1, "made_per_s": 0.5, "used_per_s": 0.0, "need_per_s": 0.0, "missing_labs": 0}}
            }),
            &TechState::default(),
            "nauvis",
        )
        .to_json();
        assert_eq!(unpowered["status"], "unpowered_labs");
        assert_eq!(unpowered["active_labs"], 0);
        assert_eq!(unpowered["bottleneck_pack"], Json::Null);

        let impending = analyze_research_bottleneck(
            &json!({
                "surface": "nauvis", "research": "plastics", "progress": 0.4,
                "labs": 8, "compatible_labs": 8, "unpowered_labs": 0, "missing_pack_labs": 0,
                "packs": {
                    "automation-science-pack": {"amount": 1, "made_per_s": 1.0, "used_per_s": 0.5, "need_per_s": 0.5, "shortfall_per_s": 0.0, "missing_labs": 0},
                    "logistic-science-pack": {"amount": 1, "made_per_s": 0.2, "used_per_s": 0.5, "need_per_s": 0.5, "shortfall_per_s": 0.3, "missing_labs": 0}
                }
            }),
            &TechState::default(),
            "nauvis",
        )
        .to_json();
        assert_eq!(impending["status"], "shortage");
        assert_eq!(impending["bottleneck_pack"], "logistic-science-pack");
        assert_eq!(impending["deficit_per_s"], 0.3);

        let healthy = analyze_research_bottleneck(
            &json!({
                "surface": "nauvis", "research": "steel-processing", "progress": 0.75,
                "labs": 6, "compatible_labs": 6, "unpowered_labs": 0, "missing_pack_labs": 0,
                "packs": {"automation-science-pack": {"amount": 1, "made_per_s": 0.8, "used_per_s": 0.5, "need_per_s": 0.5, "shortfall_per_s": 0.0, "missing_labs": 0}}
            }),
            &TechState::default(),
            "nauvis",
        )
        .to_json();
        assert_eq!(healthy["status"], "healthy");
        assert_eq!(healthy["bottleneck_pack"], Json::Null);
        assert_eq!(healthy["deficit_per_s"], 0.0);
    }

    struct ObserveMockBridge {
        state: Json,
        research_supply: Json,
    }

    impl crate::core::Bridge for ObserveMockBridge {
        fn call(&self, cmd: &str, _args: Json) -> Result<Json> {
            match cmd {
                "ping" => Ok(json!({"ok": true, "tick": 3600})),
                "get_config" => Ok(json!({"human_margin": 2, "build_mode": "instant", "free_materials": false})),
                "get_state" => Ok(self.state.clone()),
                "research_supply" => Ok(self.research_supply.clone()),
                other => Err(Error::Command(format!("unexpected observe mock call: {other}"))),
            }
        }
    }

    fn mock_observe_runtime(state: Json, research_supply: Json) -> (Runtime, std::path::PathBuf) {
        use std::sync::{Arc, RwLock};
        let stamp = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let dir = std::env::temp_dir().join(format!("fai-observe-test-{}-{stamp}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let mut settings = crate::core::Settings::default();
        settings.state_file = dir.join("world_state.json");
        let watch_cfg = settings.watch.clone();
        let bridge: Arc<dyn crate::core::Bridge> = Arc::new(ObserveMockBridge { state, research_supply });
        let store = crate::world::WorldStore::new(&dir, "nauvis");
        let settings = Arc::new(RwLock::new(settings));
        let perception = Arc::new(crate::perception::PerceptionEngine::new(
            settings.clone(),
            bridge.clone(),
            Some(crate::rules::gamedata::bundled_space_age()),
            Some(crate::rules::TechState::default()),
        ));
        let logistics = crate::logistics::LogisticsContext::new(settings, perception, Some(store), None, None);
        let watcher = Arc::new(crate::perception::EventWatcher::new(bridge, watch_cfg));
        (Runtime { logistics, watcher, agent_mode: false }, dir)
    }

    #[test]
    fn world_observe_dashboard_and_research_bottleneck_work_end_to_end() {
        let supply = json!({
            "surface": "nauvis",
            "research": "electric-engine",
            "progress": 0.54,
            "labs": 55,
            "compatible_labs": 55,
            "unpowered_labs": 0,
            "missing_pack_labs": 55,
            "bottleneck": "chemical-science-pack",
            "packs": {
                "automation-science-pack": {"amount": 1, "made_per_s": 2.4, "used_per_s": 0.12, "need_per_s": 1.1, "shortfall_per_s": 0.0, "missing_labs": 0},
                "chemical-science-pack": {"amount": 1, "made_per_s": 0.12, "used_per_s": 0.12, "need_per_s": 1.1, "shortfall_per_s": 0.98, "missing_labs": 55}
            }
        });
        let (rt, dir) = mock_observe_runtime(
            json!({"tick": 7200, "surface": "nauvis", "research": {"current": "electric-engine", "progress": 0.54}, "power": {"satisfaction": 1.0, "networks": []}}),
            supply,
        );
        let q_rb = super::super::registry::parse_tool_args("world_observe", &json!({"scope": "research_bottleneck"})).unwrap();
        let rb = run(&rt, &q_rb).unwrap();
        assert_eq!(rb["bottleneck_pack"], "chemical-science-pack");
        assert_eq!(rb["deficit_per_s"], 0.98);
        assert_eq!(rb["idle_labs_by_missing_pack"]["chemical-science-pack"], 55);

        let q_dash = super::super::registry::parse_tool_args("world_observe", &json!({"scope": "dashboard"})).unwrap();
        let dash = run(&rt, &q_dash).unwrap();
        assert_eq!(dash["research_bottleneck"]["bottleneck_pack"], "chemical-science-pack");
        assert_eq!(dash["research_bottleneck"]["deficit_per_s"], 0.98);
        assert!(dash["research_bottleneck"]["summary"].as_str().unwrap().contains("chemical-science-pack"));
        std::fs::remove_dir_all(dir).unwrap();

        // When no research is active, dashboard does not call research_supply or emit research_bottleneck.
        let (rt_idle, dir_idle) = mock_observe_runtime(
            json!({"tick": 7200, "surface": "nauvis", "research": {}, "power": {"satisfaction": 1.0, "networks": []}}),
            json!({"surface": "nauvis", "packs": [], "labs": 0}),
        );
        let dash_idle = run(&rt_idle, &q_dash).unwrap();
        assert!(dash_idle.get("research_bottleneck").is_none());
        std::fs::remove_dir_all(dir_idle).unwrap();
    }
}
