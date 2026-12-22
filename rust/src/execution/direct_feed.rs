//! Which intermediates leave the bus because every consumer can make its own.
use crate::geometry::{
    solver::Step,
    templates::{direct::Direct, production::Tiers},
};
use crate::rules::GameData;
use indexmap::IndexMap;

const ITEMS: [&str; 2] = ["iron-gear-wheel", "copper-cable"];
/// Feeders one consumer recipe may add. Beyond this a shared bus lane needs fewer machines.
/// Circuits are exempt: they eat three cables each, so their feeders replace a whole array.
const MAX_FEEDERS: i64 = 4;
const CIRCUIT: &str = "electronic-circuit";

pub(super) struct Inline {
    pub module: Direct,
    /// This consumer's share of the feeder recipe.
    pub feeder: Step,
}

fn share(step: &Step, fraction: f64) -> Step {
    let mut part = step.clone();
    part.crafts_per_s *= fraction;
    part.machines_exact *= fraction;
    part.machines = (part.machines_exact - 1e-9).ceil().max(1.0) as i64;
    part.inputs.values_mut().chain(part.outputs.values_mut()).for_each(|v| *v *= fraction);
    part
}

fn plain(step: &Step) -> bool {
    step.machine.starts_with("assembling-machine-") && step.modules.is_empty() && step.beacons == 0
}

/// Drop a gear or cable step when each of its consumers fits a direct module, and move the
/// plates it used to the consumers. One consumer that does not fit keeps the lane for all.
/// `kept` lists items that something outside `steps` takes from the bus.
pub(super) fn inline(
    steps: &mut Vec<Step>, kept: &dyn Fn(&str) -> bool, tiers: &Tiers, data: &GameData,
) -> IndexMap<String, Inline> {
    let mut out: IndexMap<String, Inline> = IndexMap::new();
    for item in ITEMS.into_iter().filter(|item| !kept(item)) {
        let mut makers = steps.iter().filter(|s| s.outputs.contains_key(item));
        let (Some(maker), None) = (makers.next(), makers.next()) else { continue };
        let maker = maker.clone();
        let total = maker.outputs[item];
        if !plain(&maker) || total <= 0.0 {
            continue;
        }
        let consumers: Vec<&Step> = steps.iter().filter(|s| s.inputs.contains_key(item)).collect();
        let used: f64 = consumers.iter().map(|s| s.inputs[item]).sum();
        if consumers.is_empty() || (used - total).abs() > 1e-6 * total.max(1.0) {
            continue;
        }
        let fitted: Option<Vec<_>> = consumers.iter().map(|&s| {
            let (product, _) = s.outputs.first()?;
            if !plain(s) || s.machine != maker.machine || out.contains_key(&s.recipe) || kept_key(s, kept) {
                return None;
            }
            let feeder = share(&maker, s.inputs[item] / total);
            let module = Direct::fit(s, &feeder, item, product, tiers, data)?;
            if s.recipe != CIRCUIT && module.feeders() > MAX_FEEDERS {
                return None;
            }
            module.split(data)?;
            Some((s.recipe.clone(), Inline { module, feeder }))
        }).collect();
        let Some(fitted) = fitted else { continue };
        for (recipe, entry) in fitted {
            let step = steps.iter_mut().find(|s| s.recipe == recipe).expect("consumer came from steps");
            step.inputs.shift_remove(item);
            for (raw, rate) in &entry.feeder.inputs {
                *step.inputs.entry(raw.clone()).or_default() += rate;
            }
            out.insert(recipe, entry);
        }
        steps.retain(|s| s.recipe != maker.recipe);
    }
    out
}

/// A keyed lane is compiled by the ordinary path, which knows how to split it.
fn kept_key(step: &Step, kept: &dyn Fn(&str) -> bool) -> bool {
    step.outputs.keys().any(|item| kept(&format!("lane:{item}")))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::geometry::solver::{self, SolveRequest};

    fn solved(product: &str, rate: f64) -> (Vec<Step>, std::sync::Arc<GameData>) {
        let data = crate::rules::gamedata::bundled_space_age();
        let mut request = SolveRequest::new(product, rate);
        request.surface = Some("nauvis".into());
        (solver::solve(&request, &data).unwrap().steps, data)
    }

    fn flow(steps: &[Step], item: &str) -> f64 {
        steps.iter().map(|s| {
            s.outputs.get(item).copied().unwrap_or_default() - s.inputs.get(item).copied().unwrap_or_default()
        }).sum()
    }

    #[test]
    fn gears_and_cable_leave_the_bus_and_plates_still_balance() {
        let (mut steps, data) = solved("logistic-science-pack", 0.2);
        let used: Vec<f64> = ["iron-plate", "copper-plate"].iter().map(|i| flow(&steps, i)).collect();
        let inline = inline(&mut steps, &|_| false, &Tiers::default(), &data);
        for recipe in ["inserter", "transport-belt", "electronic-circuit"] {
            assert!(inline.contains_key(recipe), "{recipe}");
        }
        for item in ITEMS {
            assert!(steps.iter().all(|s| !s.inputs.contains_key(item) && !s.outputs.contains_key(item)), "{item}");
        }
        for (item, before) in ["iron-plate", "copper-plate"].iter().zip(used) {
            assert!((flow(&steps, item) - before).abs() < 1e-9, "{item}");
        }
        for (recipe, entry) in &inline {
            let step = steps.iter().find(|s| &s.recipe == recipe).unwrap();
            for (item, rate) in &entry.module.rates {
                assert!((step.inputs[item] - rate).abs() < 1e-9, "{recipe} {item}");
            }
        }
    }

    #[test]
    fn one_consumer_that_needs_too_many_feeders_keeps_the_lane_for_all() {
        // Red science at 4/s wants far more than four gear machines, belts only one.
        let (mut steps, data) = solved("automation-science-pack", 4.0);
        let (extra, _) = solved("transport-belt", 0.1);
        steps.push(extra.into_iter().find(|s| s.recipe == "transport-belt").unwrap());
        let need = steps.last().unwrap().inputs["iron-gear-wheel"];
        let gears = steps.iter_mut().find(|s| s.recipe == "iron-gear-wheel").unwrap();
        *gears = share(gears, 1.0 + need / gears.outputs["iron-gear-wheel"]);
        let before = serde_json::to_string(&steps).unwrap();
        assert!(inline(&mut steps, &|_| false, &Tiers::default(), &data).is_empty());
        assert_eq!(serde_json::to_string(&steps).unwrap(), before);
    }

    #[test]
    fn items_wanted_on_the_bus_stay_there() {
        let (mut steps, data) = solved("logistic-science-pack", 0.2);
        let entries = inline(&mut steps, &|i| i == "iron-gear-wheel", &Tiers::default(), &data);
        assert_eq!(entries.keys().collect::<Vec<_>>(), ["electronic-circuit"]);
        assert!(steps.iter().any(|s| s.recipe == "iron-gear-wheel"));

        // A consumer whose own output has a dedicated lane is left to the ordinary path.
        let (mut steps, data) = solved("logistic-science-pack", 0.2);
        let entries = inline(&mut steps, &|i| i == "lane:electronic-circuit", &Tiers::default(), &data);
        assert!(!entries.contains_key("electronic-circuit") && entries.contains_key("inserter"));
        assert!(steps.iter().any(|s| s.recipe == "copper-cable"));
    }
}
