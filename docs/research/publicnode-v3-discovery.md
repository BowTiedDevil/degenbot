# PublicNode V3 registry discovery prototype

Date: 2026-12-12

## Question

Can an authenticated PublicNode archive endpoint supply the complete Base Uniswap V3
`PoolCreated` registry for a state bootstrap against the pruned LAN reth node?

## Result

Yes for registry discovery. The endpoint served the complete requested range from factory
deployment through the common pruned-state block. This proves discovery throughput and the
hybrid handoff, not that every one of the 1.88 million pools has already had its state bootstrapped.

## Providers and snapshot

- Discovery: authenticated `https://base-rpc.publicnode.com/<token>` (token not retained).
- State: pruned `reth/v2.5.2` at `192.168.1.112:8544`.
- Factory: `0x33128a8fC17869897dcE68Ed026d694621f6FDfD`.
- Factory deployment located by archive-code binary search: block `1,371,680`.
- Target: block `64,023,335` (`0x3d0eb27`).
- Public and pruned target hash:
  `0x6285607810e89a9849b3941c7a5cd49a780ddfec969ad6654385fe977eb85971`.

## Provider limits measured

- `eth_getLogs` maximum block range: `50,000` blocks.
- Maximum results per query: `20,000` logs.
- Dense-range errors name a suggested shorter range. The scraper splits at that boundary
  (or at the midpoint) and recursively fetches both halves.
- A busy sample at block 30M returned `10,421` events in `6.57s`; early empty ranges took
  about `0.2s`.

## Durable scraper

The throwaway `publicnode_v3_scrape.py` uses four requests in flight and one JSON file per
50,000-block parent range. Each response is written to `.tmp` and atomically renamed. Completed
ranges are read from disk on restart. Dense child ranges are also durable, and the assembled
parent checkpoint is written after both children finish.

A first implementation appeared stalled because a failed future raised inside the executor
loop; executor shutdown waited for queued work before surfacing the exception. The corrected
script logs range failures immediately. The second issue was the 20,000-result cap, corrected
by adaptive splitting. Completed files were reused across both restarts.

## Complete registry evidence

- Parent ranges: `1,254 / 1,254`.
- `PoolCreated` events: `1,886,119`.
- Unique pool addresses: `1,886,119`.
- First creation: block `2,009,446`.
- Last creation: block `64,022,510`.
- Normalized JSONL size: `754,176,719` bytes.
- Normalized JSONL SHA-256:
  `5c4032fa450ecffceb0061b3263da7ec8cc7471c75bd9b18a63a2b4325ce54d2`.
- Raw parent and split-range checkpoints: approximately `1.9 GiB`; deliberately not committed.

The assembler verified every parent range, range metadata, event address/topic, block bounds,
`(block, transactionIndex, logIndex)` ordering, duplicate log identities within ranges, and
conflicting duplicate pool addresses. It independently reproduced the registry SHA-256.

## Pruned-node validation

Three historical candidates from the busy block-30M range and twenty evenly distributed pools
from the final registry were checked at the target block on the pruned LAN node. Every sample
passed:

- `token0`, `token1`, `fee`, and `factory` identity;
- forward and reverse factory `getPool` mappings.

Recent creation-block hashes were also matched. Older creation blocks themselves are pruned on
the LAN node, so their historical provenance comes from PublicNode; current pool identity and
state are read from the pruned node at the target.

## Trust and production implications

Onchain validation proves included candidates are genuine. It does not independently prove the
external provider omitted no events. Record PublicNode as the discovery source and the target
block/hash as the registry boundary. For stronger completeness assurance, compare a second
independent archive/indexer registry hash.

The normalized registry and raw range files are scratch artifacts, not git deliverables. The
next implementation phase is to import this registry and batch-read V3 slot0/liquidity/tick state
at the target block. V3 `PoolCreated` includes deployed-but-uninitialized pools; those must keep
their identity with empty state when `sqrtPriceX96 == 0`.
