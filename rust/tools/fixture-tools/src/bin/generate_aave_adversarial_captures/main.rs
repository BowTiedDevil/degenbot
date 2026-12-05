//! Generate the aave-side adversarial golden captures for the aave
//! updater: node-free, deterministic, through the recorder's own artifact
//! writers; the replay suite (`aave_adversarial_capture_replay`) consumes the committed
//! cassette bytes and SQL goldens.
//!
//! Five scenarios on the ScratchEvm/frame-replay seam
//! ([`ScratchDriver`](degenbot_simulation::capture::ScratchDriver)) with the
//! scripted actor contracts (`degenbot_simulation::capture::actor` — the aave
//! sibling of the `V3CaptureHarness` precedent). Each drives the REAL
//! forward backfill (`run_aave_sync`, the supported entry point the
//! console and the `PyO3` seam call) over a recording transport — the flushed
//! cassette is the recorder's canonical writer's bytes, exactly what a live
//! recording produces, and it carries every chain fact that run reads: the
//! scripted chain's own `Forward` claim header, one exact anchor per chunk
//! boundary, the run-scoped chain binding, and the authoritative
//! latest/finalized pair (ADR-111 D2/D4) — then replays the committed cassette
//! bytes through the statement-ledger wrapper for the SQL goldens (the same
//! writers `aave_config_cassette_replay.rs` gates with).
//!
//! # The scenarios
//!
//! 1. `w3_aave_cross_tx_fact_dependence` — the `ChunkSubstrate` overlay case
//!    (Perf C's write-overlay contract, adversarial): tx N's ops parser
//!    creates the user + GHO debt position (the paired Pool `Repay` + vToken
//!    `Burn` apply), and tx N+1's discount/config path READS that row
//!    in-chunk. The recorded RPC shape is the QR7QVT rt-gate shape: 6 getLogs
//!    passes + exactly ONE `getDiscountPercent` `eth_call` (the first-seen
//!    user's path-#2 RPC, pinned at tx N's block). The replay must serve 7 —
//!    a fact phase that consulted the COMMITTED DB instead of the chunk's own
//!    applies would re-issue the call at tx N+1's block (9 on a live node; a
//!    loud fixture gap in replay — demonstrated by the replay suite's probe).
//! 2. `w3_aave_upgraded_boundary_revision_memo` — the mid-chunk `Upgraded`
//!    boundary (BEKQVL's `RevisionMemo` contract): two same-implementation
//!    `DEBT_TOKEN_REVISION()` probes inside one chunk with the second
//!    proxy's `Upgraded` between them. The memo's block lane must make the
//!    post-upgrade probe a REAL recorded RPC (two distinct cassette entries,
//!    one per block tag) — mutating the recorded post-upgrade answer must go
//!    loud in replay, never silently serve the pre-upgrade memo value.
//! 3. `w3_aave_discount_revival_fixture` — the named discount-revival
//!    counterfactual: the GHO vToken's revision is 1 (< the deprecation
//!    revision 4), so the discount pre-pass's path-#2 RPC shape is recorded
//!    end-to-end (a first-seen borrower's `getDiscountPercent`, then the
//!    in-chunk-created row's DB-cache reuse) and QR7QVT's option-(a) fact-run
//!    shape stays executable if the discount path ever revives on the live
//!    chain. This is a FIXTURE, not live behavior — the provenance source
//!    string says so.
//! 4. `w3_aave_emode_zero_oracle_source` — the zero-is-a-value encoding
//!    decision on its own column: one configurator tx emits two
//!    `EModeCategoryAdded` logs, category 1 naming a real oracle and category
//!    2 the zero address. The stored `aave_v3_emode_categories.price_source` is
//!    the EIP-55 checksum of each answer, so the zero oracle is the zero-address
//!    VALUE and never NULL — the same `AddressAnswer::price_source` encoding the
//!    reserve arm states for a zero `getSourceOfAsset` answer. Both arms reach
//!    that one codec, so this scenario is the corpus evidence for the decision
//!    on a column the sync dispatch can state without a reserve-fact read.
//! 5. `w3_aave_price_source_resolution` — the reserve arm's
//!    `ReserveInitialized` → `getSourceOfAsset` resolution, driven through
//!    the corpus for the first time: five scripted actors (the EIP-1967
//!    implementation responder, two underlyings answering the metadata burst,
//!    ONE oracle answering `getSourceOfAsset` per reserve through the argument
//!    lane, and the configurator), the two reserves' proxies' implementation
//!    slots stated in the published state. Reserve A's oracle answer is a real
//!    source address and its row's `price_source` is that address's EIP-55
//!    checksum. Reserve B's answer is the ZERO WORD and its row's
//!    `price_source` is the zero-address VALUE — never NULL, the same
//!    `AddressAnswer::price_source` encoding the e-mode arm states. A
//!    cold-boot `AssetSourceUpdated` for B rides the oracle's own signal frame
//!    EARLIER in the chunk than B's `ReserveInitialized`: it states a
//!    positioned effect (the statement ledger carries its `UPDATE`, one row),
//!    and B's later resolution then replaces the value it stated — the
//!    observable half of the `COALESCE` contract, whose preservation branch
//!    the reserve arm can never state (it always states a value) and which the
//!    in-crate `apply_reserve_initialized_preserves_a_previously_resolved_price_source`
//!    owns.
//!
//! # Determinism
//!
//! The whole generation runs TWICE and both passes must be byte-identical
//! (asserted here; the corpus `--check` + the replay suite re-prove it from
//! disk). Block hashes are `keccak256(block_number)`, tx hashes
//! `keccak256(block || tx_index)`; the actor frames' logs ride the same
//! deterministic coordinate scheme as the oracle corpus.
//!
//! # Home
//!
//! This program lives in `degenbot-fixture-tools` (`src/bin/<name>/main.rs`), not in the
//! facade's `examples/`: it is fixture tooling, not a consumer starting point (the epic's
//! taxonomy). The generation is unchanged by that move — the scripted actors, the real
//! forward backfill, the recorder writers, the two-pass determinism gate, the checked
//! homes, and the argv surface. What changed is the invocation and the *path anchor*: the old source
//! resolved the corpus as `CARGO_MANIFEST_DIR/../../../..`, which named a different
//! directory from `rust/tools/fixture-tools`, so the anchor is resolved once
//! (`degenbot_fixture_tools::paths`) from the repository root's own markers.
//!
//! Usage:
//!
//!     cargo run --locked --manifest-path rust/Cargo.toml \
//!         -p degenbot-fixture-tools --features sql-ledger \
//!         --bin generate_aave_adversarial_captures -- \
//!         --check tests/fixtures/cassettes/aave_adversarial tests/fixtures/sql_goldens/aave_adversarial
//!
//! `just check-aave-captures` is this exact invocation as a recipe. The `sql-ledger`
//! lane feature is REQUIRED (the `[[bin]]` entry's required-features — without the
//! feature the `degenbot_db::sql_ledger` import fails E0432). Default mode (re)writes
//! the two fixture homes; `--check` regenerates and exits 1 on any byte drift against
//! the committed artifacts.
//!
//! The two positional homes the recipe passes are accepted and ignored, exactly as they
//! were before the move (the program derives its homes from the resolver). The one
//! argument that DOES move a home is `--fixtures-home <dir>`, which re-points both homes
//! at a copy: it is how the drift gate's red path is demonstrated without touching the
//! committed corpus.

// Run-once diagnostic program: stdout/stderr reports ARE its interface (the
// generate_evm_oracle_captures precedent), and the two-pass determinism gate
// asserts by panic — the same scoping the committed examples carried. The
// `unwrap_used` entry the example carried is gone: this file never unwraps, and
// a `[[bin]]` in this package is checked under the workspace lint set, so an
// unfulfilled expectation is itself a failure (`cargo clippy -p
// degenbot-fixture-tools --all-targets --features sql-ledger -- --deny warnings`).
#![expect(
    clippy::print_stdout,
    clippy::print_stderr,
    clippy::too_many_lines,
    clippy::expect_used,
    clippy::panic
)]

use std::path::{Path, PathBuf};
use std::sync::atomic::AtomicBool;
use std::sync::Arc;

