//! Read-only lane measurement using the machine_flow sampling inputs.
use crate::core::utils::{fmt_g, py_round};
use crate::core::{Json, JsonExt, Result};
use crate::geometry::bus_layout::{BusState, ModuleRec};
use crate::logistics::LogisticsContext;
use indexmap::IndexMap;
use serde::Serialize;
use serde_json::json;
use std::collections::{BTreeMap, HashMap};
use std::time::Duration;

const EPS: f64 = 1e-6;
const KEYS: [&str; 5] = ["cap", "w", "b", "s", "o"];
type Flow = HashMap<String, HashMap<String, [f64; 5]>>;

#[derive(Debug, Clone, Serialize, PartialEq)]
pub struct LaneReal {
    pub index: i64,
    pub item: String,
    pub book: f64,
    pub spare: Option<f64>,
    pub cap: f64,
    pub share: IndexMap<&'static str, f64>,
    pub why: String,
}

fn has_void(m: &ModuleRec) -> bool {
    m.info
        .get("void_recyclers")
        .and_then(Json::as_i64)
        .unwrap_or_default()
        > 0
        || m.entities.iter().any(|e| e.role == "void-recycler")
}

fn boxes(st: &BusState) -> IndexMap<String, [f64; 4]> {
    let mut out = IndexMap::new();
    for f in &st.feeds {
        if st.lanes.iter().any(|ln| ln.index == f.lane && ln.has_key()) {
            continue;
        }
        let Some(m) = st.modules.iter().find(|m| m.id == f.module && !has_void(m)) else {
            continue;
        };
        let mut b = [m.x, m.y, m.x + m.width, m.y + m.height];
        if m.kind == "sa_scrap_recycler"
            || m.info.get("kind").and_then(Json::as_str) == Some("sa_scrap_recycler")
        {
            let mut rect = None;
            for e in m.entities.iter().filter(|e| e.role == "scrap-recycler") {
                let b = rect.get_or_insert([e.x, e.y, e.x + e.w, e.y + e.h]);
                b[0] = b[0].min(e.x);
                b[1] = b[1].min(e.y);
                b[2] = b[2].max(e.x + e.w);
                b[3] = b[3].max(e.y + e.h);
            }
            b = rect.unwrap_or(b);
        }
        out.insert(m.id.clone(), b.map(|x| x as f64));
    }
    out
}

fn average(samples: &[Flow]) -> Flow {
    let mut out = Flow::new();
    let n = samples.len() as f64;
    for s in samples {
        for (id, items) in s {
            let m = out.entry(id.clone()).or_default();
            for (item, v) in items {
                let r = m.entry(item.clone()).or_default();
                for k in 0..5 {
                    r[k] += v[k] / n;
                }
            }
        }
    }
    out
}

