use super::character::{point, read_point, Character, Point, Stock};
use crate::core::{Error, Json, JsonExt, Result};
use crate::geometry::{bus_layout::BusState, templates::platform::DepotSpec};
use crate::logistics::LogisticsContext;
use crate::rules::{GameData, TechState};
use serde_json::json;
use std::{
    collections::{BTreeMap, HashSet},
    time::Duration,
};

const BUS_ITEMS: &[(&str, f64, i64)] = &[
    ("transport-belt", 0.5, 4),
    ("underground-belt", 0.05, 2),
    ("splitter", 0.02, 1),
    ("inserter", 0.15, 2),
    ("fast-inserter", 0.05, 1),
    ("long-handed-inserter", 0.03, 1),
    ("assembling-machine-1", 0.03, 1),
    ("electric-mining-drill", 0.03, 1),
    ("stone-furnace", 0.05, 1),
    ("pipe", 0.05, 1),
];

pub(super) const STORES: &[&str] = &["wooden-chest", "iron-chest", "steel-chest"];

pub(super) fn depot(
    spec: &Json,
    data: &GameData,
    tech: &TechState,
) -> Result<(DepotSpec, Vec<String>)> {
    let requested: Vec<&str> = spec["items"]
        .as_array()
        .filter(|items| !items.is_empty())
        .map(|items| items.iter().filter_map(Json::as_str).collect())
        .unwrap_or_else(|| BUS_ITEMS.iter().map(|(item, _, _)| *item).collect());
    let mut depot = DepotSpec::default();
    depot.chest = "iron-chest".into();
    depot.mall = true;
    let mut seen = HashSet::new();
    let mut notes = Vec::new();
    for item in requested.into_iter().filter(|item| seen.insert(*item)) {
        let recipe = data
            .recipes
            .get(item)
            .ok_or_else(|| Error::Command(format!("没有建材配方 {item}")))?;
        if !tech.recipe_enabled(item) {
            notes.push(format!("{item} 尚未解锁，跳过该工位"));
            continue;
        }
        if matches!(item, "small-electric-pole" | "wooden-chest")
            || !recipe
                .products
                .iter()
                .any(|product| product.name == item && product.kind == "item")
        {
            notes.push(format!("{item} 不适合总线成品箱，跳过该工位"));
            continue;
        }
        let (_, rate, stacks) = BUS_ITEMS
            .iter()
            .copied()
            .find(|(name, _, _)| *name == item)
            .unwrap_or((item, 0.05, 1));
        depot.items.push(item.into());
        depot.rates.insert(item.into(), rate);
        depot.bars.insert(item.into(), stacks);
    }
    if depot.items.is_empty() {
        return Err(Error::Command(format!(
            "没有可生产的建材工位。{}",
            notes.join("。")
        )));
    }
    Ok((depot, notes))
}

pub(super) fn recipe(key: &str) -> &str {
    key.split_once('#').map_or(key, |(name, _)| name)
}

pub(super) type Sites = BTreeMap<String, Vec<Point>>;

fn locate_depots(ctx: &LogisticsContext) -> Result<Sites> {
    super::district::store(ctx)?.with_snapshot(Some(&ctx.surface()), |snapshot| {
        let mut stores: BTreeMap<String, Vec<Point>> = BTreeMap::new();
        for district in snapshot.district_data.values() {
            let Some(bus) = district.get("bus_state") else {
                continue;
            };
            let Ok(bus) = serde_json::from_value::<BusState>(bus.clone()) else {
                continue;
            };
            for module in bus.modules.iter().filter(|module| {
                module.kind == "depot" && module.info.get("mall") == Some(&Json::Bool(true))
            }) {
                for (item, xy) in module
                    .info
                    .get("stock")
                    .and_then(Json::as_object)
                    .into_iter()
                    .flatten()
                {
                    if let Some((x, y)) = read_point(xy) {
                        stores
                            .entry(item.clone())
                            .or_default()
                            .push((module.x as f64 + x + 0.5, module.y as f64 + y + 0.5));
                    }
                }
            }
        }
        stores
    })
}

pub(super) fn locate(
    ctx: &LogisticsContext,
    village: &Json,
    include_legacy: bool,
) -> Result<Sites> {
    let mut sites = locate_depots(ctx)?;
    if include_legacy || village["workshop_auto"] == true {
        for (key, xy) in village["mall_out_pos"].as_object().into_iter().flatten() {
            if let Some(at) = read_point(xy) {
                sites.entry(recipe(key).into()).or_default().push(at);
            }
        }
    }
    Ok(sites)
}

fn exists(ctx: &LogisticsContext, at: Point) -> Result<bool> {
    let result = ctx.bridge().call(
        "inspect_entities",
        json!({
            "surface":ctx.surface(),"position":point(at),"radius":0.45,
            "names":STORES,"ai_only":true,"limit":1
        }),
    )?;
    Ok(!result.list_of("entities").is_empty())
}

pub(super) fn active(ctx: &LogisticsContext, village: &Json) -> Result<Sites> {
    let mut sites = locate(ctx, village, false)?;
    for spots in sites.values_mut() {
        let mut existing = Vec::new();
        for at in spots.iter().copied() {
            if exists(ctx, at)? {
                existing.push(at);
            }
        }
        *spots = existing;
    }
    sites.retain(|_, spots| !spots.is_empty());
    Ok(sites)
}