use alloy::primitives::{keccak256, Address, Bytes, B256, U256};
use alloy::transports::Transport as _;
use degenbot_aave::updater::{
    run_aave_sync, AaveSyncSpec, CheckpointCadence, ContinuousSyncReport, NoProgress, PollPolicy,
    RevisionChange, VerifyPolicy,
};
use degenbot_db::aave_seed::{
    AaveContractSeed, AaveForwardCursor, AaveMarketSeed, AaveReserveSeed, AaveSeedWriter,
    Erc20SeedMetadata,
};
use degenbot_db::aave_updater::AaveUpdaterDb;
use degenbot_db::fixture::FixtureDb;
use degenbot_db::sql_ledger::LedgerDb;
use degenbot_db::sync::{EvidenceLimits, StoppingPolicy};
use degenbot_fixture_tools::{forward, ledger, paths};
use degenbot_rpc::cassette::{
    rfc3339_utc, write_artifact, Cassette, CassetteProvenance, CassetteSpan, RecordingTransport,
};
use degenbot_rpc::cassette_replay::CassetteReplayTransport;
use degenbot_rpc::observation::AlloyObservationProvider;
use degenbot_rpc::provider::AlloyProvider;
use degenbot_simulation::capture::{
    scripted_actor_creation_code, scripted_argument_actor_creation_code,
    scripted_coordinator_creation_code, ActorBranch, ScratchDriver, ScriptedAnswer, ScriptedLog,
    FINALITY_LAG,
};
use tempfile::TempDir;

/// The chain every scenario serves (mainnet-shaped; the oracle-corpus convention).
const CHAIN_ID: u64 = 1;
/// Deterministic block-timestamp base: block `b` serves `TS_BASE + b`.
const TS_BASE: u64 = 1_700_000_000;
/// The actor-deploy block (the frames' coordinates are scenario constants
/// from here on; the chunk spans start at this block).
const DEPLOY_BLOCK: u64 = 1000;
/// Actor-deploy/call frame gas (the tier-3 harnesses' documented budget).
const FRAME_GAS: u64 = 16_700_000;
/// The chunk span's end for every scenario (the frames land at 1001/1002).
const SPAN_TO: u64 = 1002;

/// The clock every run's registry writes are stated against: the same fixed
/// instant the replay suite gates the committed goldens with, so a recorded run
/// and its replayed twin state one clock.
const RUN_NOW_MS: i64 = 1_000;

// ── event topics (the decoder crate's constants are the source of truth;
//    the actors' emitted topics must match the fetch filters + decoders
//    exactly — an off-by-one topic would decode-skip, and this generator's
//    recorded-entry assertions make that loud) ─────────────────────────────

fn aave_repay_topic() -> B256 {
    alloy::primitives::b256!("0xa534c8dbe71f871f9f3530e97a74601fea17b426cae02e1c5aee42c96c784051")
}

fn aave_burn_topic() -> B256 {
    alloy::primitives::b256!("0x4cf25bc1d991c17529c25213d3cc0cda295eeaad5f13f361969b12ea48015f90")
}

fn aave_mint_topic() -> B256 {
    alloy::primitives::b256!("0x458f5fa412d0f69b08dd84872b0215675cc67bc1d5b6fd93300a1c3878b86196")
}

fn aave_borrow_topic() -> B256 {
    alloy::primitives::b256!("0xb3d084820fb1a9decffb176436bd02558d15fac9b0ddfed8c465bc7359d7dce0")
}

fn aave_upgraded_topic() -> B256 {
    alloy::primitives::b256!("0xbc7cd75a20ee27fd9adebab32041f755214dbc6bffa90cc0225b39da2e5c2d3b")
}

fn erc20_transfer_topic() -> B256 {
    alloy::primitives::b256!("0xddf252ad1be2c89b69c2b068fc378daa952ba7f163c4a11628f55a4df523b3ef")
}

/// The seeded aToken/vToken revision (the recorder's `AAVE_SEED_TOKEN_REVISION`
/// convention): era-accurate for the discount-era fixture chain.
const SEED_TOKEN_REVISION: u32 = 1;

/// The seeded POOL contract revision (chain-verified for the QR7QVT corpus
/// era; drives the parser's scaled-amount tolerance gate).
const SEED_POOL_REVISION: u32 = 11;
/// The seeded `POOL_CONFIGURATOR` revision (the recorder's seed shape).
const SEED_CONFIGURATOR_REVISION: u32 = 8;

/// RAY (1e27) — the index every first event carries, so the scaled-amount
/// math reduces to the raw amounts (deterministic literals).
fn ray() -> U256 {
    U256::from(1_000_000_000_000_000_000_000_000_000u128)
}

/// 1.05e27 — the revival fixture's second index (the 5% index movement that
/// makes the accrual event's balance-increase non-zero).
fn idx2() -> U256 {
    U256::from(1_050_000_000_000_000_000_000_000_000u128)
}

fn eth18(whole: u64) -> U256 {
    U256::from(whole) * U256::from(10).pow(U256::from(18))
}

fn word(value: U256) -> [u8; 32] {
    value.to_be_bytes::<32>()
}

fn addr_word(address: &Address) -> [u8; 32] {
    let mut w = [0u8; 32];
    w[12..].copy_from_slice(address.as_slice());
    w
}

// ── pinned chain literals (independent constants: the free addresses are
//    scenario-fixed; the actor addresses are CREATE-derived from the frame
//    sequence and pinned — a frame-order change fails the pin loudly) ──────

/// The GHO underlying token (a free literal: no actor needed — it only names
/// a topic word + the erc20/gho rows).
const W3_GHO: &str = "0x4040404040404040404040404040404040404040";
/// The GHO aToken (free literal; no logs from it in these scenarios).
const W3_ATOKEN: &str = "0x4141414141414141414141414141414141414141";
/// The address-provider/configurator/oracle contract rows (free literals;
/// their getLogs passes serve empty answers — no actors needed).
const W3_ADDRESS_PROVIDER: &str = "0x7070707070707070707070707070707070707070";
const W3_CONFIGURATOR: &str = "0x7272727272727272727272727272727272727272";
const W3_PRICE_ORACLE: &str = "0x7474747474747474747474747474747474747474";
/// The scenario-2 pool row (its getLogs pass serves an empty answer — no
/// pool events in that scenario, so no actor either).
const W3_S2_POOL: &str = "0x5050505050505050505050505050505050505050";
/// Scenario-2 asset literals (underlying/aToken pairs; the vTokens are the
/// deployed actors).
const W3_S2_UNDERLYING_1: &str = "0x5151515151515151515151515151515151515151";
const W3_S2_ATOKEN_1: &str = "0x5252525252525252525252525252525252525252";
const W3_S2_UNDERLYING_2: &str = "0x5353535353535353535353535353535353535353";
const W3_S2_ATOKEN_2: &str = "0x5454545454545454545454545454545454545454";
/// The repeat-burn user (scenario 1) and the revival fixture's borrower
/// (scenario 3) — free address literals.
const W3_S1_USER: &str = "0xa1a1a1a1a1a1a1a1a1a1a1a1a1a1a1a1a1a1a1a1";
const W3_S3_USER: &str = "0xb2b2b2b2b2b2b2b2b2b2b2b2b2b2b2b2b2b2b2b2";
/// The scenario-4 pool row (its getLogs pass serves an empty answer — the
/// scenario emits configurator events only).
const W3_S4_POOL: &str = "0x5656565656565656565656565656565656565656";
/// The scenario-4 non-zero category oracle: a free literal (the emitted
/// payload word only, nothing reads it). Its letters differ in case under
/// EIP-55, so the stored checksum is distinguishable from the literal and the
/// replay's pin is load-bearing.
const W3_S4_ORACLE: &str = "0xabababababababababababababababababababab";
/// The scenario-4 category ids: the real-oracle category and the zero-oracle
/// one.
const W3_S4_CATEGORY_REAL: u8 = 1;
const W3_S4_CATEGORY_ZERO: u8 = 2;

