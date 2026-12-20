//! Optional Nauvis discovery. All world mutations go through the normal builder.
use super::{character::Character, district, planning};
use crate::core::{BoxI, Error, Json, JsonExt, Result, Tile};
use crate::geometry::templates::base::Entity;
use crate::logistics::{base::entlikes, reserve, LogisticsContext, Supplier};
use crate::world::{entities_to_asset_records, WorldTransaction};
use serde_json::json;
use std::collections::HashSet;

const MAIN: &str = "bus-main";
const LABEL: &str = "early-radar";

pub(super) fn survey(ctx: &LogisticsContext) -> Result<Json> {
    ctx.bridge()
        .call("radar_survey", json!({"surface":ctx.surface()}))
}

fn eligible(surface: &str, id: &str, mode: &str, ledger: bool, live: u64, spare: f64) -> bool {
    surface == "nauvis"
        && id == MAIN
        && matches!(mode, "instant" | "character")
        && !ledger
        && live == 0
        && spare >= 600_000.
}

pub(super) fn ensure(ctx: &LogisticsContext, mode: &str, trigger: &str) -> Json {
    match place(ctx, mode, trigger) {
        Ok(result) => result,
        Err(err) => {
            eprintln!("早期雷达 {trigger} 跳过，{err}");
            json!({"warning":err.to_string()})
        }
    }
}

