//! L6 跨行星太空物流：平台发射推进、时刻表、跨星航线编排。

use super::base::{register_deferred_hook, LogisticsContext};
use crate::core::utils::{as_f64, as_i64, as_str_lossy, lua_list, py_repr, truthy, Error, Json, Map, Result};
use crate::geometry::templates::landing::PAD_MIN;
use crate::geometry::templates::platform::{check_platform, platform_layout, stack_of};
use crate::rules::surface_ctx::canonical_planet;
use crate::world::DeferredHook;
use indexmap::IndexMap;
use serde_json::{json, Value};
use std::collections::BTreeMap;

pub const VALID_PLANETS: [&str; 5] = ["nauvis", "vulcanus", "fulgora", "gleba", "aquilo"];

fn obj_or_empty(v: Json) -> Json {
    if v.is_object() {
        v
    } else {
        json!({})
    }
}

fn gi(v: &Json, k: &str) -> i64 {
    v.get(k).filter(|x| truthy(x)).and_then(as_i64).unwrap_or(0)
}

pub struct InterplanetaryLogistics {
    pub c: LogisticsContext,
}

impl InterplanetaryLogistics {
    pub fn new(c: LogisticsContext) -> Self {
        InterplanetaryLogistics { c }
    }

    fn surf(&self) -> String {
        self.c.s.read().unwrap().surface.clone()
    }

    pub fn set_platform_schedule(&self, name: &str, schedule: &Json, paused: Option<bool>) -> Result<Json> {
        self.set_platform_schedule_with_stores(name, schedule, paused, None, None, None)
    }

    pub fn set_platform_schedule_with_stores(
        &self,
        name: &str,
        schedule: &Json,
        paused: Option<bool>,
        layout: Option<&str>,
        hub_stores: Option<&BTreeMap<String, i64>>,
        throttle: Option<&Json>,
    ) -> Result<Json> {
        let mut args = json!({"name": name, "records": schedule, "schedule": schedule});
        if let Some(p) = paused {
            args["paused"] = json!(p);
        }
        let has_stores = hub_stores.is_some_and(|s| !s.is_empty());
        let has_throttle = throttle.is_some_and(Json::is_object);
        if has_stores || has_throttle {
            if let Some(lay) = layout.filter(|s| !s.is_empty()) {
                args["layout"] = json!(lay);
            }
            if let Some(stores) = hub_stores.filter(|s| !s.is_empty()) {
                args["hub_stores"] = json!(stores);
            }
            if let Some(th) = throttle.filter(|t| t.is_object()) {
                args["throttle"] = th.clone();
            }
        }
        if let Some(lay_name) = layout.filter(|s| !s.is_empty()) {
            if let Ok(lay) = platform_layout(lay_name, &self.c.data()) {
                let departure = lay.store_departure_fractions();
                if !departure.is_empty() {
                    args["store_departure_fractions"] = json!(departure);
                }
                let floors = lay.way_home_floors();
                if !floors.is_empty() {
                    args["way_home_floors"] = json!(floors);
                }
                if let Some(stop) = lay.way_home_stop() {
                    args["way_home_stop"] = json!(stop);
                }
            }
        }
        Ok(obj_or_empty(self.c.bridge().call("platform_schedule", args)?))
    }

    pub fn platform_status(&self, name: &str, silos: &[Vec<f64>], roboports: &[Vec<f64>]) -> Result<Json> {
        self.platform_status_inner(name, None, silos, roboports)
    }

    fn platform_status_inner(&self, name: &str, index: Option<u64>, silos: &[Vec<f64>], roboports: &[Vec<f64>]) -> Result<Json> {
        let surf = self.surf();
        let mut args = json!({"name": name, "surface": surf, "silos": silos});
        let cmd = if let Some(i) = index {
            args["index"] = json!(i);
            "platform_status_owned"
        } else {
            "platform_status"
        };
        let mut st = obj_or_empty(self.c.bridge().call(cmd, args)?);
        if !roboports.is_empty() {
            st["network"] = self.c.bridge().call("platform_network", json!({"surface": surf, "roboports": roboports}))?;
        }
        let pads: Vec<Json> = match self.c.bridge().call("landing_pads", json!({"surface": surf})) {
            Ok(r) => lua_list(r.get("pads").unwrap_or(&Value::Null)).to_vec(),
            Err(_) => vec![],
        };
        if !pads.is_empty() {
            st["landing"] = json!(pads);
        }
        Ok(st)
    }