/// The scenario-5 pool row (no pool logs; its getLogs pass serves nothing).
const W3_S5_POOL: &str = "0x5757575757575757575757575757575757575757";
/// The scenario-5 reserves' token addresses. The two UNDERLYINGS are the
/// deployed metadata actors (each reserve's metadata burst must state at least
/// one field); the aToken/vToken/stable/strategy addresses are free literals
/// whose EIP-1967 implementation slots the scenario states.
const W3_S5_ATOKEN_A: &str = "0x6161616161616161616161616161616161616161";
const W3_S5_VTOKEN_A: &str = "0x6262626262626262626262626262626262626262";
const W3_S5_STABLE_A: &str = "0x6363636363636363636363636363636363636363";
const W3_S5_STRATEGY_A: &str = "0x6464646464646464646464646464646464646464";
const W3_S5_ATOKEN_B: &str = "0x6565656565656565656565656565656565656565";
const W3_S5_VTOKEN_B: &str = "0x6666666666666666666666666666666666666666";
const W3_S5_STABLE_B: &str = "0x6767676767676767676767676767676767676767";
const W3_S5_STRATEGY_B: &str = "0x6868686868686868686868686868686868686868";
/// Reserve A's `getSourceOfAsset` answer — a real source address, so the row's
/// `price_source` is that address's EIP-55 checksum.
const W3_S5_SOURCE: &str = "0xcdcdcdcdcdcdcdcdcdcdcdcdcdcdcdcdcdcdcdcd";
/// The cold-boot `AssetSourceUpdated`'s source: stated at an EARLIER logIndex
/// than reserve B's `ReserveInitialized`, whose zero answer then overwrites it.
/// The final row proves the ordering; the statement ledger keeps both.
const W3_S5_EARLY_SOURCE: &str = "0xefefefefefefefefefefefefefefefefefefefef";
/// The oracle actor's fallback answer — a sentinel no reserve's source can be,
/// so a dispatch miss would land in the golden as an obviously wrong value.
const W3_S5_ORACLE_SENTINEL: &str = "0xdead000000000000000000000000000000000000";
/// The oracle actor's SIGNAL argument word: the frame that drives it emits the
/// cold-boot `AssetSourceUpdated` from the oracle's own address. It cannot
/// collide with a reserve's argument (an ABI address word's high twelve bytes
/// are zero).
const W3_S5_ORACLE_SIGNAL: [u8; 32] = [0x5e; 32];
/// The EIP-1967 implementation slot
/// (`bytes32(uint256(keccak256("eip1967.proxy.implementation")) - 1)`): the slot
/// a proxy's logic address lives in.
const EIP_1967_IMPLEMENTATION_SLOT_HEX: &str =
    "360894a13ba1a3210667c828492db98dca3e2076cc3735a920a3ca505d382bbc";

/// The CREATE-derived actor addresses (pinned literals — the replay suite
/// seeds the same addresses; a frame-sequence change fails these pins loudly
/// instead of silently re-seeding a different chain).
const ACTOR_PINS: &[(&str, &str)] = &[
    (
        "s1.pool_actor",
        "0xBd770416a3345F91E4B34576cb804a576fa48EB1",
    ),
    (
        "s1.vtoken_actor",
        "0x5a443704dd4B594B382c22a083e2BD3090A6feF3",
    ),
    (
        "s1.coordinator",
        "0x47e9Fbef8C83A1714F1951F142132E6e90F5fa5D",
    ),
    (
        "s2.impl_actor",
        "0xBd770416a3345F91E4B34576cb804a576fa48EB1",
    ),
    (
        "s2.proxy_1_actor",
        "0x5a443704dd4B594B382c22a083e2BD3090A6feF3",
    ),
    (
        "s2.proxy_2_actor",
        "0x47e9Fbef8C83A1714F1951F142132E6e90F5fa5D",
    ),
    (
        "s3.pool_actor",
        "0xBd770416a3345F91E4B34576cb804a576fa48EB1",
    ),
    (
        "s3.vtoken_actor",
        "0x5a443704dd4B594B382c22a083e2BD3090A6feF3",
    ),
    (
        "s3.coordinator",
        "0x47e9Fbef8C83A1714F1951F142132E6e90F5fa5D",
    ),
    (
        "s4.configurator",
        "0xBd770416a3345F91E4B34576cb804a576fa48EB1",
    ),
    (
        "s5.impl_actor",
        "0xBd770416a3345F91E4B34576cb804a576fa48EB1",
    ),
    (
        "s5.underlying_a",
        "0x5a443704dd4B594B382c22a083e2BD3090A6feF3",
    ),
    (
        "s5.underlying_b",
        "0x47e9Fbef8C83A1714F1951F142132E6e90F5fa5D",
    ),
    ("s5.oracle", "0x8Be503bcdEd90ED42Eff31f56199399B2b0154CA"),
    (
        "s5.configurator",
        "0x47c5e40890bcE4a473A49D7501808b9633F29782",
    ),
];

/// The pinned address for one actor label (zero = intentionally unpinned).
fn actor_pin(label: &str) -> Address {
    let raw = ACTOR_PINS
        .iter()
        .find(|(name, _)| *name == label)
        .unwrap_or_else(|| panic!("unknown actor pin label {label}"))
        .1;
    raw.parse().expect("pinned actor literal parses")
}

/// Cross-check one resolved deploy address against its pin (loud on drift;
/// an unpinned zero literal fails with the resolved value to copy in).
fn assert_pin(label: &str, resolved: Address) {
    let pinned = actor_pin(label);
    assert!(
        !pinned.is_zero(),
        "UNPINNED actor address {label}: resolved {resolved} — pin it in ACTOR_PINS \
         (and mirror it in the replay suite's seed literals)"
    );
    assert_eq!(
        pinned, resolved,
        "pinned {label} address drifted: pinned {pinned}, resolved {resolved} — the frame \
         sequence moved; re-pin both the generator and the replay suite"
    );
}

/// The getDiscountPercent answer the fixture chain serves (basis points —
/// 2000 = 20.00%): the recorded path-#2 RPC's answer for both the cross-tx
/// capture and the revival fixture.
fn discount_answer_word() -> [u8; 32] {
    word(U256::from(2_000u64))
}

/// The `DEBT_TOKEN_REVISION()` answer the scenario-2 implementation actor
/// serves. Both same-impl probes read this value — the recorded answers are
/// chain-truthful (one implementation, one revision constant); the two
/// cassette entries differ by BLOCK TAG, which is exactly the memo
/// contract's block lane. The static assertion pins the fixture premise:
/// the recorded revision sits below the deprecation revision.
const _: () = assert!(
    RevisionChange::GhoDiscountRetirement.introduced_at() > 1,
    "the revival fixture's premise (DEBT_TOKEN_REVISION 1 < the retiring revision) moved"
);

fn impl_revision_word() -> [u8; 32] {
    word(U256::from(2u64))
}

// ── the scripted actors ──────────────────────────────────────────────────

/// Scenario 1: the pool actor emits the paired `Repay` (GHO reserve) and the
/// vToken actor the paired `Burn` — the same logs every call, so the two tx
/// frames differ only by block/tx-hash (the overlay case needs exactly that:
/// the SAME user acting across txs). The vToken actor's fallback word is the
/// `getDiscountPercent` answer (the discount pre-pass's RPC surface targets
/// the GHO vToken).
fn s1_actors(user: Address, gho: Address) -> (Vec<u8>, Vec<u8>) {
    let repay_amount = eth18(105);
    let pool_actor = scripted_actor_creation_code(
        &[ActorBranch::new(
            1,
            vec![ScriptedLog::new(
                vec![
                    aave_repay_topic(),
                    B256::from(addr_word(&gho)),
                    B256::from(addr_word(&user)),
                    B256::from(addr_word(&user)),
                ],
                {
                    let mut d = Vec::with_capacity(64);
                    d.extend_from_slice(&word(repay_amount));
                    d.extend_from_slice(&word(U256::ZERO)); // useATokens = false
                    d
                },
            )],
            word(U256::ONE),
        )],
        word(U256::ZERO),
    )
    .expect("scenario-1 pool actor assembles");
    let v_token_actor = scripted_actor_creation_code(
        &[ActorBranch::new(
            1,
            vec![ScriptedLog::new(
                vec![
                    aave_burn_topic(),
                    B256::from(addr_word(&user)), // from
                    B256::from(addr_word(&user)), // target
                ],
                {
                    let mut d = Vec::with_capacity(96);
                    d.extend_from_slice(&word(repay_amount)); // value (pairing: value + 0 == repay)
                    d.extend_from_slice(&word(U256::ZERO)); // balanceIncrease
                    d.extend_from_slice(&word(ray())); // index
                    d
                },
            )],
            discount_answer_word(),
        )],
        discount_answer_word(),
    )
    .expect("scenario-1 vToken actor assembles");
    (pool_actor, v_token_actor)
}

/// Scenario 2: two proxy actors (each emits `Upgraded(impl)` on its branch)
/// + the implementation actor (a pure fallback responder: the revision word).
fn s2_actors(impl_address: Address) -> (Vec<u8>, Vec<u8>, Vec<u8>) {
    let upgraded_log = || {
        ScriptedLog::new(
            vec![aave_upgraded_topic(), B256::from(addr_word(&impl_address))],
            Vec::new(),
        )
    };
    let proxy_1 = scripted_actor_creation_code(
        &[ActorBranch::new(1, vec![upgraded_log()], word(U256::ONE))],
        word(U256::ZERO),
    )
    .expect("scenario-2 proxy-1 actor assembles");
    let proxy_2 = scripted_actor_creation_code(
        &[ActorBranch::new(1, vec![upgraded_log()], word(U256::ONE))],
        word(U256::ZERO),
    )
    .expect("scenario-2 proxy-2 actor assembles");
    // The implementation: no branches — EVERY call (the memo's
    // `DEBT_TOKEN_REVISION()` reads at both blocks) falls through to the
    // revision word.
    let implementation = scripted_actor_creation_code(&[] as &[ActorBranch], impl_revision_word())
        .expect("scenario-2 implementation actor assembles");
    (proxy_1, proxy_2, implementation)
}

