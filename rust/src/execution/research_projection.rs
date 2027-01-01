//! Reference projection for the current Nauvis lab demand. No world writes.
use super::planning::ResearchBottleneckReport;
use crate::core::Json;
use crate::geometry::{
    consumer_projection::{project, Process},
    solver::{solve_cargo, Assembler, SolveRequest},
};
use crate::rules::GameData;
use indexmap::IndexMap;
use serde_json::json;

pub(crate) fn research(report: &ResearchBottleneckReport, data: &GameData) -> Option<Json> {
    if report.surface != "nauvis"
        || report.research.is_none()
        || report.is_trigger_tech
        || report.packs.is_empty()
        || report.packs.values().any(|p| {
            !matches!(
                p.pack.as_str(),
                "automation-science-pack" | "logistic-science-pack"
            ) || !p.need_per_s.is_finite()
                || p.need_per_s <= 0.
        })
    {
        return None;
    }
    let targets: IndexMap<String, f64> = report
        .packs
        .iter()
        .map(|(name, p)| (name.clone(), p.need_per_s))
        .collect();
    let mut request = SolveRequest::new("starter-science", 1.);
    request.assembler = Assembler::Speed(0.5);
    request.surface = Some("nauvis".into());
    request.use_sa_machines = false;
    request.inputs = vec!["iron-plate".into(), "copper-plate".into()];
    let solved = match solve_cargo(&request, &targets, data) {
        Ok(result) => result,
        Err(error) => return Some(json!({"status":"unavailable","reason":error.to_string()})),
    };
    if solved
        .steps
        .iter()
        .any(|s| s.machine != "assembling-machine-1" || s.machines < 1)
        || solved
            .raw_inputs
            .keys()
            .any(|name| !request.inputs.contains(name))
    {
        return Some(json!({"status":"unsupported_route"}));
    }
    let route: Vec<_> = solved
        .steps
        .iter()
        .map(|s| Process {
            recipe: s.recipe.clone(),
            machines_exact: s.machines_exact,
            kw_per_machine: s.power_kw / s.machines as f64,
            inputs_per_s: s
                .inputs
                .iter()
                .map(|(name, rate)| (name.clone(), *rate))
                .collect(),
        })
        .collect();
    let base = project(&route, 1.)?;
    let twice = project(&route, 2.)?;
    Some(json!({
        "status":"reference",
        "basis":"Nauvis, assembling-machine-1, no modules, plate inputs. Assembly power only.",
        "target_per_min":targets.iter().map(|(k,r)|(k,r*60.)).collect::<std::collections::BTreeMap<_,_>>(),
        "inputs_per_min":base.demand_per_min,
        "consumers_per_min":base.consumers_per_min,
        "machines_by_recipe":base.machines_by_recipe,
        "installed_assembly_kw":base.installed_kw,
        "double_demand":{"inputs_per_min":twice.demand_per_min,
            "machines_by_recipe":twice.machines_by_recipe,"installed_assembly_kw":twice.installed_kw}
    }))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::execution::planning::analyze_research_bottleneck;
    use crate::rules::{gamedata::bundled_space_age, TechState};

    #[test]
    fn research_projection_uses_required_rates_even_when_output_is_throttled() {
        let observed = json!({"surface":"nauvis","research":"circuit-network","labs":3,"compatible_labs":3,
            "packs":{"automation-science-pack":{"made_per_s":0.1,"need_per_s":0.2},
                     "logistic-science-pack":{"made_per_s":0.16,"need_per_s":0.2}}});
        let mut report = analyze_research_bottleneck(&observed, &TechState::default(), "nauvis");
        let data = bundled_space_age();
        let forecast = research(&report, &data).unwrap();
        for (name, rate) in [
            ("iron-plate", 90.),
            ("copper-plate", 30.),
            ("iron-gear-wheel", 30.),
        ] {
            assert!((forecast["inputs_per_min"][name].as_f64().unwrap() - rate).abs() < 1e-6);
        }
        assert_eq!(forecast["machines_by_recipe"]["logistic-science-pack"], 3);
        assert_eq!(
            forecast["double_demand"]["machines_by_recipe"]["logistic-science-pack"],
            5
        );
        report.surface = "fulgora".into();
        assert!(research(&report, &data).is_none());
    }
}