    pub fn launch_platform_stage(&self, name: &str, layout: &str, planet: Option<&str>, silo_centers: &[Vec<f64>], landing_pad_centers: &[Vec<f64>], network_info: Json, roboport_centers: &[Vec<f64>]) -> Result<Json> {
        let surf = self.surf();
        let target_planet = planet.map(String::from).unwrap_or_else(|| canonical_planet(&surf));
        if target_planet == "space-platform" {
            return Err(Error::Command("不能在太空平台表面发射新平台，请先切换回行星表面或显式传入 planet".into()));
        }
        let data = self.c.data();
        let lay = platform_layout(layout, &data).map_err(|e| Error::Command(e.to_string()))?;
        let errors = check_platform(&lay, &data);
        if !errors.is_empty() {
            return Err(Error::Command(format!("平台布局 {layout} 未通过检查：{}", errors.join("、"))));
        }
        let made = obj_or_empty(self.c.bridge().call("platform_create_owned", json!({"name": name, "layout": layout, "planet": target_planet, "silos": silo_centers, "surface": surf}))?);
        let mut out = json!({"ok": true, "network": network_info, "platform": made});
        let index = made["index"].as_u64().filter(|i| *i > 0)
            .ok_or_else(|| Error::Command("游戏未返回可核对的 AI 平台编号".into()))?;
        let mut gargs = json!({"name": name, "index": index, "layout": layout});
        if let Value::Object(m) = lay.ghost_spec() {
            for (k, v) in m {
                gargs[k] = v;
            }
        }
        let gh = obj_or_empty(self.c.bridge().call("platform_ghosts_owned", gargs)?);
        out["ghosts"] = gh.clone();
        if !gh.get("ready").map(truthy).unwrap_or(false) {
            let hook = DeferredHook::new(
                &format!("platform:{}:draw_ghosts", name),
                "hub_ready",
                "draw_platform_ghosts",
                crate::world::store::map_from(json!({"name": name, "index": index, "layout": layout, "planet": target_planet})),
            );
            let hid = hook.hook_id.clone();
            register_deferred_hook(self.c.store.as_ref(), &surf, hook)?;
            out["deferred_hook"] = json!(hid);
            out["next"] = json!(format!("平台 {} 在等起步包（{}），已登记 DeferredHook(hub_ready -> draw_platform_ghosts)", name, made.get("state").map(py_str).unwrap_or_else(|| "None".into())));
        } else {
            out["next"] = json!("虚影已画，枢纽会向母星要材料、平台自己施工；用 space_ops(action='status') 看进度");
        }
        if !lay.exports.is_empty() {
            if !landing_pad_centers.is_empty() {
                let items: Map = lay.exports.keys().map(|k| (k.clone(), json!(PAD_MIN))).collect();
                out["landing"] = obj_or_empty(self.c.bridge().call("landing_request", json!({"surface": surf, "pads": landing_pad_centers, "planet": target_planet, "items": items}))?);
            } else {
                out["landing"] = json!({"skipped": "没有 AI 着陆台：平台产出留在枢纽里"});
            }
        }
        out["status"] = self.platform_status_inner(name, Some(index), silo_centers, roboport_centers)?;
        Ok(out)
    }

    #[allow(clippy::too_many_arguments)]
    pub fn setup_interplanetary_route(
        &self,
        name: &str,
        from_planet: &str,
        to_planet: &str,
        items: &Json,
        layout_hint: Option<&str>,
        wait_ticks: i64,
        paused: bool,
        local_ai_pads: &[Vec<f64>],
        src_ai_silos: &[Vec<f64>],
    ) -> Result<Json> {
        self.setup_interplanetary_route_with_robot_replenish(
            name,
            from_planet,
            to_planet,
            items,
            layout_hint,
            wait_ticks,
            paused,
            local_ai_pads,
            src_ai_silos,
            0,
        )
    }

