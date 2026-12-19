//! 在位升级：换名表、耗电、发电能力估算。

use crate::core::utils::{as_f64, as_i64, py_round, truthy, Json, JsonExt};
use crate::geometry::templates::base::{is_splitter, is_ug, Entity, E, W};
use crate::geometry::templates::solar::{storage_per_panel_mj, sustain_kw, ACC_MJ, AVG, PANEL_KW};
use crate::rules::gamedata::GameData;
use crate::rules::tech::{tiers, TechState, TIERS};
use indexmap::IndexMap;
use serde_json::{json, Value};
use std::collections::{BTreeMap, HashSet};

pub const UPGRADE_KINDS: [&str; 4] = ["assembler", "furnace", "inserter", "belt"];
pub const SA_BELT_TOP: &str = "turbo-transport-belt";
pub const SA_INSERTER_PAIRS: [(&str, &str); 1] = [("bulk-inserter", "stack-inserter")];
pub const STEAM_ENGINE_PER_BOILER: i64 = 2;
pub const POWER_HEADROOM: f64 = 0.95;
pub const HX_THERMAL_W: f64 = 10_000_000.0;
pub const HEATING_TOWER_THERMAL_W: f64 = 40_000_000.0;
pub const FUSION_REACTOR_BASE_W: f64 = 100_000_000.0;
pub const FUSION_GEN_W: f64 = 50_000_000.0;
pub const LIGHTNING_ROD_AVG_W: f64 = 1_500_000.0;
pub const LIGHTNING_COLLECTOR_AVG_W: f64 = 3_000_000.0;
pub const FULGORA_ACC_SUSTAIN_W: f64 = 55_000.0;

pub fn upgrade_hint_entities() -> HashSet<String> {
    let mut s: HashSet<String> = UPGRADE_KINDS.iter().flat_map(|k| tiers(k).iter().map(|t| t.to_string())).collect();
    s.insert(SA_BELT_TOP.into());
    for (_, hi) in SA_INSERTER_PAIRS {
        s.insert(hi.into());
    }
    s
}

fn inserter_kw(name: &str) -> Option<f64> {
    match name {
        "inserter" => Some(13.2),
        "fast-inserter" => Some(46.0),
        "bulk-inserter" => Some(20.0),
        "long-handed-inserter" => Some(20.0),
        "stack-inserter" => Some(336.0),
        _ => None,
    }
}

fn upgrade_tiers(kind: &str, data: &GameData) -> Vec<String> {
    match kind {
        "belt" => std::iter::once(SA_BELT_TOP).chain(tiers("belt").iter().copied()).filter(|t| data.belts.contains_key(*t)).map(|s| s.to_string()).collect(),
        "inserter" => tiers("inserter").iter().filter(|t| data.inserter_of(t).is_some()).map(|s| s.to_string()).collect(),
        _ => tiers(kind).iter().filter(|t| data.machine_of(t).is_some()).map(|s| s.to_string()).collect(),
    }
}

pub fn best_upgrade_tier(kind: &str, tech: &TechState, data: &GameData) -> String {
    let ts = upgrade_tiers(kind, data);
    for t in &ts {
        if tech.entity_enabled(t, data) {
            return t.clone();
        }
    }
    ts.last().cloned().unwrap_or_else(|| tech.best(kind, data, None))
}

fn same_size(data: &GameData, a: &str, b: &str) -> bool {
    match (data.size_of(a), data.size_of(b)) {
        (Ok(x), Ok(y)) => x == y,
        _ => false,
    }
}

pub fn tier_map(tech: &TechState, data: &GameData, kinds: &[&str]) -> IndexMap<String, String> {
    let mut out = IndexMap::new();
    for kind in kinds {
        let ts = upgrade_tiers(kind, data);
        if ts.is_empty() {
            continue;
        }
        let best = best_upgrade_tier(kind, tech, data);
        if !tech.entity_enabled(&best, data) {
            continue;
        }
        let pos = ts.iter().position(|t| *t == best).map(|p| p + 1).unwrap_or(ts.len());
        for t in &ts[pos..] {
            if *kind == "belt" {
                if same_size(data, t, &best) {
                    out.insert(t.clone(), best.clone());
                }
                if let (Ok(u0), Ok(u1)) = (data.underground_for(t), data.underground_for(&best)) {
                    if same_size(data, &u0, &u1) {
                        out.insert(u0, u1);
                    }
                }
                if let (Ok(s0), Ok(s1)) = (data.splitter_for(t), data.splitter_for(&best)) {
                    if same_size(data, &s0, &s1) {
                        out.insert(s0, s1);
                    }
                }
            } else if same_size(data, t, &best) {
                out.insert(t.clone(), best.clone());
            }
        }
        if *kind == "inserter" {
            for (lo, hi) in SA_INSERTER_PAIRS {
                if data.inserter_of(lo).is_some() && data.inserter_of(hi).is_some() && tech.entity_enabled(hi, data) && same_size(data, lo, hi) {
                    out.insert(lo.into(), hi.into());
                }
            }
        }
    }
    out
}