fn lane_real(st: &BusState, flow: &Flow) -> BTreeMap<i64, LaneReal> {
    let mut out = BTreeMap::new();
    for ln in st.lanes.iter().filter(|ln| !ln.has_key()) {
        let feeds: Vec<_> = st.feeds.iter().filter(|f| f.lane == ln.index).collect();
        let ext = ln.supply - feeds.iter().map(|f| f.rate).sum::<f64>();
        let mut lane = LaneReal {
            index: ln.index,
            item: ln.item.clone(),
            book: (ln.supply - ln.demand).max(0.0),
            spare: None,
            cap: 0.0,
            share: IndexMap::new(),
            why: String::new(),
        };
        if feeds.is_empty() {
            lane.why = "没有汇入的产线（外部来料）".into();
        } else if ext > 1e-3 {
            lane.why = format!("有 {}/s 外部来料测不了", fmt_g(ext, 3));
        } else {
            let mut totals = [0.0; 5];
            let mut dead = vec![];
            for f in feeds {
                if st
                    .modules
                    .iter()
                    .find(|m| m.id == f.module)
                    .is_some_and(has_void)
                {
                    lane.why = format!("产线 {} 带溢流销毁回路，按账面余量计", f.module);
                    break;
                }
                let Some(v) = flow
                    .get(&f.module)
                    .and_then(|m| m.get(&ln.item))
                    .filter(|v| v[0] > EPS)
                else {
                    dead.push(f.module.as_str());
                    continue;
                };
                let same: Vec<_> = st
                    .feeds
                    .iter()
                    .filter(|g| {
                        g.module == f.module
                            && st
                                .lanes
                                .iter()
                                .any(|l| l.index == g.lane && l.item == ln.item && !l.has_key())
                    })
                    .collect();
                let total = same.iter().map(|g| g.rate).sum::<f64>();
                let k = if total > EPS {
                    f.rate / total
                } else {
                    1.0 / (same.len().max(1) as f64)
                };
                for i in 0..5 {
                    totals[i] += v[i] * k;
                }
            }
            if lane.why.is_empty() {
                if !dead.is_empty() {
                    lane.why = format!(
                        "产线 {} 里没找到做 {} 的机器，按 0 供给计",
                        dead.join("、"),
                        ln.item
                    );
                }
                lane.cap = totals[0];
                // A lane without reservations can supply new consumers from
                // its working machines as well as its blocked output buffers.
                lane.spare = Some(if ln.demand <= EPS {
                    (totals[1] + totals[2]).min(lane.book)
                } else {
                    totals[2]
                });
                if lane.cap > EPS {
                    lane.share
                        .extend((1..5).map(|i| (KEYS[i], totals[i] / lane.cap)));
                }
            }
        }
        out.insert(lane.index, lane);
    }
    out
}

pub fn measure(ctx: &LogisticsContext) -> Result<BTreeMap<i64, LaneReal>> {
    measure_with(ctx, None, None)
}

/// One read-only machine_flow sample without sleeps; used by short departure polls.
pub fn measure_once(ctx: &LogisticsContext) -> Result<BTreeMap<i64, LaneReal>> {
    measure_with(ctx, Some(1), Some(0.0))
}

fn measure_with(
    ctx: &LogisticsContext,
    samples_override: Option<i64>,
    interval_override: Option<f64>,
) -> Result<BTreeMap<i64, LaneReal>> {
    let Some(st) = ctx.bus_state(None) else {
        return Ok(BTreeMap::new());
    };
    let request = boxes(&st);
    let mut samples = vec![];
    if !request.is_empty() {
        let settings = ctx.s.read().unwrap();
        let n = samples_override.unwrap_or(settings.lane_samples).max(1);
        let dt = interval_override.unwrap_or(settings.lane_sample_interval_s);
        drop(settings);
        let payload: Vec<_> = request.values().collect();
        for i in 0..n {
            if i > 0 {
                std::thread::sleep(
                    Duration::try_from_secs_f64(dt)
                        .map_err(|_| crate::core::Error::Command("采样间隔超出范围".into()))?,
                );
            }
            let res = ctx.bridge().call(
                "machine_flow",
                json!({"surface":ctx.surface(),"boxes":payload}),
            )?;
            let flow: Flow = request
                .keys()
                .zip(res.list_of("boxes"))
                .filter_map(|(id, v)| {
                    let items = v
                        .as_object()?
                        .iter()
                        .filter_map(|(k, x)| {
                            x.as_object().map(|x| {
                                (
                                    k.clone(),
                                    KEYS.map(|k| {
                                        x.get(k).and_then(Json::as_f64).unwrap_or_default()
                                    }),
                                )
                            })
                        })
                        .collect();
                    Some((id.clone(), items))
                })
                .collect();
            let empty = flow.values().all(HashMap::is_empty);
            samples.push(flow);
            if i == 0 && empty {
                break;
            }
        }
    }
    Ok(lane_real(&st, &average(&samples)))
}