    #[allow(clippy::too_many_arguments)]
    pub fn setup_interplanetary_route_with_robot_replenish(
        &self,
        name: &str,
        from_planet: &str,
        to_planet: &str,
        items: &Json,
        layout_hint: Option<&str>,
        wait_ticks: i64,
        paused: bool,
        local_ai_pads: &[Vec<f64>],
        src_ai_silos: &[Vec<f64>],
        replenish_src_logistic_robots: i64,
    ) -> Result<Json> {
        if name.trim().is_empty() {
            return Err(Error::Command("平台名不能为空".into()));
        }
        let src = from_planet.trim().to_lowercase();
        let dst = to_planet.trim().to_lowercase();
        let opts = VALID_PLANETS.join(", ");
        if !VALID_PLANETS.contains(&src.as_str()) {
            return Err(Error::Command(format!("起点星球无效：{}，可选 {}", crate::core::utils::py_str_repr(from_planet), opts)));
        }
        if !VALID_PLANETS.contains(&dst.as_str()) {
            return Err(Error::Command(format!("终点星球无效：{}，可选 {}", crate::core::utils::py_str_repr(to_planet), opts)));
        }
        if src == dst {
            return Err(Error::Command(format!("起点与终点不能是同一颗星球（{}）", src)));
        }
        let Some(im) = items.as_object().filter(|m| !m.is_empty()) else {
            return Err(Error::Command("跨星运货清单 items 不能为空".into()));
        };
        let mut clean: IndexMap<String, i64> = IndexMap::new();
        for (it, cnt) in im {
            if it.trim().is_empty() {
                return Err(Error::Command(format!("物品名无效：{}", crate::core::utils::py_str_repr(it))));
            }
            let n = match cnt {
                Value::Number(_) => as_f64(cnt).map(|f| f.trunc() as i64),
                Value::String(s) => s.trim().parse::<i64>().ok(),
                Value::Bool(b) => Some(*b as i64),
                _ => None,
            }
            .ok_or_else(|| Error::Command(format!("物品 {} 的数量无效：{}", it, py_repr(cnt))))?;
            if n <= 0 {
                return Err(Error::Command(format!("物品 {} 的运输数量必须大于 0（当前 {}）", it, n)));
            }
            clean.insert(it.trim().to_string(), n);
        }
        if wait_ticks < 0 {
            return Err(Error::Command("wait_ticks 不能小于 0".into()));
        }
        let surf = self.surf();
        let mut warnings: Vec<String> = Vec::new();
        let st = obj_or_empty(self.c.bridge().call("platform_status", json!({"name": name, "surface": surf, "silos": []}))?);
        if st.get("exists") == Some(&json!(false)) {
            return Err(Error::Command(format!("平台 {} 尚未创建，请先发射平台", name)));
        }
        let hub_ready = st.get("hub").map(truthy).unwrap_or(false);
        if st.get("exists") == Some(&json!(true)) && !hub_ready {
            warnings.push(format!("平台 {} 枢纽尚未建成（state={}），请求可能待枢纽就绪后才生效", name, st.get("state").map(py_str).unwrap_or_else(|| "None".into())));
        }
        let turrets = st.get("turrets").filter(|v| truthy(v)).cloned().unwrap_or(json!({}));
        let ents = st.get("entities").filter(|v| truthy(v)).cloned().unwrap_or(json!({}));
        let thrusters = gi(&st, "thrusters");
        if hub_ready && thrusters <= 0 {
            warnings.push(format!("平台 {} 当前未检测到推进器（thruster=0），将无法自主跨星航行", name));
        }
        let hint = layout_hint.unwrap_or("").trim().to_lowercase();
        let heavy = ["aquilo_cruiser", "shattered_dreadnought"].contains(&hint.as_str());
        let weak = ["basic", "science", "inner_freighter"].contains(&hint.as_str());
        if src == "aquilo" || dst == "aquilo" {
            let has_rocket = gi(&turrets, "rocket") > 0 || gi(&ents, "rocket-turret") > 0 || heavy;
            let has_power = gi(&ents, "nuclear-reactor") > 0 || gi(&ents, "fusion-reactor") > 0 || heavy;
            if (hub_ready && !has_rocket) || weak {
                warnings.push("安全告警：阿奎罗（Aquilo）航线存在大型小行星，平台缺少火箭炮塔（rocket-turret），建议改用 aquilo_cruiser 或 shattered_dreadnought 模板".into());
            }
            if (hub_ready && !has_power) || weak {
                warnings.push("安全告警：阿奎罗轨道光照仅 1%，平台缺少核反应堆或聚变反应堆，太阳能供电严重不足".into());
            }
        } else {
            let has_def = gi(&turrets, "gun") > 0
                || gi(&turrets, "rocket") > 0
                || gi(&turrets, "laser") > 0
                || gi(&ents, "gun-turret") > 0
                || gi(&ents, "rocket-turret") > 0
                || ["inner_freighter", "aquilo_cruiser", "shattered_dreadnought"].contains(&hint.as_str());
            if (hub_ready && !has_def) || ["basic", "science"].contains(&hint.as_str()) {
                warnings.push(format!("安全告警：跨星航线 {}→{} 存在中型小行星，平台缺少炮塔防线，建议先部署 inner_freighter 及以上武装舰", src, dst));
            }
        }
        let fit_layout_name = st
            .get("layout")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .or_else(|| layout_hint.map(str::trim).filter(|s| !s.is_empty()));
        if let Some(lay_name) = fit_layout_name {
            if let Ok(lay) = platform_layout(lay_name, &self.c.data()) {
                let cargo_slots: i64 = clean
                    .iter()
                    .map(|(item, &n)| {
                        let stack = stack_of(item).max(1);
                        (n + stack - 1) / stack
                    })
                    .sum();
                let store_slots: i64 = lay
                    .hub_stores()
                    .iter()
                    .map(|(item, &n)| {
                        let stack = stack_of(item).max(1);
                        (n + stack - 1) / stack
                    })
                    .sum();
                let slots = lay.hub_slots();
                if cargo_slots + store_slots > slots {
                    return Err(Error::Command(format!(
                        "航线 {}->{} 装不下：货物 {} 格 + 舰载仓储 {} 格 = {} 格 > {} 枢纽容量 {} 格（请减少货物或换更大舰体）",
                        src, dst, cargo_slots, store_slots, cargo_slots + store_slots, lay_name, slots
                    )));
                }
            }
        }
        let items_json: Map = clean.iter().map(|(k, v)| (k.clone(), json!(v))).collect();
        let mut req_args = json!({
            "name": name,
            "planet": src,
            "items": items_json,
            "clear_group": format!("fai:{}->{}", src, dst),
            "auto_min_delivery": true,
            "replace_routes": true,
        });
        if !src_ai_silos.is_empty() {
            req_args["silos"] = json!(src_ai_silos);
        }
        let requests = obj_or_empty(self.c.bridge().call("platform_requests", req_args)?);
        let replenish_bots = if hub_ready && src != "nauvis" && dst == "nauvis" {
            replenish_src_logistic_robots.max(0)
        } else {
            0
        };
        if hub_ready && src != "nauvis" && dst == "nauvis" {
            let bot_req = if replenish_bots > 0 {
                json!({
                    "name": name,
                    "planet": dst,
                    "items": {"logistic-robot": replenish_bots},
                    "clear_group": "fai:silo_robots",
                    "auto_min_delivery": true,
                    "preserve_matching": true,
                })
            } else {
                json!({
                    "name": name,
                    "planet": dst,
                    "items": {},
                    "clear_group": "fai:silo_robots",
                    "remove_if_empty": true,
                })
            };
            if let Err(err) = self.c.bridge().call("platform_requests", bot_req) {
                warnings.push(format!("平台 {} 同步源星补机请求失败：{}", name, err));
            }
        }
        let pads_raw = obj_or_empty(self.c.bridge().call("landing_pads", json!({"surface": dst}))?);
        let all_pads: Vec<Json> = lua_list(pads_raw.get("pads").unwrap_or(&Value::Null)).to_vec();
        let ai_pads: Vec<&Json> = all_pads.iter().filter(|p| p.is_object() && p.get("ai").map(truthy).unwrap_or(false)).collect();
        let mut pad_coords: Vec<Vec<f64>> = ai_pads.iter().filter(|p| p.get("x").is_some() && p.get("y").is_some()).map(|p| vec![as_f64(&p["x"]).unwrap_or(0.0), as_f64(&p["y"]).unwrap_or(0.0)]).collect();
        if pad_coords.is_empty() && dst == canonical_planet(&surf) && !local_ai_pads.is_empty() {
            pad_coords = local_ai_pads.to_vec();
        }
        let landing_items: Json = if dst == "fulgora"
            && !self.c.tech().researched("recycling")
            && clean.get("construction-robot").copied().unwrap_or(0) > 0
            && clean.get("logistic-robot").copied().unwrap_or(0) > 0
        {
            let vault_cbot = clean["construction-robot"].max(1);
            json!({"construction-robot": vault_cbot})
        } else {
            Json::Object(items_json.clone())
        };
        let landing = if !pad_coords.is_empty() {
            obj_or_empty(self.c.bridge().call("landing_request", json!({"surface": dst, "pads": pad_coords, "planet": dst, "items": landing_items}))?)
        } else if !all_pads.is_empty() {
            let mut keys: Vec<&String> = clean.keys().collect();
            keys.sort();
            warnings.push(format!("目标星球 {} 仅检测到非 AI 货运着陆台，按人类建筑保护未自动修改，请手动在该着陆台设置 {} 的轨道进口请求", dst, py_repr(&json!(keys))));
            json!({"ok": false, "skipped": "non_ai_pad_only", "pads": all_pads.len()})
        } else {
            warnings.push(format!("目标星球 {} 尚未建造货运着陆台（cargo-landing-pad），平台运抵后货物将暂留在枢纽内", dst));
            json!({"ok": false, "skipped": "no_landing_pad", "pads": 0})
        };
        let mut sorted: Vec<(&String, &i64)> = clean.iter().collect();
        sorted.sort();
        // Load = all requested hub counts (AND). Leftover cargo only satisfies its own
        // hub request; it must never finish another missing item or create an OR escape
        // that is already true on arrival.
        let load: Vec<Json> = sorted
            .iter()
            .map(|(it, cnt)| json!({"type": "item_count", "compare_type": "and", "condition": {"first_signal": {"type": "item", "name": it}, "comparator": ">=", "constant": cnt}}))
            .collect();
        // Unload = minimum dwell AND cargo settled (inactivity). Requiring item == 0
        // would block forever on leftover cargo that no landing pad requests; drop pods
        // unload instantly, so inactivity after arrival means nothing more can unload.
        let mut unload: Vec<Json> = if wait_ticks > 0 {
            let min_dwell = wait_ticks.max(6000);
            let load_inact = wait_ticks.max(3600);
            vec![
                json!({"type": "time", "compare_type": "and", "ticks": min_dwell}),
                json!({"type": "inactivity", "compare_type": "and", "ticks": load_inact}),
            ]
        } else {
            sorted
                .iter()
                .map(|(it, _)| json!({"type": "item_count", "compare_type": "and", "condition": {"first_signal": {"type": "item", "name": it}, "comparator": "=", "constant": 0}}))
                .collect()
        };
        if replenish_bots > 0 {
            let bot_cond = json!({
                "type": "item_count",
                "compare_type": "and",
                "condition": {
                    "first_signal": {"type": "item", "name": "logistic-robot"},
                    "comparator": ">=",
                    "constant": replenish_bots,
                }
            });
            let mut merged_unload = Vec::with_capacity(unload.len() + sorted.len() + 1);
            for (idx, cond) in unload.into_iter().enumerate() {
                if idx > 0 && cond.get("compare_type").and_then(Value::as_str) == Some("or") {
                    merged_unload.push(bot_cond.clone());
                }
                merged_unload.push(cond);
            }
            merged_unload.push(bot_cond);
            unload = merged_unload;
        }
        let hub_bots = st
            .get("hub_items")
            .and_then(|v| v.get("logistic-robot"))
            .and_then(as_i64)
            .unwrap_or(0);
        let schedule = if replenish_bots > 0 && hub_bots < replenish_bots {
            // Put `dst` ("nauvis") first while the freighter still needs to pick up
            // replacement logistic robots, because `set_records` resets Factorio's
            // active stop to #1 (preventing immediate empty departure from Nauvis or
            // stranding at the bot-depleted remote planet).
            json!([{"station": dst, "wait_conditions": unload}, {"station": src, "wait_conditions": load}])
        } else {
            json!([{"station": src, "wait_conditions": load}, {"station": dst, "wait_conditions": unload}])
        };
        let resolved_layout = st
            .get("layout")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .or_else(|| layout_hint.map(str::trim).filter(|s| !s.is_empty()));
        let refreshed_layout = resolved_layout.and_then(|lay_name| {
            let data = self.c.data();
            platform_layout(lay_name, &data).ok()
        });
        let refreshed_stores = refreshed_layout
            .as_ref()
            .map(|lay| lay.hub_stores())
            .filter(|s| !s.is_empty());
        let refreshed_throttle = refreshed_layout
            .as_ref()
            .and_then(|lay| lay.throttle_spec())
            .and_then(|th| {
                let limit = th.get("limit_km_s")?.as_i64()?;
                let mut out = json!({"limit_km_s": limit});
                if let Some(combs) = th.get("combinators").and_then(Value::as_object) {
                    let mut c = Map::new();
                    if let Some(cp) = combs.get("cruise_period").and_then(Value::as_i64) {
                        c.insert("cruise_period".into(), json!(cp));
                    }
                    if let Some(dp) = combs.get("dock_period").and_then(Value::as_i64) {
                        c.insert("dock_period".into(), json!(dp));
                    }
                    if !c.is_empty() {
                        out["combinators"] = Value::Object(c);
                    }
                }
                Some(out)
            });
        let sres = self.set_platform_schedule_with_stores(
            name,
            &schedule,
            Some(paused),
            resolved_layout,
            refreshed_stores.as_ref(),
            refreshed_throttle.as_ref(),
        )?;
        let ok_of = |v: &Json| v.get("ok").map(truthy).unwrap_or(true);
        let ok = ok_of(&requests) && ok_of(&sres);
        let mut sch = sres.as_object().cloned().unwrap_or_default();
        if sch.get("records").is_none() {
            sch.insert("records".into(), schedule);
        }
        let mut out = json!({"ok": ok, "name": name, "from_planet": src, "to_planet": dst, "items": items_json, "requests": requests,
                  "landing": landing, "schedule": Value::Object(sch), "warnings": warnings});
        if let Some(stage) = sres.get("stage").and_then(Value::as_str) {
            if stage == "prepare_departure" || stage == "layout_error" {
                out["stage"] = json!(stage);
                if let Some(dep) = sres.get("departure") {
                    out["departure"] = dep.clone();
                }
            }
        }
        if let Some(error) = sres.get("error").and_then(Value::as_str) {
            out["error"] = json!(error);
        }
        Ok(out)
    }
}

