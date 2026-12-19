use super::{district, mall};
use crate::core::{taskctl, Error, Json, JsonExt, Result};
use crate::logistics::LogisticsContext;
use crate::rules::{GameData, TechState};
use serde_json::json;
use std::collections::BTreeMap;
use std::time::{Duration, Instant};

pub(super) type Stock = BTreeMap<String, i64>;
pub(super) type Point = (f64, f64);
pub(super) const KEY: &str = "bootstrap";
const CHESTS: &[&str] = &["wooden-chest", "iron-chest", "steel-chest"];

pub(super) fn point(p: Point) -> Json {
    json!({"x":p.0,"y":p.1})
}

pub(super) fn read_point(value: &Json) -> Option<Point> {
    let (x, y) = if value.is_array() { (&value[0], &value[1]) } else { (&value["x"], &value["y"]) };
    Some((x.as_f64()?, y.as_f64()?))
}

pub(super) fn stock(value: &Json) -> Stock {
    value.as_object().into_iter().flatten().filter_map(|(name, count)| {
        count.as_i64().filter(|n| *n > 0).map(|n| (name.clone(), n))
    }).collect()
}

pub(super) fn state(ctx: &LogisticsContext) -> Result<Json> {
    district::store(ctx)?.with_snapshot(Some(&ctx.surface()), |snapshot| {
        snapshot.district_data.get(KEY).cloned().unwrap_or_else(|| json!({}))
    })
}

pub(super) struct Character<'a> {
    pub ctx: &'a LogisticsContext,
    id: String,
    until: Instant,
    resupplying_job: bool,
}

impl<'a> Character<'a> {
    pub fn new(ctx: &'a LogisticsContext, id: String, timeout: f64) -> Self {
        Self { ctx, id, resupplying_job: false, until: Instant::now() + Duration::from_secs_f64(timeout) }
    }

    // Only job restocking runs this checkpoint under the construction lease.
    pub(super) fn service_starter(&self) {
        if self.resupplying_job && self.id == self.ctx.settings().agent_id {
            super::starter_line::refill::tick(self.ctx, true);
        }
    }

    pub fn remaining(&self) -> f64 {
        self.until.saturating_duration_since(Instant::now()).as_secs_f64()
    }

    pub fn command(&self, action: &str, params: Json) -> Result<Json> {
        taskctl::checkpoint()?;
        self.ctx.bridge().call("control_agent", json!({"id":self.id,"action":action,"params":params}))
    }

    pub fn inventory(&self) -> Result<Stock> {
        Ok(stock(&self.command("inventory", json!({}))?["items"]))
    }

    pub fn check_time(&self) -> Result<()> {
        taskctl::checkpoint()?;
        if Instant::now() >= self.until {
            return Err(Error::Timeout(format!("工程师 {} 操作超时", self.id)));
        }
        Ok(())
    }

    pub fn idle(&self) -> Result<Json> {
        loop {
            self.check_time()?;
            let status = self.command("status", json!({}))?;
            if status["alive"] != true || status["surface"] != self.ctx.surface() {
                return Err(Error::Command(format!("工程师 {} 不在地表 {} 工作", self.id, self.ctx.surface())));
            }
            if status["state"] == "IDLE" && status["queue"] == 0 && status["task"].is_null() {
                return Ok(status);
            }
            std::thread::sleep(Duration::from_millis(200));
        }
    }

    pub fn act(&self, action: &str, params: Json) -> Result<()> {
        self.check_time()?;
        self.command(action, params)?;
        self.idle()?;
        Ok(())
    }

    pub fn cluster(&self, ore: &str, center: Point) -> Result<Json> {
        self.ctx.perception.ensure_chunks(center.0 - 160.0, center.1 - 160.0,
            center.0 + 160.0, center.1 + 160.0, Some(&self.ctx.surface()));
        let scan = self.ctx.bridge().call("scan_resources", json!({
            "center":point(center),"radius":512,"names":[ore],"limit":8,"surface":self.ctx.surface()
        }))?;
        scan.list_of("clusters").first().cloned()
            .ok_or_else(|| Error::Command(format!("附近 512 格内找不到 {ore}")))
    }

