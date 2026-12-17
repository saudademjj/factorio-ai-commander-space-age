use super::{
    base::{check_power, Layout, Port, E, N, S, W},
    production::{Labs, Tiers},
    sa_machines::{ensure_connected_power, HEATING_TOWER},
};
use crate::core::{Error, Result};
use crate::rules::GameData;
use indexmap::IndexMap;
use serde::{Deserialize, Serialize};
use serde_json::json;
use std::collections::HashSet;

pub(crate) const LAB: &str = "biolab";
pub(crate) const STANDARD_LAB: &str = "lab";
const LONG: &str = "long-handed-inserter";
const SPOILAGE: &str = "spoilage";

#[derive(Deserialize, Serialize)]
pub(crate) struct Biolabs {
    pub labs: i64,
    pub packs: Vec<String>,
    #[serde(default)]
    pub rates: IndexMap<String, f64>,
    #[serde(default = "fast")]
    pub chain_inserter: String,
    #[serde(default)]
    pub modules: Vec<String>,
    #[serde(default = "purge")]
    pub spoilage_purge: bool,
    #[serde(flatten)]
    pub tiers: Tiers,
}

fn fast() -> String {
    "fast-inserter".into()
}

fn purge() -> bool {
    true
}

pub(crate) fn build(spec: &Biolabs, data: &GameData) -> Result<Layout> {
    build_with_enabled(spec, data, &|_| true)
}

pub(crate) fn build_with_enabled(
    spec: &Biolabs,
    data: &GameData,
    enabled: &dyn Fn(&str) -> bool,
) -> Result<Layout> {
    build_array(spec, data, LAB, enabled)
}

fn enabled_spoilage_chest(
    data: &GameData,
    enabled: &dyn Fn(&str) -> bool,
) -> Option<&'static str> {
    ["steel-chest", "iron-chest", "wooden-chest"]
        .into_iter()
        .find(|name| data.has_size(name) && enabled(name))
}

/// A lab chain's spoilage drain keeps its chest buffer, but surplus spoilage must
/// never be capped by that finite chest. Add an inserter from the chest into an adjacent
/// heating tower (3x3) so the chest burns empty continuously (including on Aquilo: the
/// heating tower only needs pressure >= 10, and all planets meet that requirement).
fn add_spoilage_burner(
    lay: &mut Layout,
    data: &GameData,
    chest_x: i64,
    chest_y: i64,
    inserter: &str,
    enabled: &dyn Fn(&str) -> bool,
) -> Result<()> {
    if !data.has_size(HEATING_TOWER) || !enabled(HEATING_TOWER) {
        lay.warnings.push(format!(
            "未解锁 {HEATING_TOWER}，腐料排渣加热塔部件已省略（仅保留有限缓冲箱）"
        ));
        return Ok(());
    }
    lay.place_with(data, inserter, chest_x + 1, chest_y, W, "spoilage", |e| {
        e.filter = Some(SPOILAGE.into());
        e.spoil_priority = Some("spoiled-first".into());
    })?;
    lay.place(data, HEATING_TOWER, chest_x + 2, chest_y - 1, N, "spoilage")?;
    Ok(())
}

#[allow(dead_code)]
pub(crate) fn build_standard(spec: Labs, data: &GameData) -> Result<Layout> {
    build_standard_with_enabled(spec, data, &|_| true)
}

pub(crate) fn build_standard_with_enabled(
    spec: Labs,
    data: &GameData,
    enabled: &dyn Fn(&str) -> bool,
) -> Result<Layout> {
    build_dual_lane_standard(
        &Biolabs {
            labs: spec.labs,
            packs: spec.packs,
            rates: spec.rates,
            chain_inserter: spec.chain_inserter,
            modules: vec![],
            spoilage_purge: true,
            tiers: spec.tiers,
        },
        data,
        enabled,
    )
}

