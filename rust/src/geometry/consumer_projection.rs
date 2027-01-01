//! Scale a solved, fixed production route without rounding intermediate rates.
//! The caller must solve all end consumers jointly before supplying these rows.
use std::collections::BTreeMap;

pub(crate) struct Process {
    pub recipe: String,
    pub machines_exact: f64,
    pub kw_per_machine: f64,
    pub inputs_per_s: BTreeMap<String, f64>,
}

#[derive(Default, Debug)]
pub(crate) struct Projection {
    pub demand_per_min: BTreeMap<String, f64>,
    pub consumers_per_min: BTreeMap<String, BTreeMap<String, f64>>,
    pub machines_by_recipe: BTreeMap<String, u64>,
    pub installed_kw: f64,
}

pub(crate) fn project(route: &[Process], scale: f64) -> Option<Projection> {
    if route.is_empty() || !scale.is_finite() || scale <= 0.0 {
        return None;
    }
    let mut out = Projection::default();
    for row in route {
        let exact = row.machines_exact * scale;
        if !exact.is_finite()
            || exact <= 0.0
            || exact >= u64::MAX as f64
            || !row.kw_per_machine.is_finite()
            || row.kw_per_machine < 0.0
        {
            return None;
        }
        // Match solver tolerance. Round once per shared recipe, never per consumer.
        let machines = (exact - 1e-7).ceil().max(1.0) as u64;
        if out
            .machines_by_recipe
            .insert(row.recipe.clone(), machines)
            .is_some()
        {
            return None;
        }
        out.installed_kw += machines as f64 * row.kw_per_machine;
        for (item, rate) in &row.inputs_per_s {
            let per_min = rate * scale * 60.0;
            if !per_min.is_finite() || per_min < 0.0 {
                return None;
            }
            let total = out.demand_per_min.entry(item.clone()).or_default();
            *total += per_min;
            if !total.is_finite() {
                return None;
            }
            out.consumers_per_min
                .entry(item.clone())
                .or_default()
                .insert(row.recipe.clone(), per_min);
        }
    }
    out.installed_kw.is_finite().then_some(out)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn process(name: &str, exact: f64, plate_rate: f64) -> Process {
        Process {
            recipe: name.into(),
            machines_exact: exact,
            kw_per_machine: 75.,
            inputs_per_s: BTreeMap::from([("iron-plate".into(), plate_rate)]),
        }
    }

    #[test]
    fn shared_material_has_separate_consumers() {
        let route = [
            process("gear", 0.5, 1.0),
            process("belt", 0.1, 0.1),
            process("circuit", 0.2, 0.2),
            process("inserter", 0.2, 0.2),
        ];
        let base = project(&route, 1.).unwrap();
        let double = project(&route, 2.).unwrap();
        assert_eq!(base.demand_per_min["iron-plate"], 90.);
        assert_eq!(base.consumers_per_min["iron-plate"]["gear"], 60.);
        assert_eq!(double.demand_per_min["iron-plate"], 180.);
        assert_eq!(double.installed_kw, base.installed_kw);
    }

    #[test]
    fn scale_before_rounding() {
        let route = [process("red", 2., 0.), process("green", 2.4, 0.)];
        let base = project(&route, 1.).unwrap();
        let double = project(&route, 2.).unwrap();
        assert_eq!(base.machines_by_recipe["green"], 3);
        assert_eq!(double.machines_by_recipe["green"], 5);
        assert_eq!(double.installed_kw, 675.);
    }

    #[test]
    fn reject_invalid_or_duplicate_rows() {
        assert!(project(&[], 1.).is_none());
        assert!(project(&[process("gear", 1., 1.)], f64::NAN).is_none());
        assert!(project(&[process("gear", 1., -1.)], 1.).is_none());
        assert!(project(&[process("gear", 1., 1.), process("gear", 1., 1.)], 1.).is_none());
    }
}