/// 转成文本：字符串原样，其它按 repr 形式。
fn py_str(v: &Json) -> String {
    match v {
        Value::String(s) => s.clone(),
        other => py_repr(other),
    }
}

#[allow(dead_code)]
fn _unused() {
    let _ = as_str_lossy;
}

#[cfg(test)]
mod tests {
    use super::InterplanetaryLogistics;
    use crate::geometry::templates::platform::{platform_layout, stack_of};
    use crate::core::{Bridge, Json, Result, Settings};
    use crate::logistics::LogisticsContext;
    use crate::perception::PerceptionEngine;
    use crate::rules::{gamedata::bundled_space_age, TechState};
    use serde_json::json;
    use std::sync::{Arc, Mutex, RwLock};

    struct RouteScheduleBridge {
        status_layout: Mutex<Option<String>>,
        hub_items: Mutex<Json>,
        schedule_reply: Mutex<Json>,
        schedule_args: Mutex<Vec<Json>>,
        request_args: Mutex<Vec<Json>>,
    }

    impl Bridge for RouteScheduleBridge {
        fn call(&self, cmd: &str, args: Json) -> Result<Json> {
            match cmd {
                "platform_status" => {
                    let mut st = json!({
                        "exists": true,
                        "hub": true,
                        "thrusters": 2,
                        "turrets": {"gun": 6},
                        "hub_items": self.hub_items.lock().unwrap().clone(),
                    });
                    if let Some(lay) = self.status_layout.lock().unwrap().as_ref() {
                        st["layout"] = json!(lay);
                    }
                    Ok(st)
                }
                "platform_requests" => {
                    self.request_args.lock().unwrap().push(args);
                    Ok(json!({"ok": true}))
                }
                "landing_pads" => Ok(json!({"pads": [{"x": 10.0, "y": 20.0, "ai": true}]})),
                "landing_request" => Ok(json!({"ok": true})),
                "platform_schedule" => {
                    self.schedule_args.lock().unwrap().push(args);
                    Ok(self.schedule_reply.lock().unwrap().clone())
                }
                other => Err(crate::core::Error::Command(format!("unexpected cmd {other}"))),
            }
        }
    }