/// Scenario 3: the pool actor emits the paired `Borrow`; the vToken actor's
/// branch 0x01 emits the paired `Mint` + the ERC20 `Transfer(0→user)` the
/// borrow matcher asserts exactly one of; branch 0x02 emits the
/// pure-interest accrual Mint (value == balanceIncrease, moved index) the
/// fixture's second tx drives; the fallback answers `getDiscountPercent`.
fn s3_actors(user: Address, gho: Address) -> (Vec<u8>, Vec<u8>) {
    let borrow_amount = eth18(100);
    let pool_actor = scripted_actor_creation_code(
        &[ActorBranch::new(
            1,
            vec![ScriptedLog::new(
                vec![
                    aave_borrow_topic(),
                    B256::from(addr_word(&gho)),
                    B256::from(addr_word(&user)),
                    B256::from(word(U256::ZERO)), // referralCode 0
                ],
                {
                    let mut d = Vec::with_capacity(128);
                    d.extend_from_slice(&addr_word(&user)); // user
                    d.extend_from_slice(&word(borrow_amount)); // amount
                    d.extend_from_slice(&word(U256::from(2u64))); // variable rate mode
                    d.extend_from_slice(&word(U256::ZERO)); // borrowRate
                    d
                },
            )],
            word(U256::ONE),
        )],
        word(U256::ZERO),
    )
    .expect("scenario-3 pool actor assembles");
    let mint_log = |value: U256, balance_increase: U256, index: U256| {
        ScriptedLog::new(
            vec![
                aave_mint_topic(),
                B256::from(addr_word(&user)), // caller
                B256::from(addr_word(&user)), // onBehalfOf
            ],
            {
                let mut d = Vec::with_capacity(96);
                d.extend_from_slice(&word(value));
                d.extend_from_slice(&word(balance_increase));
                d.extend_from_slice(&word(index));
                d
            },
        )
    };
    let transfer_log = ScriptedLog::new(
        vec![
            erc20_transfer_topic(),
            B256::from(addr_word(&Address::ZERO)),
            B256::from(addr_word(&user)),
        ],
        word(borrow_amount).to_vec(),
    );
    let v_token_actor = scripted_actor_creation_code(
        &[
            ActorBranch::new(
                1,
                vec![mint_log(borrow_amount, U256::ZERO, ray()), transfer_log],
                discount_answer_word(),
            ),
            ActorBranch::new(
                2,
                vec![mint_log(eth18(5), eth18(5), idx2())],
                discount_answer_word(),
            ),
        ],
        discount_answer_word(),
    )
    .expect("scenario-3 vToken actor assembles");
    (pool_actor, v_token_actor)
}

/// The `keccak256("EModeCategoryAdded(uint8,uint256,uint256,uint256,address,string)")`
/// topic — the decoder constant's value; the configurator pass' topic filter
/// must match it exactly.
fn aave_emode_category_added_topic() -> B256 {
    alloy::primitives::b256!("0x0acf8b4a3cace10779798a89a206a0ae73a71b63acdd3be2801d39c2ef7ab3cb")
}

/// One `EModeCategoryAdded` log's data: the three LTV words, the oracle word,
/// the dynamic `label`'s offset, then the length-prefixed label payload (the
/// decoder reads exactly that layout).
fn emode_category_data(
    oracle: Address,
    ltv: u64,
    threshold: u64,
    bonus: u64,
    label: &str,
) -> Vec<u8> {
    let mut data = Vec::with_capacity(7 * 32);
    data.extend_from_slice(&word(U256::from(ltv)));
    data.extend_from_slice(&word(U256::from(threshold)));
    data.extend_from_slice(&word(U256::from(bonus)));
    data.extend_from_slice(&addr_word(&oracle));
    data.extend_from_slice(&word(U256::from(5u64 * 32))); // the label's offset
    data.extend_from_slice(&word(U256::from(label.len() as u64)));
    let mut padded = label.as_bytes().to_vec();
    padded.resize(32, 0);
    data.extend_from_slice(&padded);
    data
}

/// Scenario 4: the configurator actor emits BOTH `EModeCategoryAdded` logs in
/// one branch — category 1 with a real oracle, category 2 with the zero oracle.
/// The pair is the encoding decision's contrast: the real answer checksums to
/// itself, the zero answer checksums to the zero-address value.
fn s4_configurator_creation_code() -> Vec<u8> {
    let category = |id: u8, oracle: Address, label: &str| {
        ScriptedLog::new(
            vec![
                aave_emode_category_added_topic(),
                B256::from(word(U256::from(id))),
            ],
            emode_category_data(oracle, 9_000, 9_500, 10_100, label),
        )
    };
    scripted_actor_creation_code(
        &[ActorBranch::new(
            1,
            vec![
                category(
                    W3_S4_CATEGORY_REAL,
                    fixture_address(W3_S4_ORACLE),
                    "Fixture EMode",
                ),
                category(W3_S4_CATEGORY_ZERO, Address::ZERO, "Zero Oracle"),
            ],
            word(U256::ONE),
        )],
        word(U256::ZERO),
    )
    .expect("scenario-4 configurator actor assembles")
}

/// The `keccak256("ReserveInitialized(address,address,address,address,address)")`
/// topic (the decoder constant's value).
fn aave_reserve_initialized_topic() -> B256 {
    alloy::primitives::b256!("0x3a0ca721fc364424566385a1aa271ed508cc2c0949c2272575fb3013a163a45f")
}

/// The `keccak256("AssetSourceUpdated(address,address)")` topic (the decoder
/// constant's value).
fn aave_asset_source_updated_topic() -> B256 {
    alloy::primitives::b256!("0x22c5b7b2d8561d39f7f210b6b326a1aa69f15311163082308ac4877db6339dc1")
}

/// The EIP-1967 implementation slot as a `U256`.
fn eip_1967_slot() -> U256 {
    U256::from_str_radix(EIP_1967_IMPLEMENTATION_SLOT_HEX, 16)
        .expect("the EIP-1967 implementation slot hex is a U256")
}

/// One `ReserveInitialized` log: `asset` and `aToken` indexed, then the
/// stable/variable/strategy address words.
fn reserve_initialized_log(
    asset: Address,
    a_token: Address,
    stable_debt_token: Address,
    variable_debt_token: Address,
    strategy: Address,
) -> ScriptedLog {
    let mut data = Vec::with_capacity(96);
    data.extend_from_slice(&addr_word(&stable_debt_token));
    data.extend_from_slice(&addr_word(&variable_debt_token));
    data.extend_from_slice(&addr_word(&strategy));
    ScriptedLog::new(
        vec![
            aave_reserve_initialized_topic(),
            B256::from(addr_word(&asset)),
            B256::from(addr_word(&a_token)),
        ],
        data,
    )
}

/// Scenario 5's oracle actor: ONE contract answering `getSourceOfAsset(address)`
/// per reserve — the argument lane's reason to exist. Reserve A's answer is a
/// real source address, reserve B's the zero word; any other argument (or any
/// other calldata shape) falls through to the sentinel.
fn s5_oracle_creation_code(underlying_a: Address, underlying_b: Address) -> Vec<u8> {
    scripted_argument_actor_creation_code(
        &[
            ScriptedAnswer::new(
                addr_word(&underlying_a),
                Vec::new(),
                addr_word(&fixture_address(W3_S5_SOURCE)),
            ),
            ScriptedAnswer::new(addr_word(&underlying_b), Vec::new(), word(U256::ZERO)),
            // The signal answer: a frame calling the oracle with this argument
            // emits the cold-boot `AssetSourceUpdated` for reserve B from the
            // oracle's own address — the emitter the oracle log pass filters on.
            ScriptedAnswer::new(
                W3_S5_ORACLE_SIGNAL,
                vec![ScriptedLog::new(
                    vec![
                        aave_asset_source_updated_topic(),
                        B256::from(addr_word(&underlying_b)),
                        B256::from(addr_word(&fixture_address(W3_S5_EARLY_SOURCE))),
                    ],
                    Vec::new(),
                )],
                word(U256::ZERO),
            ),
        ],
        addr_word(&fixture_address(W3_S5_ORACLE_SENTINEL)),
    )
    .expect("scenario-5 oracle actor assembles")
}