pub fn retier(ents: &[Entity], m: &IndexMap<String, String>) -> Vec<Entity> {
    if m.is_empty() {
        return ents.to_vec();
    }
    ents.iter()
        .map(|e| match m.get(&e.name) {
            Some(n) => {
                let mut x = e.clone();
                x.name = n.clone();
                x
            }
            None => e.clone(),
        })
        .collect()
}

pub fn compose(old: &IndexMap<String, String>, new: &IndexMap<String, String>) -> IndexMap<String, String> {
    let mut out: IndexMap<String, String> = old.iter().map(|(k, v)| (k.clone(), new.get(v).cloned().unwrap_or_else(|| v.clone()))).collect();
    for (k, v) in new {
        out.entry(k.clone()).or_insert_with(|| v.clone());
    }
    out.into_iter().filter(|(k, v)| k != v).collect()
}

pub fn kind_of(name: &str, data: &GameData) -> String {
    if is_ug(name) || is_splitter(name) || data.belts.contains_key(name) {
        return "belt".into();
    }
    if data.inserter_of(name).is_some() {
        return "inserter".into();
    }
    for (k, ts) in TIERS {
        if ts.contains(&name) {
            return k.to_string();
        }
    }
    "other".into()
}

pub fn entity_kw(name: &str, data: &GameData) -> f64 {
    if let Some(m) = data.machine_of(name) {
        if m.energy == "electric" {
            if let Some(w) = m.power_w.filter(|w| *w != 0.0) {
                return w / 1000.0;
            }
        }
    }
    if let Some(i) = data.inserter_of(name) {
        if i.electric {
            return inserter_kw(name).unwrap_or(20.0);
        }
    }
    0.0
}

pub fn machine_speed(name: &str, data: &GameData) -> f64 {
    if let Some(m) = data.machine_of(name) {
        return m.speed;
    }
    if let Some(b) = data.belts.get(name) {
        return b.items_per_s;
    }
    data.inserter_of(name).map(|i| i.items_per_s(1)).unwrap_or(0.0)
}

pub fn upgrade_items(current: &[Entity], m: &IndexMap<String, String>) -> Vec<(Entity, Entity)> {
    let mut seen: HashSet<(i64, i64, String)> = HashSet::new();
    let mut out = Vec::new();
    for e in current {
        let Some(to) = m.get(&e.name).filter(|t| **t != e.name) else { continue };
        if !seen.insert((e.x, e.y, e.name.clone())) {
            continue;
        }
        let mut n = e.clone();
        n.name = to.clone();
        out.push((e.clone(), n));
    }
    let (mut ugs, rest): (Vec<_>, Vec<_>) = out.into_iter().partition(|p| p.0.ug.as_deref().map(|u| !u.is_empty()).unwrap_or(false));
    ugs.sort_by_key(|p| if p.0.d == E || p.0.d == W { (p.0.d, p.0.y, p.0.x) } else { (p.0.d, p.0.x, p.0.y) });
    rest.into_iter().chain(ugs).collect()
}

/// Keep each shared trunk (including underground pairs) in one atomic request.
/// Moving a whole group across the batch boundary preserves order within it.
pub(crate) fn upgrade_batches(
    pairs: &[(Entity, Entity)],
    owners: &std::collections::HashMap<(i64,i64), usize>,
    limit: usize,
) -> Vec<Vec<usize>> {
    let mut groups: IndexMap<usize, Vec<usize>> = IndexMap::new();
    let mut free=vec![];
    for (i,(old,_)) in pairs.iter().enumerate() {
        if let Some(id) = owners.get(&old.tile()) {
            groups.entry(*id).or_default().push(i);
        } else {
            free.push(i);
        }
    }
    let mut batches=vec![];
    let mut batch=vec![];
    for group in groups.into_values().chain(free.into_iter().map(|i|vec![i])) {
        if !batch.is_empty() && batch.len()+group.len()>limit {
            batches.push(std::mem::take(&mut batch));
        }
        batch.extend(group);
    }
    if !batch.is_empty(){ batches.push(batch); }
    batches
}

pub fn summarize(pairs: &[(Entity, Entity)], data: &GameData) -> Json {
    let mut groups: serde_json::Map<String, Value> = serde_json::Map::new();
    let mut kw = 0.0;
    let mut bom: BTreeMap<String, i64> = BTreeMap::new();
    for (old, new) in pairs {
        let key = format!("{}->{}", old.name, new.name);
        let g = groups.entry(key).or_insert_with(|| json!({"kind": kind_of(&old.name, data), "n": 0}));
        g["n"] = json!(g["n"].as_i64().unwrap_or(0) + 1);
        let (s0, s1) = (machine_speed(&old.name, data), machine_speed(&new.name, data));
        if s0 > 0.0 && s1 > 0.0 {
            g["speed_x"] = json!(py_round(s1 / s0, 2));
        }
        kw += entity_kw(&new.name, data) - entity_kw(&old.name, data);
        *bom.entry(new.name.clone()).or_insert(0) += 1;
    }
    json!({"groups": groups, "delta_kw": py_round(kw, 1), "bom": bom})
}