    pub fn mine_to(&self, item: &str, target: i64, site: Option<Point>) -> Result<()> {
        let status = self.command("inventory", json!({}))?;
        let have = status["items"][item].as_i64().unwrap_or_default();
        if have >= target { return Ok(()); }
        let here = read_point(&status["pos"])
            .ok_or_else(|| Error::Command("工程师已阵亡".into()))?;
        let mut args = json!({"until_item":item,"until_count":target,"exclude_areas":self.ctx.zones()?.1});
        if item == "wood" {
            args["entity_type"] = json!("tree");
            args["radius"] = json!(200);
            args["count"] = json!((target - have + 3) / 4 + 2);
            args["position"] = point(site.unwrap_or(here));
        } else {
            let at = match site {
                Some(at) => at,
                None => read_point(&self.cluster(item, here)?["center"]).expect("resource center"),
            };
            args["resource"] = json!(item);
            args["radius"] = json!(48);
            args["count"] = json!(target - have + 2);
            args["position"] = point(at);
        }
        self.act("mine", args)?;
        if self.inventory()?.get(item).copied().unwrap_or_default() < target {
            return Err(Error::Command(format!("工程师 {} 未能采集 {target} 个 {item}", self.id)));
        }
        Ok(())
    }

    pub fn collect(&self, site: Point, radius: f64, names: &[&str], slot: &str, wanted: &Stock) -> Result<()> {
        self.act("collect", json!({"position":point(site),"radius":radius,"entity_names":names,
            "slot":slot,"items":wanted,"ai_only":true}))
    }

    pub fn fuel(&self, site: Point, radius: f64, names: &[&str]) -> Result<()> {
        self.act("refuel", json!({"position":point(site),"radius":radius,"entity_names":names,
            "fuel":"coal","min":5,"amount":10,"ai_only":true}))
    }

    pub fn coal(&self, village: &Json, target: i64) -> Result<()> {
        let site = read_point(&village["coal_loop_center"]);
        if let Some(at) = site {
            self.collect(at, 22.0, &["burner-mining-drill"], "fuel", &Stock::from([("coal".into(), target)]))?;
        }
        self.mine_to("coal", target, site)
    }

    pub fn put(&self, site: Point, radius: f64, names: &[&str], slot: &str, wanted: &Stock, fill: bool) -> Result<()> {
        self.act("put", json!({"position":point(site),"radius":radius,"entity_names":names,
            "slot":slot,"items":wanted,"fill_to":fill,"ai_only":true}))
    }

    fn make_room(&self, village: &Json, keep: &Stock) -> Result<()> {
        let current = self.command("inventory", json!({}))?;
        if current["empty_slots"].as_i64().unwrap_or_default() >= 6 { return Ok(()); }
        let excess: Stock = stock(&current["items"]).into_iter().filter_map(|(item, n)| {
            let extra = n - keep.get(&item).copied().unwrap_or_default();
            (extra > 0).then_some((item, extra))
        }).collect();
        if excess.is_empty() { return Ok(()); }
        for site in village.list_of("depot_chests").iter().filter_map(read_point) {
            self.put(site, 0.7, CHESTS, "chest", &excess, false)?;
            if self.command("inventory", json!({}))?["empty_slots"].as_i64().unwrap_or_default() >= 6 { break; }
        }
        Ok(())
    }

    pub fn acquire(&self, village: &Json, want: &Stock) -> Result<()> {
        self.acquire_with_hand(village, want, false)
    }