/// Scenario 5's configurator actor: the branch one call frame drives emits both
/// reserves' `ReserveInitialized` (the cold-boot `AssetSourceUpdated` comes
/// from the oracle's own signal frame, earlier in the same block).
fn s5_configurator_creation_code(
    underlying_a: Address,
    underlying_b: Address,
    a_token_a: Address,
    v_token_a: Address,
    a_token_b: Address,
    v_token_b: Address,
) -> Vec<u8> {
    scripted_actor_creation_code(
        &[ActorBranch::new(
            1,
            vec![
                reserve_initialized_log(
                    underlying_a,
                    a_token_a,
                    fixture_address(W3_S5_STABLE_A),
                    v_token_a,
                    fixture_address(W3_S5_STRATEGY_A),
                ),
                reserve_initialized_log(
                    underlying_b,
                    a_token_b,
                    fixture_address(W3_S5_STABLE_B),
                    v_token_b,
                    fixture_address(W3_S5_STRATEGY_B),
                ),
            ],
            word(U256::ZERO),
        )],
        word(U256::ZERO),
    )
    .expect("scenario-5 configurator actor assembles")
}

// ── the seed (the replay-suite substrate shape, per scenario) ────────────

/// The address one pinned fixture literal names (the seed values are scenario
/// constants, so a malformed literal is a generator bug).
fn fixture_address(literal: &str) -> Address {
    literal.parse().expect("fixture address literal parses")
}

/// The contract rows one scenario's seed states: the roles the fetch plan
/// filters its log passes by, and the role the reserve arm reads a price source
/// from. The oracle is the adversarial-corpus fixture literal unless a scenario deploys its
/// own; the pool and configurator are per scenario because a scenario's log
/// emitter must be an account its code actually runs on.
#[derive(Clone, Copy)]
struct SeedContracts {
    pool: Address,
    configurator: Address,
    oracle: Address,
}

impl SeedContracts {
    /// The fixture-default seed: the scenario's pool + configurator emitters and
    /// the shared price-oracle literal.
    fn new(pool: Address, configurator: Address) -> Self {
        Self {
            pool,
            configurator,
            oracle: fixture_address(W3_PRICE_ORACLE),
        }
    }

    /// The same seed with a scenario-deployed price oracle (the contract a
    /// reserve initialization's `getSourceOfAsset` read targets).
    fn with_oracle(mut self, oracle: Address) -> Self {
        self.oracle = oracle;
        self
    }
}