pub(crate) fn report(
    ctx: &LogisticsContext,
    samples: Option<i64>,
    interval: Option<f64>,
) -> Result<Json> {
    let mut rows = Vec::new();
    let mut notes = Vec::new();
    let names = |k: &str| match k {
        "w" => "满速干活",
        "b" => "出料堵",
        "s" => "缺料",
        _ => "其他",
    };
    for (_, r) in measure_with(ctx, samples, interval)? {
        let mut row = json!({"lane":r.index,"item":r.item,"book":py_round(r.book,3)});
        if let Some(spare) = r.spare {
            let mut status = serde_json::Map::new();
            let mut text = Vec::new();
            for (k, v) in r.share.iter().filter(|(_, v)| **v > 0.005) {
                status.insert(names(k).into(), json!(py_round(*v, 2)));
                text.push(format!("{} {:.0}%", names(k), v * 100.0));
            }
            row["measured"] = json!(py_round(spare, 3));
            row["cap"] = json!(py_round(r.cap, 3));
            row["status"] = json!(status);
            if r.book - spare >= (r.book * 0.2).clamp(1e-3, 0.05) {
                let why = if r.cap > EPS {
                    format!("供料产能 {}/s：{}", fmt_g(r.cap, 3), text.join("，"))
                } else if !r.why.is_empty() {
                    r.why
                } else {
                    "没有在出料的机器".into()
                };
                notes.push(format!(
                    "车道 {}（{}）账面余量 {}/s，实测 {}/s（{why}），按实测配料",
                    r.index,
                    r.item,
                    fmt_g(r.book, 3),
                    fmt_g(spare, 3)
                ));
            }
        } else {
            row["unmeasured"] = json!(r.why);
        }
        rows.push(row);
    }
    Ok(json!({"lanes":rows,"notes":notes}))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::geometry::bus_layout::{FeedRec, Lane};

    #[test]
    fn working_producers_on_an_unreserved_lane_are_available_to_reuse() {
        let mut st = BusState::new(0, 0);
        st.lanes.push(Lane {
            index: 8,
            item: "logistic-science-pack".into(),
            fc: 182,
            from_west: false,
            supply: 0.5,
            demand: 0.0,
            key: None,
            to_end: true,
            quota: false,
        });
        st.feeds.push(FeedRec {
            lane: 8,
            c: 182,
            module: "science".into(),
            port: "out".into(),
            rate: 0.5,
        });
        let sample = |flow| Flow::from([(
            "science".into(),
            HashMap::from([("logistic-science-pack".into(), flow)]),
        )]);
        assert_eq!(lane_real(&st, &sample([0.5, 0.5, 0.0, 0.0, 0.0]))[&8].spare, Some(0.5));
        assert_eq!(lane_real(&st, &sample([0.5, 0.0, 0.0, 0.5, 0.0]))[&8].spare, Some(0.0));
    }

    #[test]
    fn absent_samples_count_zero_and_one_module_is_apportioned_across_lanes() {
        let mut st = BusState::new(0, 0);
        for (index, rate) in [(0, 6.0), (1, 4.0)] {
            st.lanes.push(Lane {
                index,
                item: "iron-plate".into(),
                fc: 0,
                from_west: false,
                supply: rate,
                demand: 1.0,
                key: None,
                to_end: false,
                quota: false,
            });
            st.feeds.push(FeedRec {
                lane: index,
                c: 0,
                module: "smelt".into(),
                port: "iron".into(),
                rate,
            });
        }
        let data = Flow::from([(
            "smelt".into(),
            HashMap::from([("iron-plate".into(), [20.0, 10.0, 10.0, 0.0, 0.0])]),
        )]);
        let got = lane_real(&st, &average(&[data, Flow::new()]));
        assert_eq!(got[&0].spare, Some(3.0));
        assert_eq!(got[&1].spare, Some(2.0));
        assert_eq!(got[&0].cap, 6.0);
        assert_eq!(got[&0].share["b"], 0.5);
        let dead = lane_real(&st, &Flow::new());
        assert_eq!(dead[&0].spare, Some(0.0));
        st.lanes[0].supply += 1.0;
        assert_eq!(lane_real(&st, &Flow::new())[&0].spare, None);
    }
}