/// 纯原版 3×3 标准实验室 1–12 瓶阵列（不依赖 biolab 或 requester-chest）：
/// - 最多 6 条双半带侧汇传送带（北侧 3 路 + 西侧最多 3 路 = 12 种科技包），输入口全按 3 格等距排布；
/// - 含易腐 `agricultural-science-pack` 时固定走西侧最南一路（<=11 瓶时独享单带）并在带尾加装 `spoilage` 过滤排腐臂汇入排腐带，防止带尾腐烂卡死；
/// - 实验室间用双快速串联臂 + 每台实验室自带 `spoilage` 过滤排腐。
fn build_dual_lane_standard(spec: &Biolabs, data: &GameData, enabled: &dyn Fn(&str) -> bool) -> Result<Layout> {
    let (lab_width, lab_height) = data.size_of(STANDARD_LAB)?;
    let max_packs: usize = 12;
    if !(1..=32).contains(&spec.labs)
        || lab_width != 3
        || lab_height != 3
        || !(1..=max_packs).contains(&spec.packs.len())
        || spec.packs.iter().collect::<HashSet<_>>().len() != spec.packs.len()
        || spec.packs.iter().any(|pack| !data.lab_inputs.contains(pack))
        || spec.rates.values().any(|rate| !rate.is_finite() || *rate < 0.0)
    {
        return Err(Error::Command(format!(
            "{STANDARD_LAB} 需要 1–32 座实验室和 1–{max_packs} 种不同的科技包"
        )));
    }
    const AGRI: &str = "agricultural-science-pack";
    let has_agri = spec.packs.iter().any(|p| p == AGRI);
    let non_agri: Vec<String> = spec.packs.iter().filter(|p| p.as_str() != AGRI).cloned().collect();
    let mut channels: Vec<(String, Option<String>)> = Vec::new();
    if has_agri {
        if non_agri.len() <= 10 {
            for pair in non_agri.chunks(2) {
                channels.push((pair[0].clone(), pair.get(1).cloned()));
            }
            channels.push((AGRI.into(), None));
        } else {
            for pair in non_agri[..10].chunks(2) {
                channels.push((pair[0].clone(), pair.get(1).cloned()));
            }
            channels.push((non_agri[10].clone(), Some(AGRI.into())));
        }
    } else {
        for pair in spec.packs.chunks(2) {
            channels.push((pair[0].clone(), pair.get(1).cloned()));
        }
    }
    let (top_ch, west_ch): (Vec<(String, Option<String>)>, Vec<(String, Option<String>)>) =
        if channels.len() <= 3 {
            if has_agri {
                let agri = channels.pop().unwrap();
                (channels, vec![agri])
            } else {
                (channels, Vec::new())
            }
        } else {
            let west = channels.split_off(3);
            (channels, west)
        };
    let west_span: i64 = west_ch
        .iter()
        .map(|(_, second)| if second.is_some() { 6 } else { 3 })
        .sum();
    let x0 = west_span.max(2);
    let y0: i64 = 6;
    let pole = &spec.tiers.pole;
    let belt = &spec.tiers.belt;
    let arm = &spec.tiers.inserter;
    let mut lay = Layout {
        name: "lab_chain".into(),
        ..Default::default()
    };
    let port = |pack: &str, x: i64| {
        Port::new(
            "in",
            pack,
            vec![pack.to_owned()],
            x,
            0,
            S,
            spec.rates.get(pack).copied().unwrap_or_default(),
        )
    };

    let mut cursor_left = x0;
    for (t, (first, second)) in top_ch.iter().enumerate() {
        let t = t as i64;
        let target = x0 + t;
        let turn_row = 2 + t;
        let x_m = if let Some(b) = second {
            let px_a = cursor_left;
            let xm = cursor_left + 1;
            let px_b = cursor_left + 3;
            cursor_left += 6;
            lay.place(data, belt, px_a, 0, S, "in")?;
            lay.place(data, belt, px_a, 1, E, "in")?;
            lay.place(data, belt, px_b, 0, S, "in")?;
            lay.place(data, belt, px_b, 1, W, "in")?;
            lay.place(data, belt, px_b - 1, 1, W, "in")?;
            lay.place(data, belt, xm, 1, S, "in")?;
            lay.ports.push(port(first, px_a));
            lay.ports.push(port(b, px_b));
            xm
        } else {
            let xm = cursor_left;
            cursor_left += 3;
            lay.place(data, belt, xm, 0, S, "in")?;
            lay.place(data, belt, xm, 1, S, "in")?;
            lay.ports.push(port(first, xm));
            xm
        };
        if x_m == target {
            lay.belt_line(
                data,
                belt,
                &(2..=(y0 - 2)).map(|y| (target, y)).collect::<Vec<_>>(),
                S,
                "in",
            )?;
        } else {
            if turn_row > 2 {
                lay.belt_line(
                    data,
                    belt,
                    &(2..turn_row).map(|y| (x_m, y)).collect::<Vec<_>>(),
                    S,
                    "in",
                )?;
            }
            lay.belt_line(
                data,
                belt,
                &((target + 1)..=x_m).rev().map(|x| (x, turn_row)).collect::<Vec<_>>(),
                W,
                "in",
            )?;
            lay.belt_line(
                data,
                belt,
                &(turn_row..=(y0 - 2)).map(|y| (target, y)).collect::<Vec<_>>(),
                S,
                "in",
            )?;
        }
        lay.place(data, arm, target, y0 - 1, N, "in")?;
    }

    let west_rows: Vec<i64> = match west_ch.len() {
        0 => vec![],
        1 => vec![y0 + 2],
        2 => vec![y0 + 1, y0 + 2],
        _ => vec![y0, y0 + 1, y0 + 2],
    };
    let mut cursor_right = x0 - 3;
    for (idx, ((first, second), &row)) in west_ch.iter().zip(&west_rows).enumerate() {
        let is_agri_channel = has_agri && idx + 1 == west_ch.len();
        let x_m = if let Some(b) = second {
            let px_b = cursor_right;
            let xm = cursor_right - 2;
            let px_a = cursor_right - 3;
            cursor_right -= 6;
            lay.place(data, belt, px_a, 0, S, "in")?;
            lay.place(data, belt, px_a, 1, E, "in")?;
            lay.place(data, belt, px_b, 0, S, "in")?;
            lay.place(data, belt, px_b, 1, W, "in")?;
            lay.place(data, belt, px_b - 1, 1, W, "in")?;
            lay.place(data, belt, xm, 1, S, "in")?;
            lay.ports.push(port(first, px_a));
            lay.ports.push(port(b, px_b));
            xm
        } else {
            let xm = cursor_right;
            cursor_right -= 3;
            lay.place(data, belt, xm, 0, S, "in")?;
            lay.place(data, belt, xm, 1, S, "in")?;
            lay.ports.push(port(first, xm));
            xm
        };
        lay.belt_line(
            data,
            belt,
            &(2..row).map(|y| (x_m, y)).collect::<Vec<_>>(),
            S,
            "in",
        )?;
        if is_agri_channel && spec.spoilage_purge {
            lay.belt_line(
                data,
                belt,
                &(x_m..=(x0 - 3)).map(|x| (x, row)).collect::<Vec<_>>(),
                E,
                "in",
            )?;
            lay.place(data, belt, x0 - 2, row, S, "in")?;
            lay.place(data, belt, x0 - 2, row + 1, S, "in")?;
            lay.place_with(data, arm, x0 - 1, row + 1, W, "spoilage", |e| {
                e.filter = Some(SPOILAGE.into());
                e.spoil_priority = Some("spoiled-first".into());
            })?;
            lay.place(data, belt, x0, row + 1, S, "spoilage")?;
        } else {
            lay.belt_line(
                data,
                belt,
                &(x_m..=(x0 - 2)).map(|x| (x, row)).collect::<Vec<_>>(),
                E,
                "in",
            )?;
        }
        let entry_arm = if is_agri_channel && spec.chain_inserter == "bulk-inserter" {
            &spec.chain_inserter
        } else {
            arm
        };
        lay.place(data, entry_arm, x0 - 1, row, W, "in")?;
    }

    let stride = lab_width + 1;
    let middle = y0 + lab_height / 2;
    let spoilage_column = lab_width - 1;
    let spoilage_row = y0 + lab_height + 1;
    for index in 0..spec.labs {
        let x = x0 + stride * index;
        lay.place_with(data, STANDARD_LAB, x, y0, N, STANDARD_LAB, |lab| {
            lab.modules = (!spec.modules.is_empty()).then(|| spec.modules.clone());
        })?;
        if index > 0 {
            lay.place(data, &spec.chain_inserter, x - 1, middle - 1, W, "chain")?;
            lay.place(data, &spec.chain_inserter, x - 1, middle + 1, W, "chain")?;
            lay.place(data, pole, x - 1, middle, N, "power")?;
        }
        if spec.spoilage_purge {
            lay.place_with(data, arm, x + spoilage_column, spoilage_row - 1, N, "spoilage", |e| {
                e.filter = Some(SPOILAGE.into());
                e.spoil_priority = Some("spoiled-first".into());
            })?;
        }
    }
    let last = x0 + stride * (spec.labs - 1);
    if spec.spoilage_purge {
        let end = last + lab_width;
        let belt_start = if has_agri { x0 } else { x0 + spoilage_column };
        lay.belt_line(
            data,
            belt,
            &(belt_start..=end).map(|x| (x, spoilage_row)).collect::<Vec<_>>(),
            E,
            "spoilage",
        )?;
        lay.place(data, arm, end + 1, spoilage_row, W, "spoilage")?;
        if let Some(chest) = enabled_spoilage_chest(data, enabled) {
            lay.place(data, chest, end + 2, spoilage_row, N, "spoilage")?;
            add_spoilage_burner(&mut lay, data, end + 2, spoilage_row, arm, enabled)?;
        } else {
            lay.warnings.push(
                "未解锁 steel-chest/iron-chest/wooden-chest 中任何箱子，腐料排渣缓冲箱与加热塔已省略"
                    .into(),
            );
        }
    }
    for (x, y) in [
        (x0 - 1, y0 - 1),
        (x0 + lab_width, y0 - 1),
        (x0 + 1, y0 + lab_height),
        (last + lab_width, middle),
        (last + lab_width + 1, spoilage_row - 1),
    ] {
        if x >= 0 && !lay.occupied((x, y)) {
            lay.place(data, pole, x, y, N, "power")?;
        }
    }
    ensure_connected_power(&mut lay, data, pole)?;
    let power = check_power(&lay, data, &[]);
    if !power.ok() {
        return Err(Error::Command(format!(
            "{STANDARD_LAB} 无法完整覆盖电网 {power:?}"
        )));
    }
    let (width, height) = lay.size();
    lay.info = crate::world::store::map_from(json!({
        "kind": "lab_chain",
        "labs": spec.labs,
        "packs": spec.packs,
        "width": width,
        "height": height,
        "science_drain": data.machine_of(STANDARD_LAB).map_or(1.0, |lab| lab.science_drain)
    }));
    Ok(lay)
}