/// Seed the harness DB the recorder's `--kind aave-run` flow builds (the
/// `aave_config_cassette_replay` seeding shape) through the fixture-only typed
/// capability (`degenbot_db::aave_seed`): the market row at the bootstrap
/// block, the warm-boot contract rows with their revisions, the `Forward` claim
/// the recorded run proves, and the reserve assets via the `ReserveInitialized`
/// substrate. The whole seed is one transaction, so a failed one leaves no
/// partial harness DB. Returns `(db path, market id)`.
fn seeded_db(
    dir: &Path,
    file_name: &str,
    contracts: SeedContracts,
    reserves: &[AaveReserveSeed<'_>],
    cursor: AaveForwardCursor,
) -> (PathBuf, i64) {
    let path = dir.join(file_name);
    let seed = AaveMarketSeed {
        chain_id: 1,
        name: "Aave Ethereum Market",
        bootstrap_block: 16_291_070,
        // The warm-boot contract rows (bootstrap_pool_contracts no-ops on
        // both POOL + POOL_CONFIGURATOR being present — no RPC).
        contracts: vec![
            AaveContractSeed {
                name: "POOL_ADDRESS_PROVIDER",
                address: fixture_address(W3_ADDRESS_PROVIDER),
                revision: None,
            },
            AaveContractSeed {
                name: "POOL",
                address: contracts.pool,
                revision: Some(SEED_POOL_REVISION),
            },
            AaveContractSeed {
                name: "POOL_CONFIGURATOR",
                address: contracts.configurator,
                revision: Some(SEED_CONFIGURATOR_REVISION),
            },
            AaveContractSeed {
                name: "PRICE_ORACLE",
                address: contracts.oracle,
                revision: None,
            },
        ],
        cursor,
        reserves: reserves.to_vec(),
    };
    let market_id = AaveSeedWriter::open(&path)
        .expect("seed db opens")
        .seed(&seed)
        .expect("the synthetic market seed commits");
    (path, market_id)
}

/// The tables one Aave chunk apply touches, in the dump's fixed
/// (alphabetical) order (the `aave_config_cassette_replay` list).
const DUMP_TABLES: &[&str] = &[
    "aave_gho_tokens",
    "aave_v3_asset_configs",
    "aave_v3_assets",
    "aave_v3_collateral_positions",
    "aave_v3_contracts",
    "aave_v3_debt_positions",
    "aave_v3_emode_categories",
    "aave_v3_markets",
    "aave_v3_user_collateral_configs",
    "aave_v3_users",
    "erc20_tokens",
];

// ── the recording run + the SQL golden pass (the shared generator shape) ──

/// One scenario's generation products.
struct ScenarioArtifacts {
    name: &'static str,
    cassette: Vec<u8>,
    ledger: String,
    dump: String,
}

/// The scenario's forward run: the RAW NUMERIC target (exact, so the advisory
/// preview reads no tag), its own text so a repeated request is recognized, one
/// chunk covering the whole span, and the run's fixed clock.
fn scenario_spec(
    market_id: i64,
    provider: Arc<dyn alloy::providers::Provider<alloy::network::Ethereum>>,
) -> AaveSyncSpec {
    let provider = AlloyProvider::from_provider(provider);
    AaveSyncSpec {
        chain_id: 1,
        market_id,
        stopping: StoppingPolicy::update_at(SPAN_TO),
        observe: Arc::new(AlloyObservationProvider::with_clock(
            provider.clone(),
            RUN_NOW_MS,
        )),
        provider,
        cancel: Arc::new(AtomicBool::new(false)),
        poll: PollPolicy::production(),
        chunk_size: SPAN_TO - DEPLOY_BLOCK + 1,
        max_block_range: 10_000,
        max_chunks: None,
        cadence: CheckpointCadence::every(32).unwrap_or_else(|_| unreachable!("32 is non-zero")),
        limits: EvidenceLimits::DEFAULT,
        verify: VerifyPolicy::default(),
        progress: Arc::new(NoProgress),
        now_ms: RUN_NOW_MS,
    }
}

/// The scenario's recording seam: the scripted chain itself, whose tag answers are
/// the complete block bodies at its head (`latest`) and one finality lag below
/// (`finalized`), so the ledger records the two reads the forward driver's
/// authoritative ceiling check makes. Returns the recorder and the exact hash the
/// seeded `Forward` claim names (the block below the first frame).
fn scripted_recorder(driver: &mut ScratchDriver) -> (RecordingTransport, AaveForwardCursor) {
    let chain = driver.chain().clone();
    let cursor = AaveForwardCursor::at(
        degenbot_core::runtime::get_runtime()
            .block_on(forward::forward_cursor_anchor(
                &chain.as_alloy_provider(),
                DEPLOY_BLOCK - 1,
            ))
            .expect("the scripted chain serves the block below its first frame"),
    );
    // The fixture chain states the window's ceiling itself: it serves `latest` at
    // its head and `finalized` one finality lag below, so advancing the head to the
    // span end plus that lag makes the span end exactly the ceiling the capture
    // records.
    driver
        .advance_to(SPAN_TO + FINALITY_LAG)
        .expect("the served head advances to the window's ceiling");
    let recorder = RecordingTransport::new(chain.boxed());
    (recorder, cursor)
}

/// Run the REAL forward backfill over the recording transport, one chunk
/// covering the whole span (the QR7QVT recording shape: the run resolves its
/// window from the seeded cursor, so no ancillary block-tag re-issue).
fn run_recorded_chunk(
    db_path: &Path,
    market_id: i64,
    provider: degenbot_rpc::provider::AlloyProvider,
) -> ContinuousSyncReport {
    let (db, _state) = FixtureDb::open_for_writes(db_path).expect("record db opens");
    run_aave_sync(
        &AaveUpdaterDb::borrow_fixture(&db),
        scenario_spec(market_id, provider.provider_arc()),
    )
    .expect("the recording run of the scenario chunk must commit cleanly")
}

/// The SQL golden pass: replay the committed cassette BYTES through the
/// ledger (the same per-chunk shape the recording run used).
fn golden_pass(
    cassette_bytes: &[u8],
    seed: impl FnOnce(&Path, &str) -> (PathBuf, i64),
) -> (String, String) {
    let cassette = Cassette::from_json_bytes(cassette_bytes).expect("reparse");
    let replay_provider = CassetteReplayTransport::new(cassette).as_alloy_provider();
    let dir = TempDir::new().expect("golden temp dir");
    let (db2, market_id) = seed(dir.path(), "golden.db");
    let (ledger, _state) = LedgerDb::open_for_writes(&db2).expect("ledger opens");
    run_aave_sync(
        &AaveUpdaterDb::borrow_fixture(ledger.db()),
        scenario_spec(market_id, replay_provider.provider_arc()),
    )
    .expect("the golden replay of the scenario chunk must commit cleanly");
    // The two goldens come from the shared ledger pattern
    // (`degenbot_fixture_tools::ledger::goldens`), so the adversarial and oracle generators
    // (and every later one) dump the same shape from the same armed session.
    ledger::goldens(&ledger, DUMP_TABLES).expect("the SQL goldens")
}

/// The scenario's provenance — fully deterministic (the pinned source string,
/// the epoch-anchored capture time; no wall clock). The scenario name rides
/// the source string.
fn provenance(name: &'static str, source: &'static str) -> CassetteProvenance {
    CassetteProvenance {
        source: format!("{source} [{name}]"),
        recorded_at: rfc3339_utc(0),
        span: CassetteSpan {
            from_block: DEPLOY_BLOCK,
            to_block: SPAN_TO,
        },
    }
}

/// The keccak-256 label for one artifact (deterministic content hash for the
/// sign-off table; the drift gates re-verify the bytes themselves).
fn content_hash(bytes: &[u8]) -> String {
    format!(
        "keccak:0x{}",
        alloy::primitives::hex::encode(keccak256(bytes))
    )
}

/// The scenario-1 recording pass: drive the actors, run the chunk loop over
/// the recording transport, flush the cassette, replay for the SQL goldens.
fn generate_s1() -> ScenarioArtifacts {
    let name = "w3_aave_cross_tx_fact_dependence";
    let user: Address = W3_S1_USER.parse().expect("user literal");
    let gho: Address = W3_GHO.parse().expect("gho literal");
    let (pool_creation, vtoken_creation) = s1_actors(user, gho);

    let mut driver = ScratchDriver::new(CHAIN_ID, DEPLOY_BLOCK, TS_BASE);
    let pool_actor = driver
        .deploy_frame(Bytes::from(pool_creation), FRAME_GAS)
        .expect("pool actor deploys");
    assert_pin("s1.pool_actor", pool_actor);
    let v_token_actor = driver
        .deploy_frame(Bytes::from(vtoken_creation), FRAME_GAS)
        .expect("vToken actor deploys");
    assert_pin("s1.vtoken_actor", v_token_actor);
    let coordinator = driver
        .deploy_frame(
            Bytes::from(
                scripted_coordinator_creation_code(
                    &[(pool_actor, 1), (v_token_actor, 1)],
                    word(U256::ONE),
                )
                .expect("coordinator assembles"),
            ),
            FRAME_GAS,
        )
        .expect("coordinator deploys");
    assert_pin("s1.coordinator", coordinator);

    // The two tx frames: the SAME coordinator call at two blocks — tx N
    // (first-seen user, the path-#2 RPC) and tx N+1 (the overlay read).
    for block in [1001, 1002] {
        driver.advance_to(block).expect("head advances");
        driver
            .call_frame(coordinator, Bytes::from(vec![0u8; 1]), FRAME_GAS)
            .unwrap_or_else(|e| panic!("scenario-1 coordinator frame at {block}: {e}"));
    }
    // The recording run over the seeded harness DB (one chunk [1000..1002]).
    let dir = TempDir::new().expect("temp dir");
    let reserves = |v_token: Address| {
        vec![AaveReserveSeed {
            underlying: fixture_address(W3_GHO),
            a_token: fixture_address(W3_ATOKEN),
            v_token,
            a_token_revision: SEED_TOKEN_REVISION,
            v_token_revision: SEED_TOKEN_REVISION,
            gho_link: true,
            underlying_metadata: Some(Erc20SeedMetadata {
                name: "Gho Token",
                symbol: "GHO",
                decimals: 18,
            }),
        }]
    };
    let (recorder, cursor) = scripted_recorder(&mut driver);
    let (db_path, market_id) = seeded_db(
        dir.path(),
        "record.db",
        SeedContracts::new(pool_actor, fixture_address(W3_CONFIGURATOR)),
        &reserves(v_token_actor),
        cursor,
    );
    let provider = recorder.as_alloy_provider();
    let report = run_recorded_chunk(&db_path, market_id, provider);
    println!(
        "  {name}: {} events applied, {} chunks",
        report.total_events_applied, report.chunks_committed
    );

    let cassette = recorder.cassette(
        CHAIN_ID,
        provenance(
            name,
            "degenbot-scratchevm/wave3 (scripted aave actors, fixture EVM)",
        ),
    );
    let cassette_bytes = cassette.canonical_bytes().expect("canonical bytes");
    let (ledger, dump) = golden_pass(&cassette_bytes, |dir, file| {
        seeded_db(
            dir,
            file,
            SeedContracts::new(pool_actor, fixture_address(W3_CONFIGURATOR)),
            &reserves(v_token_actor),
            cursor,
        )
    });
    ScenarioArtifacts {
        name,
        cassette: cassette_bytes,
        ledger,
        dump,
    }
}

/// The scenario-2 recording pass: the two proxy actors' `Upgraded` frames,
/// the implementation actor's memo reads, the chunk loop, the goldens. The
/// implementation deploys FIRST (its resolved address names the `Upgraded`
/// event payloads — its own creation code needs no address), then the two
/// proxies, then one direct proxy call per tx (the two same-impl revision
/// probes with the second `Upgraded` between them).
fn generate_s2() -> ScenarioArtifacts {
    let name = "w3_aave_upgraded_boundary_revision_memo";
    let mut driver = ScratchDriver::new(CHAIN_ID, DEPLOY_BLOCK, TS_BASE);
    let impl_actor = driver
        .deploy_frame(
            Bytes::from(
                scripted_actor_creation_code(&[] as &[ActorBranch], impl_revision_word())
                    .expect("impl actor assembles"),
            ),
            FRAME_GAS,
        )
        .expect("impl actor deploys");
    assert_pin("s2.impl_actor", impl_actor);
    let (proxy1_creation, proxy2_creation, _impl_creation) = s2_actors(impl_actor);
    let proxy_1 = driver
        .deploy_frame(Bytes::from(proxy1_creation), FRAME_GAS)
        .expect("proxy-1 actor deploys");
    assert_pin("s2.proxy_1_actor", proxy_1);
    let proxy_2 = driver
        .deploy_frame(Bytes::from(proxy2_creation), FRAME_GAS)
        .expect("proxy-2 actor deploys");
    assert_pin("s2.proxy_2_actor", proxy_2);

    // tx N (block 1001): proxy 1 upgrades to the implementation — the FIRST
    // same-impl revision probe (the memo inserts at this block).
    driver.advance_to(1001).expect("head advances");
    driver
        .call_frame(proxy_1, Bytes::from(vec![0u8; 1]), FRAME_GAS)
        .expect("scenario-2 proxy-1 frame");
    // tx N+1 (block 1002): proxy 2 upgrades to the SAME implementation — the
    // SECOND same-impl revision probe sits AFTER the `Upgraded`; the memo's
    // block lane must make it a real recorded RPC at this block.
    driver.advance_to(1002).expect("head advances");
    driver
        .call_frame(proxy_2, Bytes::from(vec![0u8; 1]), FRAME_GAS)
        .expect("scenario-2 proxy-2 frame");

    // The recording run over the seeded harness DB (one chunk [1000..1002];
    // two assets whose vTokens are the proxies — no GHO row, the discount
    // path is inert here).
    let dir = TempDir::new().expect("temp dir");
    let reserves = |p1: Address, p2: Address| {
        vec![
            AaveReserveSeed {
                underlying: fixture_address(W3_S2_UNDERLYING_1),
                a_token: fixture_address(W3_S2_ATOKEN_1),
                v_token: p1,
                a_token_revision: SEED_TOKEN_REVISION,
                v_token_revision: SEED_TOKEN_REVISION,
                gho_link: false,
                underlying_metadata: None,
            },
            AaveReserveSeed {
                underlying: fixture_address(W3_S2_UNDERLYING_2),
                a_token: fixture_address(W3_S2_ATOKEN_2),
                v_token: p2,
                a_token_revision: SEED_TOKEN_REVISION,
                v_token_revision: SEED_TOKEN_REVISION,
                gho_link: false,
                underlying_metadata: None,
            },
        ]
    };
    let (recorder, cursor) = scripted_recorder(&mut driver);
    let (db_path, market_id) = seeded_db(
        dir.path(),
        "record.db",
        SeedContracts::new(
            fixture_address(W3_S2_POOL),
            fixture_address(W3_CONFIGURATOR),
        ),
        &reserves(proxy_1, proxy_2),
        cursor,
    );
    let provider = recorder.as_alloy_provider();
    let report = run_recorded_chunk(&db_path, market_id, provider);
    println!(
        "  {name}: {} events applied, {} chunks",
        report.total_events_applied, report.chunks_committed
    );

    let cassette = recorder.cassette(
        CHAIN_ID,
        provenance(
            name,
            "degenbot-scratchevm/wave3 (scripted aave actors, fixture EVM)",
        ),
    );
    let cassette_bytes = cassette.canonical_bytes().expect("canonical bytes");
    let (ledger, dump) = golden_pass(&cassette_bytes, |dir, file| {
        seeded_db(
            dir,
            file,
            SeedContracts::new(
                fixture_address(W3_S2_POOL),
                fixture_address(W3_CONFIGURATOR),
            ),
            &reserves(proxy_1, proxy_2),
            cursor,
        )
    });
    ScenarioArtifacts {
        name,
        cassette: cassette_bytes,
        ledger,
        dump,
    }
}

/// The scenario-3 recording pass (the revival fixture): tx N borrows
/// (first-seen user → the path-#2 `getDiscountPercent` RPC, recorded) and tx
/// N+1 accrues (the DB-cache read of the row tx N's apply created — the
/// overlay reuse on the mint side), then the chunk loop + goldens.
fn generate_s3() -> ScenarioArtifacts {
    let name = "w3_aave_discount_revival_fixture";
    let user: Address = W3_S3_USER.parse().expect("user literal");
    let gho: Address = W3_GHO.parse().expect("gho literal");
    let (pool_creation, vtoken_creation) = s3_actors(user, gho);

    let mut driver = ScratchDriver::new(CHAIN_ID, DEPLOY_BLOCK, TS_BASE);
    let pool_actor = driver
        .deploy_frame(Bytes::from(pool_creation), FRAME_GAS)
        .expect("pool actor deploys");
    assert_pin("s3.pool_actor", pool_actor);
    let v_token_actor = driver
        .deploy_frame(Bytes::from(vtoken_creation), FRAME_GAS)
        .expect("vToken actor deploys");
    assert_pin("s3.vtoken_actor", v_token_actor);
    let coordinator = driver
        .deploy_frame(
            Bytes::from(
                scripted_coordinator_creation_code(
                    &[(pool_actor, 1), (v_token_actor, 1)],
                    word(U256::ONE),
                )
                .expect("coordinator assembles"),
            ),
            FRAME_GAS,
        )
        .expect("coordinator deploys");
    assert_pin("s3.coordinator", coordinator);

    // tx N (block 1001): Borrow + Mint + Transfer (the paired GhoBorrow op —
    // the ops parser creates the user + GHO debt position; the pre-pass
    // issues the path-#2 `getDiscountPercent` RPC for the first-seen user).
    driver.advance_to(1001).expect("head advances");
    driver
        .call_frame(coordinator, Bytes::from(vec![0u8; 1]), FRAME_GAS)
        .expect("scenario-3 borrow frame");
    // tx N+1 (block 1002): the pure-interest accrual Mint (value ==
    // balanceIncrease, moved index) — the pre-pass reads the row tx N's
    // apply created (path #1, no RPC).
    driver.advance_to(1002).expect("head advances");
    driver
        .call_frame(v_token_actor, Bytes::from(vec![0u8; 2]), FRAME_GAS)
        .expect("scenario-3 accrual frame");

    // The recording run over the seeded harness DB (one chunk [1000..1002]).
    let dir = TempDir::new().expect("temp dir");
    let reserves = |v_token: Address| {
        vec![AaveReserveSeed {
            underlying: fixture_address(W3_GHO),
            a_token: fixture_address(W3_ATOKEN),
            v_token,
            a_token_revision: SEED_TOKEN_REVISION,
            v_token_revision: SEED_TOKEN_REVISION,
            gho_link: true,
            underlying_metadata: Some(Erc20SeedMetadata {
                name: "Gho Token",
                symbol: "GHO",
                decimals: 18,
            }),
        }]
    };
    let (recorder, cursor) = scripted_recorder(&mut driver);
    let (db_path, market_id) = seeded_db(
        dir.path(),
        "record.db",
        SeedContracts::new(pool_actor, fixture_address(W3_CONFIGURATOR)),
        &reserves(v_token_actor),
        cursor,
    );
    let provider = recorder.as_alloy_provider();
    let report = run_recorded_chunk(&db_path, market_id, provider);
    println!(
        "  {name}: {} events applied, {} chunks",
        report.total_events_applied, report.chunks_committed
    );

    let cassette = recorder.cassette(
        CHAIN_ID,
        provenance(
            name,
            "degenbot-scratchevm/wave3 DISCOUNT-REVIVAL FIXTURE (counterfactual: the fixture \
             chain's GHO vToken `DEBT_TOKEN_REVISION()` = 1 sits below the deprecation \
             revision 4, so the discount pre-pass's path-#2 RPC shape is recorded end-to-end \
             and the QR7QVT option-(a) fact-run shape stays executable if the discount path \
             ever revives; NOT live behavior on the current chain)",
        ),
    );
    let cassette_bytes = cassette.canonical_bytes().expect("canonical bytes");
    let (ledger, dump) = golden_pass(&cassette_bytes, |dir, file| {
        seeded_db(
            dir,
            file,
            SeedContracts::new(pool_actor, fixture_address(W3_CONFIGURATOR)),
            &reserves(v_token_actor),
            cursor,
        )
    });
    ScenarioArtifacts {
        name,
        cassette: cassette_bytes,
        ledger,
        dump,
    }
}

/// The scenario-4 recording pass (the zero-oracle encoding decision on the
/// e-mode column): one configurator tx emits both `EModeCategoryAdded` logs,
/// then the chunk loop + goldens. The dispatch is sync, so no reserve-fact
/// acquisition reads the chain — the recorded surface is the log passes, the
/// evidence headers, and the forward driver's own chain facts.
fn generate_s4() -> ScenarioArtifacts {
    let name = "w3_aave_emode_zero_oracle_source";
    let mut driver = ScratchDriver::new(CHAIN_ID, DEPLOY_BLOCK, TS_BASE);
    let configurator = driver
        .deploy_frame(Bytes::from(s4_configurator_creation_code()), FRAME_GAS)
        .expect("configurator actor deploys");
    assert_pin("s4.configurator", configurator);
    driver.advance_to(1001).expect("head advances");
    driver
        .call_frame(configurator, Bytes::from(vec![0u8; 1]), FRAME_GAS)
        .expect("scenario-4 configurator frame");

    let dir = TempDir::new().expect("temp dir");
    let (recorder, cursor) = scripted_recorder(&mut driver);
    let (db_path, market_id) = seeded_db(
        dir.path(),
        "record.db",
        SeedContracts::new(fixture_address(W3_S4_POOL), configurator),
        &[],
        cursor,
    );
    let provider = recorder.as_alloy_provider();
    let report = run_recorded_chunk(&db_path, market_id, provider);
    println!(
        "  {name}: {} events applied, {} chunks",
        report.total_events_applied, report.chunks_committed
    );

    let cassette = recorder.cassette(
        CHAIN_ID,
        provenance(
            name,
            "degenbot-scratchevm/wave3 (scripted aave actors, fixture EVM)",
        ),
    );
    let cassette_bytes = cassette.canonical_bytes().expect("canonical bytes");
    let (ledger, dump) = golden_pass(&cassette_bytes, |dir, file| {
        seeded_db(
            dir,
            file,
            SeedContracts::new(fixture_address(W3_S4_POOL), configurator),
            &[],
            cursor,
        )
    });
    ScenarioArtifacts {
        name,
        cassette: cassette_bytes,
        ledger,
        dump,
    }
}

/// The scenario-5 recording pass (the reserve arm's price-source resolution):
/// five actors deploy — the EIP-1967 implementation responder, the two
/// underlyings whose metadata bursts state each reserve's identity, the oracle
/// (one contract, two per-reserve answers), and the configurator — the two
/// reserves' proxies have their implementation slots stated in the published
/// state, ONE configurator frame emits the cold-boot `AssetSourceUpdated` plus
/// both `ReserveInitialized` logs, then the chunk loop + goldens.
///
/// The expected final `aave_v3_assets.price_source` values are stated here
/// because they ARE the scenario:
///
/// - reserve A: the EIP-55 checksum of `W3_S5_SOURCE` (the oracle's non-zero
///   answer).
/// - reserve B: the ZERO-ADDRESS checksum, never NULL — the oracle answered
///   zero, and that answer is a value. Its earlier `AssetSourceUpdated` stated
///   `W3_S5_EARLY_SOURCE`; the later resolution's stated value replaces it, and
///   the statement ledger keeps both, so the positioned effect is corpus
///   evidence rather than a silent drop.
fn generate_s5() -> ScenarioArtifacts {
    let name = "w3_aave_price_source_resolution";
    let mut driver = ScratchDriver::new(CHAIN_ID, DEPLOY_BLOCK, TS_BASE);
    let implementation = driver
        .deploy_frame(
            Bytes::from(
                scripted_actor_creation_code(&[] as &[ActorBranch], word(U256::ONE))
                    .expect("scenario-5 implementation responder assembles"),
            ),
            FRAME_GAS,
        )
        .expect("implementation responder deploys");
    assert_pin("s5.impl_actor", implementation);
    let metadata_word = scripted_actor_creation_code(&[] as &[ActorBranch], word(U256::ZERO))
        .expect("scenario-5 metadata responder assembles");
    let underlying_a = driver
        .deploy_frame(Bytes::from(metadata_word.clone()), FRAME_GAS)
        .expect("underlying A deploys");
    assert_pin("s5.underlying_a", underlying_a);
    let underlying_b = driver
        .deploy_frame(Bytes::from(metadata_word), FRAME_GAS)
        .expect("underlying B deploys");
    assert_pin("s5.underlying_b", underlying_b);
    let oracle = driver
        .deploy_frame(
            Bytes::from(s5_oracle_creation_code(underlying_a, underlying_b)),
            FRAME_GAS,
        )
        .expect("oracle actor deploys");
    assert_pin("s5.oracle", oracle);
    let a_token_a = fixture_address(W3_S5_ATOKEN_A);
    let v_token_a = fixture_address(W3_S5_VTOKEN_A);
    let a_token_b = fixture_address(W3_S5_ATOKEN_B);
    let v_token_b = fixture_address(W3_S5_VTOKEN_B);
    let configurator = driver
        .deploy_frame(
            Bytes::from(s5_configurator_creation_code(
                underlying_a,
                underlying_b,
                a_token_a,
                v_token_a,
                a_token_b,
                v_token_b,
            )),
            FRAME_GAS,
        )
        .expect("configurator actor deploys");
    assert_pin("s5.configurator", configurator);

    // The proxies' logic address, where the reserve-fact acquisition reads it:
    // state the window found, stated as state rather than played as a frame.
    let implementation_word = U256::from_be_bytes(addr_word(&implementation));
    for proxy in [a_token_a, v_token_a, a_token_b, v_token_b] {
        driver.seed_slots(proxy, &[(eip_1967_slot(), implementation_word)]);
    }

    // Block 1001, two transactions: the oracle's signal frame states the
    // cold-boot `AssetSourceUpdated` for reserve B, then the configurator's
    // frame initializes both reserves. The source update is therefore EARLIER
    // in the chunk than the initialization that resolves the same column.
    driver.advance_to(1001).expect("head advances");
    let mut signal_calldata = vec![0u8; 4];
    signal_calldata.extend_from_slice(&W3_S5_ORACLE_SIGNAL);
    driver
        .call_frame(oracle, Bytes::from(signal_calldata), FRAME_GAS)
        .expect("scenario-5 oracle signal frame");
    driver
        .call_frame(configurator, Bytes::from(vec![0u8; 1]), FRAME_GAS)
        .expect("scenario-5 configurator frame");

    let dir = TempDir::new().expect("temp dir");
    let contracts =
        SeedContracts::new(fixture_address(W3_S5_POOL), configurator).with_oracle(oracle);
    let (recorder, cursor) = scripted_recorder(&mut driver);
    let (db_path, market_id) = seeded_db(dir.path(), "record.db", contracts, &[], cursor);
    let provider = recorder.as_alloy_provider();
    let report = run_recorded_chunk(&db_path, market_id, provider);
    println!(
        "  {name}: {} events applied, {} chunks",
        report.total_events_applied, report.chunks_committed
    );

    let cassette = recorder.cassette(
        CHAIN_ID,
        provenance(
            name,
            "degenbot-scratchevm/wave3 (scripted aave actors, fixture EVM)",
        ),
    );
    let cassette_bytes = cassette.canonical_bytes().expect("canonical bytes");
    let (ledger, dump) = golden_pass(&cassette_bytes, |dir, file| {
        seeded_db(dir, file, contracts, &[], cursor)
    });
    ScenarioArtifacts {
        name,
        cassette: cassette_bytes,
        ledger,
        dump,
    }
}

fn generate_all() -> Vec<ScenarioArtifacts> {
    vec![
        generate_s1(),
        generate_s2(),
        generate_s3(),
        generate_s4(),
        generate_s5(),
    ]
}

fn main() -> std::process::ExitCode {
    let args: Vec<String> = std::env::args().skip(1).collect();
    let check = args.iter().any(|arg| arg == "--check");
    // The corpus home is resolved ONCE — and before the generation, so a bad anchor
    // fails before two full passes of recorded chunks rather than after them.
    let home = match paths::fixtures_home_from_args(&args) {
        Ok(home) => home,
        Err(err) => {
            eprintln!("ARGUMENT ERROR: {err}");
            return std::process::ExitCode::FAILURE;
        }
    };

    println!("aave adversarial capture generator ");

    println!("pass 1 ...");
    let pass1 = generate_all();
    println!("pass 2 (determinism gate) ...");
    let pass2 = generate_all();
    for (a, b) in pass1.iter().zip(&pass2) {
        assert_eq!(a.name, b.name);
        if a.cassette != b.cassette {
            let pos = a
                .cassette
                .iter()
                .zip(b.cassette.iter())
                .position(|(x, y)| x != y)
                .unwrap_or(a.cassette.len());
            panic!(
                "{}: cassette not byte-identical across passes (first diff at byte {pos}) — a \
                 nondeterministic generator is a defect (ADR-068 D3)",
                a.name
            );
        }
        assert_eq!(
            a.ledger, b.ledger,
            "{}: statement ledger not byte-identical",
            a.name
        );
        assert_eq!(a.dump, b.dump, "{}: db dump not byte-identical", a.name);
    }
    println!("determinism: two passes byte-identical across all scenarios");

    for artifacts in &pass1 {
        println!(
            "  {}\n    cassette {} ({} bytes)\n    ledger   {} ({} bytes)\n    dump     {} ({} bytes)",
            artifacts.name,
            content_hash(&artifacts.cassette),
            artifacts.cassette.len(),
            content_hash(artifacts.ledger.as_bytes()),
            artifacts.ledger.len(),
            content_hash(artifacts.dump.as_bytes()),
            artifacts.dump.len(),
        );
    }

    let cassette_home = home.join("cassettes/aave_adversarial");
    let golden_home = home.join("sql_goldens/aave_adversarial");

    if check {
        let mut drifted = 0usize;
        for artifacts in &pass1 {
            let cassette_check = [(
                cassette_home.join(format!("{}.json", artifacts.name)),
                artifacts.cassette.as_slice(),
            )];
            drifted += paths::report_cassette_drift(&cassette_check);
            let checks = [
                (
                    golden_home.join(format!("{}.statement-ledger.json", artifacts.name)),
                    artifacts.ledger.as_bytes(),
                ),
                (
                    golden_home.join(format!("{}.db-dump.json", artifacts.name)),
                    artifacts.dump.as_bytes(),
                ),
            ];
            drifted += paths::report_drift(&checks);
        }
        if drifted == 0 {
            println!("--check: all committed adversarial artifacts byte-identical to regeneration");
            std::process::ExitCode::SUCCESS
        } else {
            eprintln!("--check: {drifted} artifact(s) drifted");
            std::process::ExitCode::FAILURE
        }
    } else {
        std::fs::create_dir_all(&cassette_home).expect("create cassette home");
        std::fs::create_dir_all(&golden_home).expect("create golden home");
        for artifacts in &pass1 {
            write_artifact(
                cassette_home.join(format!("{}.json", artifacts.name)),
                &artifacts.cassette,
            )
            .expect("write cassette");
            std::fs::write(
                golden_home.join(format!("{}.statement-ledger.json", artifacts.name)),
                &artifacts.ledger,
            )
            .expect("write ledger golden");
            std::fs::write(
                golden_home.join(format!("{}.db-dump.json", artifacts.name)),
                &artifacts.dump,
            )
            .expect("write dump golden");
        }
        println!(
            "wrote {} scenario(s) under {} + {}",
            pass1.len(),
            cassette_home.display(),
            golden_home.display()
        );
        std::process::ExitCode::SUCCESS
    }
}