    #[test]
    fn setup_route_surfaces_prepare_departure_stage_for_polling() {
        let bridge = Arc::new(RouteScheduleBridge {
            status_layout: Mutex::new(None),
            hub_items: Mutex::new(json!({})),
            schedule_reply: Mutex::new(json!({
                "ok": true,
                "stage": "prepare_departure",
                "platform_index": 2,
                "departure": {"ready": false, "reason": "awaiting_propellant"}
            })),
            schedule_args: Mutex::new(Vec::new()),
            request_args: Mutex::new(Vec::new()),
        });
        let settings = Arc::new(RwLock::new(Settings {
            surface: "vulcanus".into(),
            ..Default::default()
        }));
        let perception = Arc::new(PerceptionEngine::new(
            settings.clone(),
            bridge.clone(),
            Some(bundled_space_age()),
            Some(TechState::everything()),
        ));
        let ctx = LogisticsContext::new(settings, perception, None, None, None);
        let logi = InterplanetaryLogistics::new(ctx);

        let waiting = logi
            .setup_interplanetary_route(
                "Vulcanus freighter",
                "nauvis",
                "vulcanus",
                &json!({"construction-robot": 20}),
                Some("inner_freighter"),
                1800,
                false,
                &[],
                &[],
            )
            .unwrap();
        assert_eq!(waiting["ok"], true);
        assert_eq!(waiting["stage"], "prepare_departure");
        assert_eq!(waiting["departure"]["reason"], "awaiting_propellant");

        *bridge.schedule_reply.lock().unwrap() = json!({
            "ok": true,
            "paused": false,
            "records_set": 2
        });
        let ready = logi
            .setup_interplanetary_route(
                "Vulcanus freighter",
                "nauvis",
                "vulcanus",
                &json!({"construction-robot": 20}),
                Some("inner_freighter"),
                1800,
                false,
                &[],
                &[],
            )
            .unwrap();
        assert_eq!(ready["ok"], true);
        assert!(ready.get("stage").is_none());
        let src_waits = ready["schedule"]["records"][0]["wait_conditions"]
            .as_array()
            .expect("source stop should include wait_conditions");
        assert!(
            !src_waits.iter().any(|w| w["type"] == "inactivity" && w["compare_type"] == "or"),
            "source load stop must never depart empty on bare OR inactivity: {src_waits:?}"
        );
        let dst_waits = ready["schedule"]["records"][1]["wait_conditions"]
            .as_array()
            .expect("destination stop should include wait_conditions");
        assert!(
            dst_waits.iter().any(|w| {
                w["type"] == "time"
                    && w["compare_type"] == "and"
                    && w["ticks"].as_i64().unwrap_or(0) >= 6000
            }),
            "destination unload stop must enforce a minimum dwell so instant drop-pod unloading does not skip arrival detection: {dst_waits:?}"
        );
        let sent = bridge.schedule_args.lock().unwrap().clone();
        assert_eq!(sent.last().unwrap()["layout"], "inner_freighter");
        assert_eq!(sent.last().unwrap()["hub_stores"]["firearm-magazine"], 1600);
        assert_eq!(sent.last().unwrap()["hub_stores"]["repair-pack"], 100);
        assert_eq!(sent.last().unwrap()["throttle"]["limit_km_s"], 36);
        assert_eq!(sent.last().unwrap()["throttle"]["combinators"]["cruise_period"], 25);
        assert_eq!(sent.last().unwrap()["throttle"]["combinators"]["dock_period"], 300);
        assert!(
            sent.last().unwrap()["throttle"].get("pump").is_none(),
            "schedule throttle refresh must send tuning fields only without overwriting legacy entity coords"
        );

        // Live platform layout from platform_status must take precedence over a stale layout_hint.
        *bridge.status_layout.lock().unwrap() = Some("aquilo_cruiser".into());
        let _ = logi
            .setup_interplanetary_route(
                "Aquilo cruiser",
                "nauvis",
                "aquilo",
                &json!({"rocket-fuel": 100}),
                Some("inner_freighter"),
                1800,
                false,
                &[],
                &[],
            )
            .unwrap();
        let sent_after = bridge.schedule_args.lock().unwrap().clone();
        assert_eq!(sent_after.last().unwrap()["layout"], "aquilo_cruiser");
        assert_eq!(sent_after.last().unwrap()["hub_stores"]["uranium-fuel-cell"], 30);
        assert_eq!(sent_after.last().unwrap()["store_departure_fractions"]["rocket"], 1.0);
        assert_eq!(sent_after.last().unwrap()["way_home_floors"]["rocket"], 760);
        assert_eq!(sent_after.last().unwrap()["way_home_stop"], "aquilo");
        assert!(sent_after.last().unwrap()["hub_stores"].get("firearm-magazine").is_none());
        assert_eq!(sent_after.last().unwrap()["throttle"]["limit_km_s"], 36);
        assert_eq!(sent_after.last().unwrap()["throttle"]["combinators"]["cruise_period"], 25);
        assert_eq!(sent_after.last().unwrap()["throttle"]["combinators"]["dock_period"], 300);
        assert!(
            !dst_waits.iter().any(|w| w["type"] == "inactivity" && w["compare_type"] == "or"),
            "destination unload stop must not bypass unload/dwell via OR inactivity: {dst_waits:?}"
        );
    }

