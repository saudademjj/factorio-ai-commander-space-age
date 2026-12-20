//! Independent length estimates on the first survey. No game calls or generation.
use super::{is_free_ch, Grid, Tile};
use std::collections::VecDeque;
pub(super) const INF: u16 = u16::MAX;

#[derive(Clone, Copy)]
pub(super) enum Kind {
    Belt,
    Pipe,
    Wire,
}
pub(super) struct Terrain {
    x: i64,
    y: i64,
    w: usize,
    h: usize,
    // 0 dry, 1 bridgeable, 2 occupied, 3 unseen
    cell: Vec<u8>,
    landing: Vec<(u32, u16)>,
}
impl Terrain {
    pub(super) fn new(g: &Grid) -> Self {
        let w = g.w + 2;
        let mut t = Self {
            x: g.x0 - 1,
            y: g.y0 - 1,
            w,
            h: g.h + 2,
            cell: vec![3; w * (g.h + 2)],
            landing: vec![(0, INF); w * (g.h + 2)],
        };
        // The bridge represents both cliffs and ungenerated chunks by X.
        // Only allow underground crossings in chunks with observed terrain.
        let mut observed = std::collections::HashSet::new();
        for (i, &c) in g.cells.iter().enumerate() {
            let j = (i / g.w + 1) * w + i % g.w + 1;
            t.cell[j] = match c {
                b'?' | b'X' => 3,
                b'~' => 1,
                c if is_free_ch(c) => 0,
                _ => 2,
            };
            if c != b'?' && c != b'X' {
                observed.insert((
                    (g.x0 + (i % g.w) as i64).div_euclid(32),
                    (g.y0 + (i / g.w) as i64).div_euclid(32),
                ));
            }
        }
        let mut queue = VecDeque::new();
        for (i, &c) in g.cells.iter().enumerate() {
            let j = (i / g.w + 1) * w + i % g.w + 1;
            let chunk = (
                (g.x0 + (i % g.w) as i64).div_euclid(32),
                (g.y0 + (i / g.w) as i64).div_euclid(32),
            );
            if c == b'X' && observed.contains(&chunk) {
                t.cell[j] = 1
            }
        }
        for (i, _) in g.cells.iter().enumerate() {
            let j = (i / g.w + 1) * w + i % g.w + 1;
            if t.cell[j] == 0 {
                t.landing[j] = (j as u32, 0);
                if [j - 1, j + 1, j - w, j + w].iter().any(|&q| t.cell[q] == 1) {
                    queue.push_back(j)
                }
            }
        }
        // Project a forecast port onto the nearest dry shore. This never
        // changes the construction grid or authorizes a tunnel into fog.
        while let Some(i) = queue.pop_front() {
            for j in [i - 1, i + 1, i - w, i + w] {
                if t.cell[j] == 1 && t.landing[j].1 == INF {
                    t.landing[j] = (t.landing[i].0, t.landing[i].1 + 1);
                    queue.push_back(j);
                }
            }
        }
        t
    }
    pub(super) fn span(&self) -> u32 {
        (self.w + self.h) as u32
    }
    pub(super) fn index(&self, p: Tile) -> usize {
        let x = (p.0 - self.x) as usize;
        let y = (p.1 - self.y) as usize;
        if x < self.w && y < self.h {
            y * self.w + x
        } else {
            0
        }
    }
    pub(super) fn port(&self, p: Tile) -> (usize, u16) {
        let i = self.index(p);
        let (dry, fill) = self.landing[i];
        (dry as usize, fill)
    }
    pub(super) fn field(&self, roots: &[Tile], kind: Kind) -> Vec<u16> {
        let wire = matches!(kind, Kind::Wire);
        let max = match kind {
            Kind::Wire => 32,
            Kind::Pipe => 11,
            Kind::Belt => 5,
        };
        let mut map = self.cell.clone();
        let w = self.w;
        if wire {
            for (i, m) in map.iter_mut().enumerate() {
                if *m != 3
                    && [i, i + 1, i + w, i + w + 1]
                        .iter()
                        .any(|&j| self.cell[j] != 0)
                {
                    *m = 1
                }
            }
        }
        // Cyclic Dial buckets. Edge weights count every intervening tile.
        let mut dist = vec![INF; map.len()];
        let mut buckets = vec![vec![]; max + 1];
        for &p in roots {
            let i = self.index(p);
            if map[i] == 3 || (!wire && map[i] != 0) || dist[i] == 0 {
                continue;
            }
            map[i] = 0;
            dist[i] = 0;
            buckets[0].push(i);
        }
        let mut left = buckets[0].len();
        let mut d = 0;
        while left > 0 {
            let head = d % (max + 1);
            while let Some(i) = buckets[head].pop() {
                left -= 1;
                if dist[i] as usize != d {
                    continue;
                }
                for step in [1, -1, w as isize, -(w as isize)] {
                    let mut j = i;
                    for n in 1..=max {
                        j = j.wrapping_add_signed(step);
                        if map[j] == 1 {
                            continue;
                        }
                        if map[j] == 0 && d + n < dist[j] as usize {
                            dist[j] = (d + n) as u16;
                            buckets[(d + n) % (max + 1)].push(j);
                            left += 1;
                        }
                        break;
                    }
                }
            }
            d += 1
        }
        dist
    }
}
#[cfg(test)]
mod tests {
    use super::*;
    fn line(n: usize, c: u8, k: Kind) -> u16 {
        let mut g = Grid::new(0, 0, n as i64 + 2, 1);
        g.cells.fill(c);
        g.cells[0] = b'.';
        g.cells[n + 1] = b'.';
        let t = Terrain::new(&g);
        t.field(&[(0, 0)], k)[t.index((n as i64 + 1, 0))]
    }
    #[test]
    fn underground_limits_and_unknowns() {
        for c in [b'~', b'X'] {
            assert_eq!(line(4, c, Kind::Belt), 5);
            assert_eq!(line(5, c, Kind::Belt), INF);
            assert_eq!(line(10, c, Kind::Pipe), 11);
            assert_eq!(line(11, c, Kind::Pipe), INF);
        }
        assert_eq!(line(1, b'?', Kind::Pipe), INF);
        assert_eq!(line(1, b'A', Kind::Belt), INF);
    }
    #[test]
    fn multiple_sources_and_detours() {
        let mut g = Grid::new(0, 0, 10, 3);
        g.cells.fill(b'.');
        g.cells[3] = b'A';
        let t = Terrain::new(&g);
        let d = t.field(&[(0, 0), (9, 0)], Kind::Belt);
        assert_eq!(d[t.index((4, 0))], 5);
        assert_eq!(d[t.index((3, 1))], 4);
        assert_eq!(d[t.index((3, 0))], INF);
        assert_eq!(d[t.index((-1, 0))], INF);
    }
    #[test]
    fn landfill_is_soft() {
        let mut g = Grid::new(0, 0, 8, 1);
        g.cells.fill(b'~');
        g.cells[0] = b'.';
        let t = Terrain::new(&g);
        assert_eq!(t.port((6, 0)), (t.index((0, 0)), 6));
    }
}