pub(super) fn take(worker: &Character<'_>, sites: &Sites, target: &Stock) -> Result<()> {
    for (item, &count) in target {
        if let Some(spots) = sites.get(item) {
            for &at in spots {
                worker.collect(
                    at,
                    0.6,
                    STORES,
                    "output",
                    &Stock::from([(item.clone(), count)]),
                )?;
            }
        }
    }
    Ok(())
}

pub(super) fn replenish(
    worker: &Character<'_>,
    village: &Json,
    sites: &Sites,
    targets: &Stock,
) -> Result<()> {
    let tick = || -> Result<i64> {
        worker.ctx.bridge().call("ping", json!({}))?["tick"]
            .as_i64()
            .ok_or_else(|| Error::Command("无法读取作坊等待时钟".into()))
    };
    let deadline = tick()? + 600 * 60;
    loop {
        worker.check_time()?;
        worker.service_starter();
        take(worker, sites, targets)?;
        let inv = worker.inventory()?;
        let short: Stock = targets
            .iter()
            .filter_map(|(item, &n)| {
                let lack = n - inv.get(item).copied().unwrap_or_default();
                (lack > 0).then(|| (item.clone(), lack))
            })
            .collect();
        if short.is_empty() {
            return Ok(());
        }
        if tick()? >= deadline {
            return Err(Error::Command(format!("建材街出货超时，仍缺 {short:?}")));
        }
        if village["workshop_auto"] == true {
            tend(worker, village, sites, &short, targets)?;
        }
        std::thread::sleep(Duration::from_secs(2));
    }
}

fn tend(
    worker: &Character<'_>,
    village: &Json,
    sites: &Sites,
    short: &Stock,
    retain: &Stock,
) -> Result<()> {
    let data = worker.ctx.data();
    let stations = village["mall_in_pos"].as_object().into_iter().flatten();
    let available: Sites = stations
        .filter_map(|(key, at)| {
            let name = recipe(key);
            let pos = read_point(at)?;
            let out = read_point(&village["mall_out_pos"][key])?;
            sites
                .get(name)?
                .contains(&out)
                .then_some((name.to_owned(), pos))
        })
        .fold(Sites::new(), |mut map, (name, at)| {
            map.entry(name).or_default().push(at);
            map
        });
    let mut need = HashSet::new();
    let mut queue: Vec<_> = short.keys().cloned().collect();
    while let Some(name) = queue.pop() {
        if available.contains_key(&name) && need.insert(name.clone()) {
            if let Some(recipe) = data.recipes.get(&name) {
                queue.extend(
                    recipe
                        .ingredients
                        .iter()
                        .filter(|i| i.kind == "item")
                        .map(|i| i.name.clone()),
                );
            }
        }
    }
    let mut raw = Stock::new();
    let mut intermediate = Stock::new();
    let mut feed = BTreeMap::new();
    for (name, positions) in &available {
        if !need.contains(name) {
            continue;
        }
        let Some(recipe) = data.recipes.get(name) else {
            continue;
        };
        let want: Stock = recipe
            .ingredients
            .iter()
            .filter(|i| i.kind == "item")
            .map(|i| (i.name.clone(), (25.0 * i.amount).ceil() as i64))
            .collect();
        for (item, &amount) in &want {
            let targets = if available.contains_key(item) {
                &mut intermediate
            } else {
                &mut raw
            };
            *targets.entry(item.clone()).or_default() += amount * positions.len() as i64;
        }
        feed.insert(name, want);
    }
    if feed.is_empty() {
        return Ok(());
    }
    for (item, qty) in raw.iter_mut().chain(intermediate.iter_mut()) {
        *qty += retain.get(item).copied().unwrap_or_default();
    }
    take(worker, sites, &intermediate)?;
    if let Some(at) = read_point(&village["lab_center"])
        .or_else(|| read_point(&village["power_center"]))
        .or_else(|| available.values().find_map(|spots| spots.first().copied()))
    {
        let plates: Stock = raw
            .iter()
            .filter(|(item, _)| matches!(item.as_str(), "iron-plate" | "copper-plate"))
            .map(|(item, &qty)| (item.clone(), qty))
            .collect();
        if !plates.is_empty() {
            worker.collect(
                at,
                300.0,
                &["stone-furnace", "steel-furnace", "electric-furnace"],
                "output",
                &plates,
            )?;
        }
    }
    let inv = worker.inventory()?;
    raw.retain(|item, count| inv.get(item).copied().unwrap_or_default() < *count);
    if !raw.is_empty() {
        match worker.raw(village, &raw) {
            Ok(()) | Err(Error::Command(_)) => {}
            Err(error) => return Err(error),
        }
    }
    for (name, ingredients) in feed {
        for &at in &available[name] {
            let inv = worker.inventory()?;
            let supplies: Stock = ingredients
                .iter()
                .filter_map(|(item, &amount)| {
                    let slack = inv.get(item).copied().unwrap_or_default()
                        - retain.get(item).copied().unwrap_or_default();
                    (slack > 0).then(|| (item.clone(), amount.min(slack)))
                })
                .collect();
            if !supplies.is_empty() {
                worker.put(at, 0.6, STORES, "chest", &supplies, true)?;
            }
        }
    }
    Ok(())
}
