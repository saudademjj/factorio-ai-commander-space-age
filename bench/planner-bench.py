#!/usr/bin/env python3
"""Time the planner's own computation in one process: the ratio solver and the belt router.

Usage: PYTHONPATH=<checkout of factorio-ai-commander> python3 bench/planner-bench.py <out dir>

The Rust half is rust/examples/planner_bench.rs. Both run the same cases on the bundled Space Age data, print
one line per case (label kind case median_us runs) and write every result to <out dir>/<label>.json, so the two
files can be compared with `diff <(jq -S . out/python.json) <(jq -S . out/rust.json)`.
"""
from __future__ import annotations

import json
import statistics
import sys
import time
from pathlib import Path

from server.geometry.routers.belt_router import Router
from server.geometry.solver import SolveRequest, solve
from server.geometry.templates.base import E, S, make
from server.rules.gamedata import bundled_space_age

SOLVE_CASES = [
    {"product": "iron-gear-wheel", "rate": 2.0},
    {"product": "electronic-circuit", "rate": 15.0},
    {"product": "processing-unit", "rate": 1.0, "modules": "prod",
     "module_items": ["productivity-module-3", "speed-module-3"], "beacons": 8},
    {"product": "utility-science-pack", "rate": 1.0},
    {"product": "low-density-structure", "rate": 2.0},
]
ROUTE_SEEDS = [1, 2, 3, 4, 5]
FIELD_W, FIELD_H = 160, 96          # route area; belt walls at x = 40, 80, 120 force undergrounds
BLOCKS = [("assembling-machine-1", 3), ("stone-furnace", 2), ("wooden-chest", 1)]
MASK = (1 << 64) - 1


class Lcg:
    """64-bit LCG with the same integer steps as the Rust half, so both build the same field."""

    def __init__(self, seed: int) -> None:
        self.s = (seed * 0x9E3779B97F4A7C15 + 1) & MASK

    def below(self, n: int) -> int:
        self.s = (self.s * 6364136223846793005 + 1442695040888963407) & MASK
        return (self.s >> 33) % n


def field(data, seed: int):
    """Obstacles for one route case: three south-running belt walls and up to 700 random machines and chests."""
    rng, occ, ents = Lcg(seed), set(), []

    def put(name: str, x: int, y: int, d: int) -> None:
        e = make(data, name, x, y, d)
        tiles = list(e.tiles())
        if not any(t in occ for t in tiles):
            occ.update(tiles)
            ents.append(e)

    for x in (40, 80, 120):
        for y in range(FIELD_H):
            put("transport-belt", x, y, S)
    for _ in range(700):
        name, size = BLOCKS[rng.below(len(BLOCKS))]
        x = 2 + rng.below(FIELD_W - 3 - size)
        y = rng.below(FIELD_H - size + 1)
        put(name, x, y, 0)
    start = (0, FIELD_H // 2)
    goal = (FIELD_W - 1, (FIELD_H // 2 + 17 * seed) % FIELD_H)
    return ents, start, goal


def timed(fn, min_runs: int = 5, min_s: float = 1.0) -> tuple[float, int]:
    """Median wall time of one call in microseconds, after one warm-up call."""
    fn()
    times: list[int] = []
    end = time.perf_counter() + min_s
    while len(times) < min_runs or time.perf_counter() < end:
        t0 = time.perf_counter_ns()
        fn()
        times.append(time.perf_counter_ns() - t0)
    return statistics.median(times) / 1000, len(times)


def main() -> None:
    out = Path(sys.argv[1])
    out.mkdir(parents=True, exist_ok=True)
    data = bundled_space_age()
    results: dict[str, list] = {"solve": [], "route": []}
    for i, case in enumerate(SOLVE_CASES):
        req = SolveRequest(**case)
        us, runs = timed(lambda: solve(req, data))
        results["solve"].append(solve(req, data).model_dump())
        print(f"python solve {i} {us:.1f} {runs}", flush=True)
    bounds = (0, 0, FIELD_W - 1, FIELD_H - 1)
    for seed in ROUTE_SEEDS:
        ents, start, goal = field(data, seed)
        run = lambda: Router(data, "transport-belt", ents, bounds).route(start, E, goal, E)
        us, runs = timed(run)
        res = run()
        results["route"].append({
            "obstacles": len(ents), "cost": res.cost, "belts": res.belts, "undergrounds": res.undergrounds,
            "entities": [[e.name, e.x, e.y, e.d, e.ug] for e in res.entities],
        })
        print(f"python route {seed} {us:.1f} {runs}", flush=True)
    (out / "python.json").write_text(json.dumps(results, ensure_ascii=False))


if __name__ == "__main__":
    main()