    pub(super) fn acquire_with_hand(&self, village: &Json, want: &Stock, allow_hand: bool) -> Result<()> {
        if want.is_empty() { return Ok(()); }
        self.idle()?;
        self.make_room(village, want)?;
        self.from_stores(village, want)?;
        let shops = if allow_hand { mall::Sites::new() } else { mall::active(self.ctx, village)? };
        let data = self.ctx.data();
        let tech = self.ctx.tech();
        let mut order: Vec<_> = want.keys().collect();
        order.sort_by_cached_key(|name| std::cmp::Reverse(depth(&data, &tech, name, 0)));
        'materials: loop {
            self.service_starter();
            self.check_time()?;
            let inventory = self.command("inventory", json!({}))?;
            let mut current = prepare_materials(&data, &tech, &order, want, &shops, inventory, |targets| {
                self.check_time()?;
                let from_mall: Stock = targets.iter().filter(|(name, _)| shops.contains_key(*name))
                    .map(|(name, &n)| (name.clone(), n)).collect();
                if from_mall.is_empty() {
                    if std::env::var_os("FAI_PARITY_CRAFT_TRACE").is_some() {
                        eprintln!("restock raw targets {targets:?}");
                    }
                    self.raw(village, targets)?;
                } else {
                    mall::replenish(self, village, &shops, &from_mall)?;
                    self.service_starter();
                }
                self.command("inventory", json!({}))
            })?;
            for &name in &order {
                let target = want[name];
                while count(&current["items"], name) < target {
                    let before = count(&current["items"], name);
                    let equipped = count(&current["equipped_ammo"], name);
                    let Some(per) = output(&data, &tech, name) else {
                        return Err(Error::Command(format!("缺少 {name}，没有已解锁的手搓配方")));
                    };
                    let crafts = (((target - before) as f64 / per).ceil() as i64).min(40);
                    let trace_craft = std::env::var_os("FAI_PARITY_CRAFT_TRACE").is_some();
                    if trace_craft {
                        eprintln!("restock craft {name} x{crafts}: before {current}");
                    }
                    self.act("craft", json!({"recipe":name,"count":crafts,"allow_partial":true}))?;
                    current = self.command("inventory", json!({}))?;
                    if trace_craft {
                        eprintln!("restock craft {name}: after {current}");
                    }
                    let after = count(&current["items"], name);
                    // Auto-equip can spend newly crafted ammunition on the engineer.
                    // Only the main inventory can feed the construction job.
                    if after < target && count(&current["equipped_ammo"], name) > equipped {
                        continue 'materials;
                    }
                    if after <= before {
                        return Err(Error::Command(format!("手搓 {name} 未获得成品")));
                    }
                }
            }
            return Ok(());
        }
    }

    fn from_stores(&self, village: &Json, want: &Stock) -> Result<()> {
        if want.is_empty() { return Ok(()); }
        for site in village.list_of("depot_chests").iter().filter_map(read_point) {
            self.collect(site, 0.7, CHESTS, "output", want)?;
        }
        mall::take(self, &mall::locate(self.ctx, village, true)?, want)
    }

    pub(super) fn raw(&self, village: &Json, targets: &Stock) -> Result<()> {
        self.from_stores(village, targets)?;
        for (item, &target) in targets {
            let need = Stock::from([(item.clone(), target)]);
            while self.inventory()?.get(item).copied().unwrap_or_default() < target {
                self.service_starter();
                if item == "coal" { self.coal(village, target)?; break; }
                if item == "stone" {
                    if let Some(site) = read_point(&village["stone_center"]) {
                        self.coal(village, 24)?;
                        self.fuel(site, 14.0, &["burner-mining-drill"])?;
                        self.collect(site, 14.0, CHESTS, "output", &need)?;
                        if self.inventory()?.get(item).copied().unwrap_or_default() >= target { break; }
                    }
                }
                if item == "wood" || self.ctx.data().resources.contains_key(item) {
                    self.mine_to(item, target, None)?;
                    break;
                }
                let (site_key, ore) = match item.as_str() {
                    "iron-plate" => ("iron_center", "iron-ore"),
                    "copper-plate" => ("copper_center", "copper-ore"),
                    _ => return Err(Error::Command(format!("储备箱没有足够的 {item}"))),
                };
                let automatic = read_point(&village[site_key]);
                let site = automatic.or_else(|| read_point(&village["hand_furnaces_center"]))
                    .ok_or_else(|| Error::Command(format!("缺少 {item} 的冶炼点")))?;
                self.coal(village, 38)?;
                self.fuel(site, 18.0, &["burner-mining-drill", "stone-furnace"])?;
                if automatic.is_none() {
                    self.mine_to(ore, 24, None)?;
                    self.put(site, 6.0, &["stone-furnace"], "input", &Stock::from([(ore.into(), 12)]), true)?;
                }
                let before = self.inventory()?.get(item).copied().unwrap_or_default();
                self.collect(site, 18.0, &["stone-furnace"], "output", &need)?;
                let after = self.inventory()?.get(item).copied().unwrap_or_default();
                // A registered burner mine can exhaust its ore. Reuse the
                // starter's hand-fed furnaces rather than waiting on an empty mine.
                if automatic.is_some() && after == before {
                    // A settled powered smelter is a legitimate source too.
                    // Collect only the needed item from its exact AI-owned furnaces.
                    if let Some(bus) = self.ctx.bus_state(None) {
                        for furnace in bus.modules.iter()
                            .filter(|module| module.kind == "smelting" && module.info.get("ore").and_then(Json::as_str) == Some(ore))
                            .flat_map(|module| &module.entities)
                            .filter(|entity| entity.name == "stone-furnace")
                        {
                            let (x, y) = furnace.center();
                            self.collect((x, y), 0.6, &["stone-furnace"], "output", &need)?;
                            if self.inventory()?.get(item).copied().unwrap_or_default() >= target { break; }
                        }
                    }
                    if self.inventory()?.get(item).copied().unwrap_or_default() >= target { break; }
                    if let Some(hand) = read_point(&village["hand_furnaces_center"]) {
                        self.collect(hand, 4.0, &["stone-furnace"], "output", &need)?;
                        let have = self.inventory()?.get(item).copied().unwrap_or_default();
                        if have < target {
                            // The shared hand-fed furnaces cannot output iron
                            // while residual copper is occupying the output slot.
                            let other = if item == "iron-plate" { "copper-plate" } else { "iron-plate" };
                            let cap = self.inventory()?.get(other).copied().unwrap_or_default() + 200;
                            self.collect(hand, 4.0, &["stone-furnace"], "output", &Stock::from([(other.into(), cap)]))?;
                            let batch = (target - have).min(96);
                            self.mine_to(ore, batch, None)?;
                            self.fuel(hand, 4.0, &["stone-furnace"])?;
                            self.put(hand, 4.0, &["stone-furnace"], "input",
                                &Stock::from([(ore.into(), (batch + 1) / 2)]), true)?;
                        }
                    }
                }
                if std::env::var_os("FAI_PARITY_CRAFT_TRACE").is_some() {
                    eprintln!("restock raw {item}: have {} / {target}", self.inventory()?.get(item).copied().unwrap_or_default());
                }
                std::thread::sleep(Duration::from_secs(2));
            }
        }
        Ok(())
    }
}