fn build_array(spec: &Biolabs, data: &GameData, machine: &str, enabled: &dyn Fn(&str) -> bool) -> Result<Layout> {
    let (lab_width, lab_height) = data.size_of(machine)?;
    let max_packs = (lab_width + lab_height + 2).min(12) as usize;
    let biological = machine == LAB;
    let kind = if biological { "sa_biolab" } else { "lab_chain" };
    if !(1..=32).contains(&spec.labs)
        || lab_width < 3
        || lab_height < 3
        || !(1..=max_packs).contains(&spec.packs.len())
        || spec.packs.iter().collect::<HashSet<_>>().len() != spec.packs.len()
        || spec
            .packs
            .iter()
            .any(|pack| !data.lab_inputs.contains(pack))
        || spec
            .rates
            .values()
            .any(|rate| !rate.is_finite() || *rate < 0.0)
    {
        return Err(Error::Command(format!(
            "{machine} 需要 1–32 座实验室和 1–{max_packs} 种不同的科技包"
        )));
    }
    let pole = if biological && spec.tiers.pole == "small-electric-pole"
        && data.poles.contains_key("medium-electric-pole")
    {
        "medium-electric-pole"
    } else {
        &spec.tiers.pole
    };
    let belt = &spec.tiers.belt;
    let arm = &spec.tiers.inserter;
    let top = &spec.packs[..spec.packs.len().min(lab_width as usize)];
    let west = &spec.packs[top.len()..spec.packs.len().min(top.len() + lab_height as usize)];
    let south = &spec.packs[top.len() + west.len()..];
    let (x0, y0) = (3 * (west.len() + south.len()) as i64, top.len() as i64 + 2);
    let mut lay = Layout {
        name: if biological { "biolab_array" } else { kind }.into(),
        ..Default::default()
    };
    let port = |pack: &str, x| {
        Port::new(
            "in",
            pack,
            vec![pack.to_owned()],
            x,
            0,
            S,
            spec.rates.get(pack).copied().unwrap_or_default(),
        )
    };
    for (index, pack) in top.iter().enumerate() {
        let index = index as i64;
        let (x, target) = (x0 + 3 * index, x0 + index);
        if index > 0 {
            lay.belt_line(
                data,
                belt,
                &(0..index).map(|y| (x, y)).collect::<Vec<_>>(),
                S,
                "in",
            )?;
            lay.belt_line(
                data,
                belt,
                &((target + 1)..=x)
                    .rev()
                    .map(|x| (x, index))
                    .collect::<Vec<_>>(),
                W,
                "in",
            )?;
        }
        lay.belt_line(
            data,
            belt,
            &(index..y0 - 1).map(|y| (target, y)).collect::<Vec<_>>(),
            S,
            "in",
        )?;
        lay.place(data, arm, target, y0 - 1, N, "in")?;
        lay.ports.push(port(pack, x));
    }
    for (index, pack) in west.iter().chain(south).enumerate() {
        let x = x0 - 3 * (index as i64 + 1);
        let (row, reach, arm_anchor, dir, arm_name) = if index < west.len() {
            let y = y0 + index as i64;
            (y, x0 - 1, (x0 - 1, y), W, arm.as_str())
        } else {
            let south_index = (index - west.len()) as i64;
            let arm_x = x0 + if lab_width >= 4 { 1 } else { 0 } + south_index;
            let arm_y = y0 + lab_height;
            (arm_y + 1 + south_index, arm_x + 1, (arm_x, arm_y), S,
                if south_index == 0 { arm.as_str() } else { LONG })
        };
        lay.belt_line(
            data,
            belt,
            &(0..row).map(|y| (x, y)).collect::<Vec<_>>(),
            S,
            "in",
        )?;
        lay.belt_line(
            data,
            belt,
            &(x..reach).map(|x| (x, row)).collect::<Vec<_>>(),
            E,
            "in",
        )?;
        lay.place(data, arm_name, arm_anchor.0, arm_anchor.1, dir, "in")?;
        lay.ports.push(port(pack, x));
    }
    let stride = lab_width + 1;
    let middle = y0 + lab_height / 2;
    let spoilage_column = lab_width - 1;
    let spoilage_row = y0 + lab_height + 1;
    for index in 0..spec.labs {
        let x = x0 + stride * index;
        lay.place_with(data, machine, x, y0, N, machine, |lab| {
            lab.modules = (!spec.modules.is_empty()).then(|| spec.modules.clone());
        })?;
        if index > 0 {
            lay.place(data, &spec.chain_inserter, x - 1, middle - 1, W, "chain")?;
            lay.place(data, &spec.chain_inserter, x - 1, middle + 1, W, "chain")?;
            lay.place(data, pole, x - 1, middle, N, "power")?;
        }
        if spec.spoilage_purge {
            lay.place_with(data, arm, x + spoilage_column, spoilage_row - 1, N, "spoilage", |e| {
                e.filter = Some(SPOILAGE.into());
                e.spoil_priority = Some("spoiled-first".into());
            })?;
        }
    }
    let last = x0 + stride * (spec.labs - 1);
    if spec.spoilage_purge {
        let end = last + lab_width;
        lay.belt_line(
            data,
            belt,
            &(x0 + spoilage_column..=end).map(|x| (x, spoilage_row)).collect::<Vec<_>>(),
            E,
            "spoilage",
        )?;
        lay.place(data, arm, end + 1, spoilage_row, W, "spoilage")?;
        if let Some(chest) = enabled_spoilage_chest(data, enabled) {
            lay.place(data, chest, end + 2, spoilage_row, N, "spoilage")?;
            add_spoilage_burner(&mut lay, data, end + 2, spoilage_row, arm, enabled)?;
        } else {
            lay.warnings.push(
                "未解锁 steel-chest/iron-chest/wooden-chest 中任何箱子，腐料排渣缓冲箱与加热塔已省略"
                    .into(),
            );
        }
    }
    for (x, y) in [
        (x0 + 1, 0),
        (x0 - 1, y0 - 1),
        (x0 + lab_width, y0 - 1),
        (x0, y0 + lab_height),
        (last + lab_width, middle),
    ] {
        if x >= 0 && !lay.occupied((x, y)) {
            lay.place(data, pole, x, y, N, "power")?;
        }
    }
    ensure_connected_power(&mut lay, data, pole)?;
    let power = check_power(&lay, data, &[]);
    if !power.ok() {
        return Err(Error::Command(format!(
            "{machine} 无法完整覆盖电网 {power:?}"
        )));
    }
    let (width, height) = lay.size();
    lay.info = crate::world::store::map_from(json!({
        "kind":kind,"labs":spec.labs,"packs":spec.packs,"width":width,"height":height,
        "science_drain":data.machine_of(machine).map_or(if biological { 0.5 } else { 1.0 }, |lab| lab.science_drain)
    }));
    Ok(lay)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::geometry::templates::{base::simulate_flow, production};

    #[test]
    fn full_science_feed_and_spoilage_have_separate_paths() {
        let data = crate::rules::gamedata::bundled_space_age();
        let packs: Vec<_> = data.lab_inputs.iter().take(12).cloned().collect();
        assert_eq!(packs.len(), 12);
        let mut spec = Biolabs {
            labs: 4,
            packs,
            rates: IndexMap::new(),
            chain_inserter: fast(),
            modules: vec![],
            spoilage_purge: true,
            tiers: Tiers::default(),
        };
        for count in (1..=12).rev() {
            spec.packs.truncate(count);
            let lay = build(&spec, &data).unwrap();
            assert_eq!(lay.ports.len(), count);
            assert_eq!(
                lay.entities
                    .iter()
                    .map(|e| e.tiles().count())
                    .sum::<usize>(),
                lay.occupancy().len()
            );
            assert!(lay.ports.iter().all(|p| !lay.occupied(p.outside())));
            let power = super::super::base::check_power(&lay, &data, &[]);
            assert!(power.ok(), "{power:?}");
        }
    }

    #[test]
    fn ordinary_labs_can_research_biolab_with_its_eight_packs() {
        let data = crate::rules::gamedata::bundled_space_age();
        let packs: Vec<String> = [
            "automation-science-pack", "logistic-science-pack", "military-science-pack",
            "chemical-science-pack", "production-science-pack", "utility-science-pack",
            "space-science-pack", "agricultural-science-pack",
        ].into_iter().map(str::to_owned).collect();
        for count in [7, 8] {
            let layout = production::labs(Labs {
                labs: 4,
                packs: packs[..count].to_vec(),
                rates: packs[..count].iter().map(|pack| (pack.clone(), 0.1)).collect(),
                chain_inserter: fast(),
                tiers: Tiers { pole: "medium-electric-pole".into(), ..Tiers::default() },
            }, &data).unwrap();
            assert_eq!(layout.ports.len(), count);
            assert_eq!(layout.entities.iter().filter(|e| e.name == STANDARD_LAB).count(), 4);
            assert!(layout.collisions().is_empty());
            assert!(layout.ports.iter().all(|p| !layout.occupied(p.outside())));
            for port in &layout.ports {
                let mut supply = layout.clone();
                supply.ports = vec![port.clone()];
                let flow = simulate_flow(&supply, &data, None);
                assert!(flow.ok() && flow.machines_ok == 4, "{}: {flow:?}", port.name);
            }
        }
    }

    #[test]
    fn standard_labs_dual_lane_covers_stage12_to_16_packs_with_vanilla_only() {
        let data = crate::rules::gamedata::bundled_space_age();
        let stage12 = vec![
            "automation-science-pack",
            "logistic-science-pack",
            "chemical-science-pack",
            "space-science-pack",
            "metallurgic-science-pack",
        ];
        let stage14 = vec![
            "automation-science-pack",
            "logistic-science-pack",
            "military-science-pack",
            "chemical-science-pack",
            "production-science-pack",
            "utility-science-pack",
            "space-science-pack",
            "metallurgic-science-pack",
            "electromagnetic-science-pack",
            "agricultural-science-pack",
        ];
        let stage15 = vec![
            "automation-science-pack",
            "logistic-science-pack",
            "military-science-pack",
            "chemical-science-pack",
            "production-science-pack",
            "utility-science-pack",
            "space-science-pack",
            "metallurgic-science-pack",
            "electromagnetic-science-pack",
            "agricultural-science-pack",
            "cryogenic-science-pack",
        ];
        let full12: Vec<&str> = stage15
            .iter()
            .copied()
            .chain(std::iter::once("promethium-science-pack"))
            .collect();

        for (label, raw_packs) in [
            ("stage12-5packs", stage12),
            ("stage14-10packs", stage14),
            ("stage15-11packs", stage15),
            ("full-12packs", full12),
        ] {
            let packs: Vec<String> = raw_packs.into_iter().map(str::to_owned).collect();
            let has_agri = packs.iter().any(|p| p == "agricultural-science-pack");
            for pole in ["small-electric-pole", "medium-electric-pole"] {
                let layout = production::labs(
                    Labs {
                        labs: 8,
                        packs: packs.clone(),
                        rates: packs.iter().map(|p| (p.clone(), 0.25)).collect(),
                        chain_inserter: fast(),
                        tiers: Tiers {
                            belt: "transport-belt".into(),
                            inserter: "fast-inserter".into(),
                            pole: pole.into(),
                        },
                    },
                    &data,
                )
                .unwrap_or_else(|e| panic!("{label} ({pole}) failed: {e}"));
                assert_eq!(layout.ports.len(), packs.len(), "{label} ({pole}) port count");
                assert_eq!(
                    layout.entities.iter().filter(|e| e.name == STANDARD_LAB).count(),
                    8,
                    "{label} ({pole}) must place 8 standard 3x3 labs"
                );
                assert!(
                    !layout
                        .entities
                        .iter()
                        .any(|e| matches!(e.name.as_str(), "biolab" | "requester-chest" | "long-handed-inserter")),
                    "{label} ({pole}) must stay 100% pure-vanilla unlocked (no biolab/requester/long-handed)"
                );
                assert!(layout.collisions().is_empty(), "{label} ({pole}) collisions: {:?}", layout.collisions());
                assert!(layout.ports.iter().all(|p| p.y == 0 && !layout.occupied(p.outside())));
                let mut xs: Vec<i64> = layout.ports.iter().map(|p| p.x).collect();
                xs.sort_unstable();
                let min_gap = if packs.len() > 6 || has_agri { 3 } else { 1 };
                assert!(xs.windows(2).all(|w| w[1] - w[0] >= min_gap), "{label} ({pole}) port spacing < {min_gap}: {xs:?}");
                let power = super::super::base::check_power(&layout, &data, &[]);
                assert!(power.ok(), "{label} ({pole}) power: {power:?}");
                if has_agri {
                    let spoilage_arms = layout
                        .entities
                        .iter()
                        .filter(|e| e.filter.as_deref() == Some(SPOILAGE))
                        .count();
                    assert!(
                        spoilage_arms >= 9,
                        "{label} ({pole}) expected >=9 spoilage purge arms (8 labs + belt tip), got {spoilage_arms}"
                    );
                    let spoilage_chest = layout
                        .entities
                        .iter()
                        .find(|e| e.name == "steel-chest" && e.role == "spoilage")
                        .unwrap_or_else(|| panic!("{label} ({pole}) missing spoilage steel-chest"));
                    let burner = layout
                        .entities
                        .iter()
                        .find(|e| e.name == HEATING_TOWER && e.role == "spoilage")
                        .unwrap_or_else(|| panic!("{label} ({pole}) missing spoilage heating-tower burner"));
                    assert_eq!(
                        (burner.x, burner.y),
                        (spoilage_chest.x + 2, spoilage_chest.y - 1),
                        "{label} ({pole}) heating-tower must sit next to the draft chest"
                    );
                    let chest_arm = layout
                        .entities
                        .iter()
                        .find(|e| {
                            e.name == "fast-inserter"
                                && e.role == "spoilage"
                                && e.x == spoilage_chest.x + 1
                                && e.y == spoilage_chest.y
                        })
                        .unwrap_or_else(|| panic!("{label} ({pole}) missing chest->heating-tower inserter"));
                    assert_eq!(chest_arm.filter.as_deref(), Some("spoilage"));
                    assert!(layout.collisions().is_empty(), "{label} ({pole}) burner collisions");
                    assert_eq!(burner.tiles().count(), 9);
                    assert!(!spoilage_chest.tiles().any(|t| burner.tiles().any(|u| u == t)));
                }
                for port in &layout.ports {
                    let mut supply = layout.clone();
                    supply.ports = vec![port.clone()];
                    let flow = simulate_flow(&supply, &data, None);
                    assert!(
                        flow.ok() && flow.machines_ok == 8,
                        "{label} ({pole}) port {} failed flow: {flow:?}",
                        port.name
                    );
                }
            }
        }
    }

    #[test]
    fn spoilage_burner_and_chest_respect_tech_enablement() {
        let data = crate::rules::gamedata::bundled_space_age();
        let spec = Biolabs {
            labs: 2,
            packs: vec![
                "automation-science-pack".into(),
                "agricultural-science-pack".into(),
            ],
            rates: IndexMap::new(),
            chain_inserter: fast(),
            modules: vec![],
            spoilage_purge: true,
            tiers: Tiers::default(),
        };
        let no_tower = build_with_enabled(&spec, &data, &|name| name != HEATING_TOWER).unwrap();
        assert!(!no_tower.entities.iter().any(|e| e.name == HEATING_TOWER));
        assert!(no_tower.entities.iter().any(|e| e.name == "steel-chest"));
        assert!(
            no_tower.warnings.iter().any(|w| w.contains(HEATING_TOWER)),
            "omitting the heating tower must warn: {:?}",
            no_tower.warnings
        );
        let no_steel = build_with_enabled(&spec, &data, &|name| name != "steel-chest").unwrap();
        assert!(!no_steel.entities.iter().any(|e| e.name == "steel-chest"));
        assert!(no_steel
            .entities
            .iter()
            .any(|e| e.name == "iron-chest" || e.name == "wooden-chest"));

        let standard = build_standard_with_enabled(
            Labs {
                labs: 2,
                packs: vec![
                    "automation-science-pack".into(),
                    "agricultural-science-pack".into(),
                ],
                rates: IndexMap::new(),
                chain_inserter: fast(),
                tiers: Tiers::default(),
            },
            &data,
            &|name| name != HEATING_TOWER,
        )
        .unwrap();
        assert!(!standard.entities.iter().any(|e| e.name == HEATING_TOWER));
        assert!(standard.warnings.iter().any(|w| w.contains(HEATING_TOWER)));
    }
}