    #[test]
    fn setup_route_reports_propellant_layout_error() {
        let bridge = Arc::new(RouteScheduleBridge {
            status_layout: Mutex::new(Some("aquilo_cruiser".into())),
            hub_items: Mutex::new(json!({})),
            schedule_reply: Mutex::new(json!({
                "ok": false,
                "stage": "layout_error",
                "error": "layout error: first leg needs 5000 of each propellant",
                "departure": {"ready": false, "layout_error": true, "reason": "propellant_layout_error"}
            })),
            schedule_args: Mutex::new(Vec::new()),
            request_args: Mutex::new(Vec::new()),
        });
        let settings = Arc::new(RwLock::new(Settings {
            surface: "nauvis".into(),
            ..Default::default()
        }));
        let perception = Arc::new(PerceptionEngine::new(
            settings.clone(),
            bridge.clone(),
            Some(bundled_space_age()),
            Some(TechState::everything()),
        ));
        let ctx = LogisticsContext::new(settings, perception, None, None, None);
        let logi = InterplanetaryLogistics::new(ctx);
        let out = logi
            .setup_interplanetary_route(
                "Aquilo cruiser",
                "nauvis",
                "aquilo",
                &json!({"rocket": 100}),
                Some("aquilo_cruiser"),
                1800,
                false,
                &[],
                &[],
            )
            .unwrap();
        assert_eq!(out["ok"], false);
        assert_eq!(out["stage"], "layout_error");
        assert!(out["error"].as_str().unwrap().contains("layout error"));
        assert_eq!(out["departure"]["reason"], "propellant_layout_error");
    }

    #[test]
    fn setup_route_reports_actual_applied_records_from_lua() {
        let applied = json!([
            {"station": "nauvis", "wait_conditions": []},
            {"station": "fulgora", "wait_conditions": []},
            {"station": "nauvis", "wait_conditions": []}
        ]);
        let bridge = Arc::new(RouteScheduleBridge {
            status_layout: Mutex::new(Some("inner_freighter".into())),
            hub_items: Mutex::new(json!({})),
            schedule_reply: Mutex::new(json!({"ok": true, "records": applied, "records_set": 3, "stops": 3})),
            schedule_args: Mutex::new(Vec::new()),
            request_args: Mutex::new(Vec::new()),
        });
        let settings = Arc::new(RwLock::new(Settings {
            surface: "nauvis".into(),
            ..Default::default()
        }));
        let perception = Arc::new(PerceptionEngine::new(
            settings.clone(),
            bridge.clone(),
            Some(bundled_space_age()),
            Some(TechState::everything()),
        ));
        let ctx = LogisticsContext::new(settings, perception, None, None, None);
        let logi = InterplanetaryLogistics::new(ctx);
        let out = logi
            .setup_interplanetary_route(
                "Vulcanus freighter",
                "nauvis",
                "fulgora",
                &json!({"construction-robot": 20}),
                Some("inner_freighter"),
                1800,
                false,
                &[],
                &[],
            )
            .unwrap();
        assert_eq!(out["schedule"]["records"].as_array().unwrap().len(), 3);
        assert_eq!(out["schedule"]["records"][1]["station"], "fulgora");
        assert_eq!(out["schedule"]["records"], applied);
    }

