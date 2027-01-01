//! L4 纯函数布局几何与路径求解（不读写游戏、不碰状态）。
pub mod bus_layout;
pub(crate) mod consumer_projection;
pub mod module_fit;
pub mod routers;
pub mod solver;
pub mod templates;
pub mod terrain_math;
pub mod upgrade_math;

use crate::core::Tile;

/// Manhattan minimum spanning tree over the terminals.
pub(crate) fn rectilinear_tree(points: &[Tile]) -> i64 {
    if points.is_empty() {
        return 0;
    }
    let mut best = vec![i64::MAX; points.len()];
    best[0] = 0;
    let mut total = 0;
    for _ in points {
        let (i, w) = best
            .iter()
            .copied()
            .enumerate()
            .filter(|(_, n)| *n >= 0)
            .min_by_key(|(_, n)| *n)
            .unwrap();
        total += w;
        best[i] = -1;
        for (j, d) in best.iter_mut().enumerate() {
            *d = (*d).min((points[i].0 - points[j].0).abs() + (points[i].1 - points[j].1).abs());
        }
    }
    total
}