// Gathering one material can spend another (e.g. wood as furnace fuel).
// Rebuild the entire recipe budget from the live inventory after each trip.
fn prepare_materials(
    data: &GameData, tech: &TechState, order: &[&String], want: &Stock, shops: &mall::Sites,
    mut current: Json, mut gather: impl FnMut(&Stock) -> Result<Json>,
) -> Result<Json> {
    loop {
        let inv = stock(&current["items"]);
        let mut pool = inv.clone();
        let mut targets = Stock::new();
        for &name in order {
            ingredients(data, tech, name, want[name], &mut pool, &mut targets, shops, 0);
        }
        if targets.is_empty() {
            return Ok(current);
        }
        for (name, qty) in &mut targets {
            *qty += inv.get(name).copied().unwrap_or_default();
        }
        current = gather(&targets)?;
    }
}

fn count(inv: &Json, item: &str) -> i64 {
    inv[item].as_i64().unwrap_or_default()
}

fn output(data: &GameData, tech: &TechState, name: &str) -> Option<f64> {
    let recipe = data.recipes.get(name)?;
    if !recipe.categories.iter().any(|c| c == "crafting") || !tech.recipe_enabled(name) {
        return None;
    }
    recipe.products.iter().find(|p| p.name == name && p.kind == "item").map(|p| p.amount)
}

fn depth(data: &GameData, tech: &TechState, name: &str, level: u8) -> usize {
    if level == 10 || output(data, tech, name).is_none() { return 0; }
    1 + data.recipes[name].ingredients.iter().map(|i| depth(data, tech, &i.name, level + 1)).max().unwrap_or(0)
}

fn ingredients(data: &GameData, tech: &TechState, name: &str, qty: i64, stock: &mut Stock,
               raw: &mut Stock, shops: &mall::Sites, level: u8) {
    let available = stock.entry(name.into()).or_default();
    let used = (*available).min(qty);
    *available -= used;
    let qty = qty - used;
    if qty == 0 { return; }
    if let Some(per) = output(data, tech, name).filter(|_| level < 10 && !shops.contains_key(name)) {
        let crafts = (qty as f64 / per).ceil();
        *available += (crafts * per).round() as i64 - qty;
        for item in &data.recipes[name].ingredients {
            ingredients(data, tech, &item.name, (crafts * item.amount).ceil() as i64, stock, raw, shops, level + 1);
        }
    } else {
        *raw.entry(name.into()).or_default() += qty;
    }
}