    #[test]
    fn setup_route_multi_item_unload_adds_per_item_partial_branches() {
        let bridge = Arc::new(RouteScheduleBridge {
            status_layout: Mutex::new(None),
            hub_items: Mutex::new(json!({})),
            schedule_reply: Mutex::new(json!({
                "ok": true,
                "paused": false,
                "records_set": 2
            })),
            schedule_args: Mutex::new(Vec::new()),
            request_args: Mutex::new(Vec::new()),
        });
        let settings = Arc::new(RwLock::new(Settings {
            surface: "fulgora".into(),
            ..Default::default()
        }));
        let perception = Arc::new(PerceptionEngine::new(
            settings.clone(),
            bridge,
            Some(bundled_space_age()),
            Some(TechState::everything()),
        ));
        let ctx = LogisticsContext::new(settings, perception, None, None, None);
        let logi = InterplanetaryLogistics::new(ctx);

        let res = logi
            .setup_interplanetary_route(
                "Fulgora freighter",
                "fulgora",
                "nauvis",
                &json!({"electromagnetic-science-pack": 500, "holmium-plate": 200}),
                Some("inner_freighter"),
                1800,
                false,
                &[],
                &[],
            )
            .unwrap();
        assert_eq!(res["ok"], true);
        let src_waits = res["schedule"]["records"][0]["wait_conditions"]
            .as_array()
            .expect("source load stop should include wait_conditions");
        assert_eq!(src_waits.len(), 2, "load stop is the AND of requested item counts: {src_waits:?}");
        assert!(src_waits.iter().all(|w| w["type"] == "item_count"
            && w["compare_type"] == "and"
            && w["condition"]["comparator"] == ">="), "load stop must not have leftover-sensitive OR escape branches: {src_waits:?}");
        let dst_waits = res["schedule"]["records"][1]["wait_conditions"]
            .as_array()
            .expect("multi-item destination stop should include wait_conditions");
        assert_eq!(dst_waits.len(), 2, "unload stop is dwell AND inactivity, no per-item zero branches: {dst_waits:?}");
        assert_eq!(dst_waits[0]["type"], "time");
        assert_eq!(dst_waits[0]["compare_type"], "and");
        assert!(dst_waits[0]["ticks"].as_i64().unwrap_or(0) >= 6000);
        assert_eq!(dst_waits[1]["type"], "inactivity");
        assert_eq!(dst_waits[1]["compare_type"], "and");
        assert!(dst_waits[1]["ticks"].as_i64().unwrap_or(0) >= 3600);
        assert!(
            !dst_waits.iter().any(|w| w["type"] == "item_count" && w["condition"]["comparator"] == "="),
            "unload must not require hub item == 0 (leftover cargo nobody requests must not block): {dst_waits:?}"
        );
    }

    #[test]
    fn setup_route_with_source_robot_replenish_sets_and_clears_silo_robots_group_and_dst_waits() {
        let bridge = Arc::new(RouteScheduleBridge {
            status_layout: Mutex::new(Some("inner_freighter".into())),
            hub_items: Mutex::new(json!({})),
            schedule_reply: Mutex::new(json!({
                "ok": true,
                "paused": false,
                "records_set": 2
            })),
            schedule_args: Mutex::new(Vec::new()),
            request_args: Mutex::new(Vec::new()),
        });
        let settings = Arc::new(RwLock::new(Settings {
            surface: "fulgora".into(),
            ..Default::default()
        }));
        let perception = Arc::new(PerceptionEngine::new(
            settings.clone(),
            bridge.clone(),
            Some(bundled_space_age()),
            Some(TechState::everything()),
        ));
        let ctx = LogisticsContext::new(settings, perception, None, None, None);
        let logi = InterplanetaryLogistics::new(ctx);

        let res = logi
            .setup_interplanetary_route_with_robot_replenish(
                "Fulgora freighter",
                "fulgora",
                "nauvis",
                &json!({"electromagnetic-science-pack": 500, "holmium-plate": 200}),
                Some("inner_freighter"),
                1800,
                false,
                &[],
                &[],
                20,
            )
            .unwrap();
        assert_eq!(res["ok"], true);
        let reqs = bridge.request_args.lock().unwrap().clone();
        let bot_req = reqs
            .iter()
            .find(|r| r["clear_group"] == "fai:silo_robots")
            .expect("must emit fai:silo_robots platform_requests");
        assert_eq!(bot_req["planet"], "nauvis");
        assert_eq!(bot_req["items"]["logistic-robot"], 20);
        assert_eq!(bot_req["auto_min_delivery"], true);

        // Hub currently holds 0 logistic-robots (< 20): nauvis must be stop #0 so
        // `set_records` waits at Nauvis (or recalls from Fulgora) to load all 20 robots first.
        assert_eq!(res["schedule"]["records"][0]["station"], "nauvis");
        assert_eq!(res["schedule"]["records"][1]["station"], "fulgora");
        let dst_waits = res["schedule"]["records"][0]["wait_conditions"]
            .as_array()
            .unwrap();
        let bot_conds = dst_waits
            .iter()
            .filter(|w| {
                w["type"] == "item_count"
                    && w["compare_type"] == "and"
                    && w["condition"]["first_signal"]["name"] == "logistic-robot"
                    && w["condition"]["comparator"] == ">="
                    && w["condition"]["constant"] == 20
            })
            .count();
        assert_eq!(
            bot_conds, 1,
            "logistic-robot >= 20 must guard the single unload group on nauvis stop: {dst_waits:?}"
        );

        // Once the freighter already carries >= 20 logistic-robots, keep [fulgora, nauvis]
        // so it flies straight to drop them off at Fulgora without detouring back to Nauvis.
        *bridge.hub_items.lock().unwrap() = json!({"logistic-robot": 20});
        let loaded = logi
            .setup_interplanetary_route_with_robot_replenish(
                "Fulgora freighter",
                "fulgora",
                "nauvis",
                &json!({"electromagnetic-science-pack": 500, "holmium-plate": 200}),
                Some("inner_freighter"),
                1800,
                false,
                &[],
                &[],
                20,
            )
            .unwrap();
        assert_eq!(loaded["ok"], true);
        assert_eq!(loaded["schedule"]["records"][0]["station"], "fulgora");
        assert_eq!(loaded["schedule"]["records"][1]["station"], "nauvis");

        // When source robots are healthy (0 replenish), clear fai:silo_robots and omit wait condition.
        *bridge.hub_items.lock().unwrap() = json!({});
        bridge.request_args.lock().unwrap().clear();
        let healthy = logi
            .setup_interplanetary_route_with_robot_replenish(
                "Fulgora freighter",
                "fulgora",
                "nauvis",
                &json!({"electromagnetic-science-pack": 500, "holmium-plate": 200}),
                Some("inner_freighter"),
                1800,
                false,
                &[],
                &[],
                0,
            )
            .unwrap();
        assert_eq!(healthy["ok"], true);
        assert_eq!(healthy["schedule"]["records"][0]["station"], "fulgora");
        assert_eq!(healthy["schedule"]["records"][1]["station"], "nauvis");
        let reqs2 = bridge.request_args.lock().unwrap().clone();
        let clear_req = reqs2
            .iter()
            .find(|r| r["clear_group"] == "fai:silo_robots")
            .expect("must clear fai:silo_robots when healthy");
        assert_eq!(clear_req["remove_if_empty"], true);
        assert!(clear_req["items"].as_object().unwrap().is_empty());
        let dst_waits2 = healthy["schedule"]["records"][1]["wait_conditions"]
            .as_array()
            .unwrap();
        assert!(
            !dst_waits2.iter().any(|w| w["condition"]["first_signal"]["name"] == "logistic-robot"),
            "healthy route must not wait for logistic-robot: {dst_waits2:?}"
        );
    }

