# ADR-115: One ordered endpoint list per chain, and no transport-split tables

**Status: accepted (implemented).** Replaces the per-transport node tables and
their env families with a single ordered list whose order IS the priority.
Supersedes the transport-selection rules of ADR-062 D3 and retires the keys it
declared.

## Context

ADR-062 D3 modelled a chain's node as three slots — `nodes.http`, `nodes.ws`,
`nodes.ipc` — each with its own env family
(`DEGENBOT_RPC_{HTTP,WS,IPC}_CHAINID_<id>`), and resolved a consumer's endpoint by
a fixed transport preference (ipc, then ws, then http) filtered by the
consumer's scope.

Three problems accumulated:

1. **The preference was ours, not the operator's.** A container with a local
   socket, a remote websocket and a hosted HTTP endpoint could not say "try the
   socket, then the websocket, then the HTTP"; it could only fill one slot per
   transport and accept our ranking. Any genuine failover ordering was
   unrepresentable.
2. **The tables were a second spelling for one fact.** Three keys, three env
   families, three validators, and a writer path, all describing "the endpoints
   for chain N". A chain could appear in all three, and nothing said which
   should apply — a silent ambiguity.
3. **The slots could not express a fallback at all.** Filling both `http` and
   `ws` did not mean "try one, then the other"; it meant "the scope picks".

## Decision

### D1 — One key, one ordered list

`nodes.endpoints` is `map<chain, list<string>>`: one TOML array per chain, in
priority order. Each entry's scheme names its transport
(`http(s)://`, `ws(s)://`, `ipc://`, or an absolute socket path), so a list may
interleave transports freely and the operator's order is the whole policy.

The list is a `strlist` value kind, not a `strmap`. A strmap value is itself
comma-parsed, so a comma-separated list inside one collides with the map's own
grammar — discovered when the validator refused the second endpoint of the first
list anyone wrote. The kind encodes repetition instead: `1=a,1=b` is chain 1's
two entries, in order.

### D2 — Layers, and how the env layer composes

The file layer takes a TOML array. The env layer is the family
`DEGENBOT_RPC_CHAINID_<chain_id>`, whose value is that chain's comma-separated
list. An export REPLACES that chain's file list wholesale rather than merging
into it: two layers' entries interleaved by no stated rule is exactly the
ambiguity this key exists to remove. A chain the export does not name keeps its
file list.

The explicit last-moment layer is unchanged: `--node <URI>` (and the Python
driver's `node=`) is one self-classifying URI per transport, and it outranks the
list for the transport it names.

### D3 — Scope filters the list; it never reorders it

A REQUEST consumer takes the first entry of any transport. A SUBSCRIPTION
consumer takes the first entry that can carry a feed (ipc or ws) and refuses a
list that has only HTTP entries, naming the list and the env name — the loud arm
that keeps a feed from degrading to polling.

### D4 — The retired spellings fail loudly

`[nodes.http]`, `[nodes.ws]`, `[nodes.ipc]` are unknown keys, and any env name
under one of the three retired prefixes fails the load with the replacement
(`DEGENBOT_RPC_CHAINID_<id>`). The loader walks the schema rather than the
process environment, so without this a stale export would be a silent no-op on a
session whose operator believed it had re-pointed a chain.

## Consequences

- **An operator states failover, and it is real.** The order in the file is what
  the resolver reads, and (follow-on) what a retrying consumer walks.
- **One name per chain.** `degenbot config show --resolved` prints one line per
  chain, its entries in order, with the layer that supplied it.
- **The transport enum survives, the tables do not.** `NodeTransport` is still
  how a value's capability is read (which scope may take it); `key_path`,
  `env_prefix` and `expected` existed only to spell the retired keys and are
  gone.
- **The list is an entry in the write path too.** `config set nodes.endpoints.1
  "ipc:///run/n.ipc,https://rpc.example"` writes the array and validates the
  whole chain's list before touching the file.
- **Call-time rotation is the follow-on, not an accident of ordering.** The
  resolver returns one endpoint today; a consumer that retries across the list is
  the next step, and the order it needs is already declared.

## References

- ADR-062 D1/D2 — the four-layer cascade the list still resolves through.
- ADR-062 D3 — the transport-preference rule this supersedes.
- ADR-114 — node tiers and candidate pools: the same "ordered candidates, not
  one blessed endpoint" reasoning in the test harness.