fn place(ctx: &LogisticsContext, mode: &str, trigger: &str) -> Result<Json> {
    let surface = ctx.surface();
    let id = ctx.active_district_id();
    if !eligible(&surface, &id, mode, false, 0, 600_000.) {
        return Ok(Json::Null);
    }
    let Some(snapshot) = ctx.snapshot() else {
        return Ok(Json::Null);
    };
    let Some(lease) = snapshot.spatial.districts.get(MAIN) else {
        return Ok(Json::Null);
    };
    if snapshot.assets.assets.values().any(|e| e.name == "radar") {
        return Ok(json!({"existing":true,"record":snapshot.district_data.get(LABEL)}));
    }
    let view = survey(ctx)?;
    let live = view["radars"]
        .as_u64()
        .ok_or_else(|| Error::Command("雷达数量未知".into()))?;
    if live > 0 {
        return Ok(json!({"existing":true,"surface":live}));
    }
    let data = ctx.data();
    let spare = planning::spare_power_w(ctx, &data, &surface).unwrap_or_default();
    if !eligible(&surface, &id, mode, false, live, spare) {
        return Err(Error::Command(format!(
            "可用余量 {:.1} kW，要求至少 600 kW",
            spare / 1000.
        )));
    }
    let nets = ctx
        .bridge()
        .call("pole_networks", json!({"surface":surface}))?;
    let mut generating = nets
        .list_of("networks")
        .iter()
        .filter(|n| n.i64_or("gen_ready", 0) > 0);
    let Some(net) = generating.next() else {
        return Err(Error::Command("主区尚未通电".into()));
    };
    // The budget is surface-wide. Do not borrow headroom from another grid.
    if generating.next().is_some()
        || net.i64_or("starved", 0) > 0
        || net["gen_ready"] != net["gen_total"]
    {
        return Err(Error::Command("电网尚未合并或发电机未全部就绪".into()));
    }
    let ready: HashSet<Tile> = net
        .list_of("poles")
        .iter()
        .filter_map(|p| Some((p[0].as_f64()?.floor() as i64, p[1].as_f64()?.floor() as i64)))
        .collect();
    let worker = ctx.settings().agent_id;
    if mode == "character"
        && Character::new(ctx, worker.clone(), 30.)
            .inventory()?
            .get("radar")
            .copied()
            .unwrap_or(0)
            < 1
    {
        return Err(Error::Command("工程师背包缺少雷达".into()));
    }
    let sup = Supplier::new(ctx.clone())?;
    let mut blocked: Vec<_> = sup
        .keepout()
        .into_iter()
        .map(|(a, b, c, d)| BoxI::new(a, b, c, d))
        .collect();
    blocked.extend(reserve::pending(&snapshot, None));
    blocked.extend(reserve::east_areas(ctx, None));
    blocked.extend(
        snapshot
            .assets
            .assets
            .values()
            .map(|a| BoxI::new(a.x, a.y, a.x + a.w, a.y + a.h)),
    );
    let mut ports = sup.port_reserve();
    let Some(bus) = ctx.bus_state(None) else {
        return Ok(Json::Null);
    };
    for m in bus.modules.iter().chain(bus.detached.iter()) {
        for p in &m.ports {
            ports.insert(p.outside());
        }
    }
    let b = lease.bounds;
    let mut spots = vec![];
    let entities = ctx.bus_entities(None);
    for e in &entities {
        blocked.push(BoxI::new(e.x, e.y, e.x + e.w, e.y + e.h));
    }
    for e in entities {
        let Some(pole) = data.poles.get(&e.name) else {
            continue;
        };
        let center = (e.x + e.w / 2, e.y + e.h / 2);
        if !ready.contains(&center) {
            continue;
        }
        let r = pole.supply_distance.floor() as i64;
        for y in center.1 - r..=center.1 + r {
            for x in center.0 - r..=center.0 + r {
                let area = BoxI::new(x - 1, y - 1, x + 2, y + 2);
                if b.contains_tile((x - 1, y - 1))
                    && b.contains_tile((x + 1, y + 1))
                    && !blocked.iter().any(|v| v.overlaps(&area))
                {
                    spots.push((x - 1, y - 1));
                }
            }
        }
    }
    spots.sort_unstable();
    spots.dedup();
    let grid = ctx.scan_grid(b.x0, b.y0, b.x1, b.y1)?;
    for (x, y) in spots {
        let radar = Entity::new("radar", x, y, 3, 3, 0);
        if !radar
            .tiles()
            .all(|p| grid.at(p) == b'.' && !ports.contains(&p))
        {
            continue;
        }
        let entities = [radar];
        let request = json!({"surface":surface,"mode":mode,"agent":worker,"atomic":true,
            "label":LABEL,"entities":ctx.to_specs(&entities)});
        let check = ctx.bridge().call("check_placement", request.clone())?;
        if check["preflight"]["ok"] != 1 {
            continue;
        }
        let built = ctx.bridge().call("build", request)?;
        let job = built["job"]
            .as_i64()
            .filter(|_| built["accepted"] == true)
            .ok_or_else(|| Error::Command(format!("雷达施工未接受 {built}")))?;
        let status = ctx.wait_job(job, 60.)?;
        if status["state"] != "done" {
            return Err(Error::Command(format!("雷达任务 {job} 待核对 {status}")));
        }
        let record = json!({"trigger":trigger,"at":[x,y],"center":[x as f64+1.5,y as f64+1.5],
            "tick":status["finished_tick"],"before":view,"spare_w":spare,"job":job});
        let mut tx = WorldTransaction::new(LABEL);
        tx.upsert_assets =
            entities_to_asset_records(&entlikes(&entities), "ai", MAIN, LABEL, LABEL, false);
        tx.district_data_updates
            .insert(LABEL.into(), record.clone());
        district::store(ctx)?.commit_tx(&tx, Some(&surface))?;
        eprintln!("早期雷达已建成 {record}");
        return Ok(record);
    }
    Err(Error::Command("主区供电范围内没有可用的 3×3 空地".into()))
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn early_radar_requires_nauvis_power_and_both_absence_checks() {
        let allowed =
            |surface, mode, asset, count, spare| eligible(surface, MAIN, mode, asset, count, spare);
        assert!(allowed("nauvis", "instant", false, 0, 600000.));
        assert!(allowed("nauvis", "character", false, 0, 600001.));
        assert!(!allowed("nauvis", "instant", false, 0, 599999.));
        assert!(!allowed("nauvis", "instant", false, 1, 600000.));
        assert!(!allowed("nauvis", "instant", true, 0, 600000.));
        assert!(!allowed("gleba", "instant", false, 0, 600000.));
        assert!(!allowed("nauvis", "ghost", false, 0, 600000.));
    }
}