    #[test]
    fn stage15_and_stage16_setup_routes_fit_hub_capacity_from_scenarios() {
        let data = crate::rules::gamedata::bundled_space_age();
        let mut checked = 0usize;
        for name in ["nauvis-aquilo-expedition.json", "nauvis-solar-system-edge.json"] {
            let path = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
                .join("tests/fixtures/routes")
                .join(name);
            let text = std::fs::read_to_string(&path).unwrap();
            let doc: Json = serde_json::from_str(&text).unwrap();
            for call in doc["calls"].as_array().unwrap() {
                if call["tool"] != "space_ops" || call["arguments"]["action"] != "setup_route" {
                    continue;
                }
                let spec = &call["arguments"]["spec"];
                let lay_name = spec["layout_hint"].as_str().unwrap();
                let lay = platform_layout(lay_name, &data).unwrap();
                let cargo_slots: i64 = spec["items"].as_object().unwrap().iter()
                    .map(|(item, n)| {
                        let stack = stack_of(item).max(1);
                        (n.as_i64().unwrap_or(1) + stack - 1) / stack
                    })
                    .sum();
                let store_slots: i64 = lay.hub_stores().iter()
                    .map(|(item, &n)| {
                        let stack = stack_of(item).max(1);
                        (n + stack - 1) / stack
                    })
                    .sum();
                let cap = lay.hub_slots();
                assert!(
                    cargo_slots + store_slots <= cap,
                    "{name} {} {}: cargo {cargo_slots} + stores {store_slots} = {} > hub {cap}",
                    spec["name"], lay_name, cargo_slots + store_slots
                );
                checked += 1;
            }
        }
        assert_eq!(checked, 8, "expected every Stage 15/16 setup_route to be checked");
    }

    #[test]
    fn setup_route_rejects_over_capacity_cargo_with_numbers() {
        let bridge = Arc::new(RouteScheduleBridge {
            status_layout: Mutex::new(None),
            hub_items: Mutex::new(json!({})),
            schedule_reply: Mutex::new(json!({"ok": true, "paused": false, "records_set": 2})),
            schedule_args: Mutex::new(Vec::new()),
            request_args: Mutex::new(Vec::new()),
        });
        let settings = Arc::new(RwLock::new(Settings {
            surface: "nauvis".into(),
            ..Default::default()
        }));
        let perception = Arc::new(PerceptionEngine::new(
            settings.clone(), bridge.clone(), Some(bundled_space_age()),
            Some(TechState::everything()),
        ));
        let ctx = LogisticsContext::new(settings, perception, None, None, None);
        let logi = InterplanetaryLogistics::new(ctx);
        // processing-unit stack 100 -> 8000 = 80 slots + inner_freighter stores 17 = 97 > 79.
        let err = logi.setup_interplanetary_route(
            "Too big", "nauvis", "vulcanus", &json!({"processing-unit": 8000}),
            Some("inner_freighter"), 1800, false, &[], &[],
        ).unwrap_err().to_string();
        assert!(err.contains("80") && err.contains("17") && err.contains("97") && err.contains("79"),
            "error must report cargo/store/total/capacity numbers: {err}");
        assert!(bridge.request_args.lock().unwrap().is_empty(),
            "over-capacity route must fail before platform requests/schedule");
    }

}