fn solar_mult(budget: &Json, data: &GameData, surface: Option<&str>) -> f64 {
    if let Some(v) = budget.opt("surface_solar_mult").and_then(as_f64) {
        return v.max(0.0);
    }
    let surf = surface.map(|s| s.to_string()).or_else(|| budget.opt("surface").filter(|v| truthy(v)).map(crate::core::utils::as_str_lossy));
    if let Some(s) = surf.filter(|s| !s.is_empty()) {
        let props = data.surface_properties(&s);
        return (props.get("solar-power").copied().unwrap_or(100.0) / 100.0).max(0.0);
    }
    1.0
}

fn ival(v: &Json, k: &str) -> i64 {
    v.opt(k).filter(|x| truthy(x)).and_then(as_i64).unwrap_or(0)
}

/// 发电机组满载出力（兼容原版与 Space Age 全行星能源）。
pub fn power_capacity_w(budget: &Json, data: &GameData, surface: Option<&str>) -> f64 {
    let gens = budget.obj("generators").cloned().unwrap_or_default();
    let sm = solar_mult(budget, data, surface);
    let (mut steam_w, mut steam_n, mut turb_w, mut fusion_w, mut other) = (0.0, 0i64, 0.0, 0.0, 0.0);
    let accs_raw = budget.opt("accumulators").and_then(as_i64);
    let has_gl = gens.contains_key("lightning-rod") || gens.contains_key("lightning-collector");
    let mut rods = if has_gl { 0 } else { ival(budget, "lightning_rods") };
    let mut cols = if has_gl { 0 } else { ival(budget, "lightning_collectors") };
    let generic = if has_gl { 0 } else { ival(budget, "lightning_attractors") };
    for (name, g) in &gens {
        if !g.is_object() {
            continue;
        }
        let w = g.f64_or("w", 0.0);
        let n = g.i64_or("n", 0);
        match name.as_str() {
            "steam-engine" => {
                steam_w += w;
                steam_n += n;
            }
            "steam-turbine" => turb_w += w,
            "fusion-generator" => fusion_w += if w > 0.0 { w } else { n as f64 * FUSION_GEN_W },
            "lightning-rod" => rods += n,
            "lightning-collector" => cols += n,
            "solar-panel" => {
                if n <= 0 || sm <= 0.0 {
                    continue;
                }
                match accs_raw {
                    None => other += n as f64 * PANEL_KW * sm * 1000.0 * AVG,
                    Some(a) if (sm - 1.0).abs() < 1e-9 => other += sustain_kw(n, a) * 1000.0,
                    Some(a) => {
                        let (mut lo, mut hi) = (0.0, AVG);
                        for _ in 0..40 {
                            let mid = (lo + hi) / 2.0;
                            if n as f64 * sm * storage_per_panel_mj(mid, 840) <= a as f64 * ACC_MJ + 1e-9 {
                                lo = mid;
                            } else {
                                hi = mid;
                            }
                        }
                        other += n as f64 * PANEL_KW * sm * lo * 1000.0;
                    }
                }
            }
            _ => other += w,
        }
    }
    if steam_n != 0 {
        let per = steam_w / steam_n as f64;
        let usable = steam_n.min(ival(budget, "boilers") * STEAM_ENGINE_PER_BOILER);
        steam_w = per * usable as f64;
    }
    if turb_w != 0.0 && ival(budget, "acid_steam_plants") <= 0 {
        if let Some(h) = budget.opt("heat_exchangers").and_then(as_i64) {
            turb_w = turb_w.min(h as f64 * HX_THERMAL_W);
        }
        let towers = ival(budget, "heating_towers");
        let reactors = ival(budget, "reactors");
        if towers > 0 && reactors == 0 {
            turb_w = turb_w.min(towers as f64 * HEATING_TOWER_THERMAL_W);
        }
    }
    if fusion_w != 0.0 {
        if let Some(fr) = budget.opt("fusion_reactors").and_then(as_i64) {
            let per = budget.opt("fusion_reactor_w").filter(|v| truthy(v)).and_then(as_f64).unwrap_or(FUSION_REACTOR_BASE_W);
            fusion_w = fusion_w.min(fr as f64 * per);
        }
    }
    let mut lw = 0.0;
    if rods != 0 || cols != 0 || generic != 0 {
        let cap = rods as f64 * LIGHTNING_ROD_AVG_W + cols as f64 * LIGHTNING_COLLECTOR_AVG_W + generic as f64 * LIGHTNING_ROD_AVG_W;
        lw = match accs_raw {
            Some(a) => cap.min(a as f64 * FULGORA_ACC_SUSTAIN_W),
            None => cap * 0.5,
        };
    }
    steam_w + turb_w + fusion_w + lw + other
}
