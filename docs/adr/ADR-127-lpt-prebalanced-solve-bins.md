# ADR-127 — LPT pre-balanced solve bins

- Status: **accepted (implemented)**
- Decides: solve-bin assignment uses longest-processing-time bin packing rather than rayon work-stealing
- Related: [ADR-041](ADR-041-block-epoch-pipeline.md) (block-epoch pipeline), [ADR-042](ADR-042-role-switching-worker-fleet.md) (worker fleet)

## Context

The solve-bin sizing seam (`solve_bin_count`) partitions a block's paths across the fleet's structural Solver seats. The workload has extreme cost skew: on the heavy-concentrated-liquidity capture corpus the top 8 of 80 paths accounted for 60% of CPU.

The rayon lab that measured this has been removed from the tree; the measurement is recorded here rather than in the source. Rayon work-stealing `par_iter` achieved only 4.91/8 efficiency on that corpus because one thread could get stuck with an unsplittable giant while the others idled.

## Decision

`lpt_partition` sorts items by descending cost and greedily assigns each to the least-loaded bin. With the same solver, the same threads, and the same memory bandwidth, it achieved 7.80/8 (a 35% wall reduction) by pre-balancing the extreme cost skew so no thread is stuck with a giant while others idle. The load accumulation saturates rather than overflowing, because measured per-path costs are unbounded.