pub(super) fn resume(ctx: &LogisticsContext, job: Json, timeout: f64, wait: bool) -> Result<Json> {
    let id = job["id"].as_i64().expect("Factorio job ID");
    let agent = job["agent"].as_str().unwrap_or("main").to_owned();
    let mut worker = Character::new(ctx, agent, timeout);
    worker.resupplying_job = true;
    let settle = |job: Json| {
        if wait && matches!(job["state"].as_str(), Some("running" | "queued")) {
            ctx.wait_job(id, worker.remaining())
        } else {
            Ok(job)
        }
    };
    let status = worker.command("status", json!({}))?;
    let mut job = ctx.job_status(id)?;
    if job["state"] != "blocked" { return settle(job); }
    if status["surface"] != ctx.surface() || status["alive"] != true { return Ok(job); }
    let want = stock(&job["missing"]);
    let village = state(ctx)?;
    let registered = !village["hand_furnaces_center"].is_null() || !village["iron_center"].is_null()
        || !village["depot_chests"].is_null() || !mall::locate(ctx, &village, false)?.is_empty();
    if (wait || taskctl::is_managed()) && registered && !want.is_empty() {
        taskctl::record(id);
        let failure = match worker.acquire(&village, &want) {
            Ok(()) => None,
            Err(err @ (Error::Command(_) | Error::Timeout(_))) => Some(err),
            Err(err) => return Err(err),
        };
        // The mod can auto-resume a blocked job as soon as its materials arrive.
        // The job can consume the craft output before acquire reads inventory.
        job = ctx.job_status(id)?;
        if job["state"] != "blocked" { return settle(job); }
        if let Some(err) = failure {
            job["replenishment_error"] = json!(err.to_string());
            return Ok(job);
        }
    } else if !want.is_empty() {
        let inv = worker.inventory()?;
        if want.iter().any(|(name, &n)| inv.get(name).copied().unwrap_or_default() < n) {
            return settle(ctx.job_status(id)?);
        }
    }
    taskctl::record(id);
    ctx.bridge().call("job_resume", json!({"id":id}))?;
    if wait {
        ctx.wait_job(id, worker.remaining())
    } else {
        ctx.job_status(id)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn restock_rechecks_the_recipe_chain_after_furnaces_burn_the_wood() {
        let data = crate::rules::gamedata::bundled_space_age();
        let want = Stock::from([("small-electric-pole".into(), 12)]);
        let order: Vec<_> = want.keys().collect();
        let mut trips = Vec::new();
        let ready = prepare_materials(&data, &TechState::everything(), &order, &want, &mall::Sites::new(),
            json!({"items":{"iron-plate":486,"wood":16,"copper-cable":1}}), |targets| {
                trips.push(targets.clone());
                match trips.len() {
                    1 => Ok(json!({"items":{"iron-plate":486,"copper-plate":6,"copper-cable":1}})),
                    2 => Ok(json!({"items":{"iron-plate":486,"copper-plate":6,"copper-cable":1,"wood":6}})),
                    _ => panic!("all ingredients are available"),
                }
            }).unwrap();
        assert_eq!(trips, [
            Stock::from([("copper-plate".into(), 6)]),
            Stock::from([("wood".into(), 6)]),
        ]);
        assert_eq!(ready["items"]["wood"], 6);
    }

    #[test]
    fn restock_budgets_existing_raw_stock_and_shared_intermediates() {
        let data = crate::rules::gamedata::bundled_space_age();
        let want = Stock::from([("electronic-circuit".into(), 2), ("copper-cable".into(), 2)]);
        let order = vec![want.get_key_value("electronic-circuit").unwrap().0,
                         want.get_key_value("copper-cable").unwrap().0];
        let mut trips = 0;
        prepare_materials(&data, &TechState::everything(), &order, &want, &mall::Sites::new(),
            json!({"items":{"iron-plate":2,"copper-plate":1,"copper-cable":2}}), |targets| {
                trips += 1;
                assert_eq!(trips, 1);
                assert_eq!(*targets, Stock::from([("copper-plate".into(), 3)]));
                Ok(json!({"items":{"iron-plate":2,"copper-plate":3,"copper-cable":2}}))
            }).unwrap();
        assert_eq!(trips, 1);
    }
}
