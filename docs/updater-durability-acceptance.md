# Updater durability acceptance evidence map

**Status: accepted — milestones one and two complete; epic `S5PQFM` closed after independent PM verification.** This document maps
every requirement of the updater durability plan's acceptance section (plan source:
`.scratch/updater-durability-plan.md`, section 11.1) to the executable evidence that proves it, at
the tree of commit `189458877`: the M1.8n rehearsals, the M1.8o reset-clear, the M1.8p console-exit
dispositions, and the M1.8q read-only status surface. Every section-11.1 requirement has an
implementation and named evidence — U3, the Aave reset's declared clear, closed in M1.8o
([evidence](#u3--closed-in-m18o-the-aave-reset-writes-its-declared-clear)); U2, the console exit
dispositions, closed in M1.8p
([evidence](#u2--closed-in-m18p-console-exit-dispositions)); and U1, the read-only `database status`
surface, closed in M1.8q
([evidence](#u1--closed-in-m18q-database-status-reports-the-run-registry-and-cursor-state)).

M1.8n re-audited this map against behavior rather than prose: every backticked test name below
resolves to a real `fn` in the tree, the three closures were re-run end to end (the reset ->
next-acquisition pair, every status/exit class, and the no-RPC/no-maintenance-hold proofs), the
migration/compact/participant/reset rehearsals were re-measured, and the whole gate ladder ran green
(ledger below). ADR-111, ADR-112, the ADR index, `docs/capabilities.md`, and the operator pages now
state **M1 and M2 accepted**. Milestone two — continuous Aave sync — is built and evidenced below:
the `aave sync` console arm over the reusable `ContinuousSyncRunner`, the typed startup
classification and its private `StartingWriter::catch_up` transition, the continuous
recovery-evidence schema, the Aave current-state strategy activation, and the on-demand concurrent
acceptance soak.

Reproduce every row with the recipe it names; the gate ledger at the end records this audit's own
run.

## Unified pool-sync contract (implemented)

The coordinator is the sole pool engine: `pool update` runs `UntilTarget` and
continuous follow uses the same coordinator step/`Forever` policy. The legacy
forward follower, exchange-marker liquidity authority, branch/follow fences, and
cold-boot command split are retired; shared Aave continuous machinery and shared
fetch/decode/apply/prune/transaction primitives remain. Per-pool cursors,
receipts, and the durable scan frontier are the only progress/completeness
sources.

## How to run the evidence

```bash
just test                                     # default gate: Rust lint, nextest workspace, pytest, consumer probes
just test-rust                                # cargo workspace suite + compile-fail doc-tests + release leg
just test-rust-nextest -p degenbot-db         # the registry, fence, cursor, chunk rehearsals
just test-rust-nextest -p degenbot-aave       # the forward driver, reset, cassette replays
just test-rust-nextest -p degenbot-pool-updater
just test-rust-nextest -p degenbot-cli-core   # console arms, exit codes, guarded clear
just check-rust-binding-no-default
just test-rust-binding-no-default             # the no-domain shape EXECUTED, not merely compiled
just pre-push                                 # whole-tree lint contract + affected-package tests
```

Rust test paths below are relative to `rust/crates/`; Python paths are repository-relative.

## Clause map

| Section 11.1 requirement | Evidence | Where |
|---|---|---|
| Backfill writes zero journal/checkpoint/global-anchor evidence | The recovery-evidence relations do not exist in the head: `the_fresh_head_carries_the_cursor_state_and_no_projection_persistence`, `upgrading_a_genuine_v8_file_replays_every_step_and_admits_its_first_run` (tables equal the fresh head), and the migration registry's v11 step drops them. A write is not merely untested: `BackfillWriter` has no `journal()`/`checkpoint()` door, which the compile-fail doctests below pin. | `foundation/degenbot-db/tests/schema_v10.rs`, `foundation/degenbot-db/src/migrations.rs`, `foundation/degenbot-db/src/sync/backfill.rs` |
| One-hash detect-and-reset contract is explicit in operator docs | The terminal resume anchor as the detector, and "a market whose progress cannot be proved becomes Unknown, which requires an explicit reset", are stated in the migration contract; the stop-participants procedure and the ModeMismatch/reset choice are stated with it. | `docs/architecture/updater-durability-migration.md` ("Contract summary", "Preconditions", steps 1-3) |
| Backfill target rules: Aave ColdBoot bootstrap; pool cold start belongs to the coordinator | Aave `a_two_chunk_cold_boot_run_commits_only_the_range_end_triple_and_its_mirror`, `a_fresh_activation_is_a_cold_boot_the_live_run_advances`, `a_cold_boot_scope_begins_at_block_one`; pool `forever_repairs_genesis_frontier_with_null_discovery_claim_by_rescanning_genesis` and `a_ceiling_is_reached_per_pool_without_an_exchange_wide_pin` (the coordinator owns pool cold start; the legacy forward engine is retired) | `integrations/degenbot-aave/src/updater/run/backfill/tests.rs`, `foundation/degenbot-pool-updater/tests/coordinator_run_contract.rs` |
| ... Forward per-market Aave coverage and coordinator per-pool target coverage | `a_forward_cursor_resumes_at_the_stored_terminal`, `an_already_advanced_target_acquires_no_chunk_evidence`, `an_all_covered_run_is_a_clean_no_op_that_reads_nothing`; pool `target_reachability_is_distinguished_from_coverage`, `a_ceiling_is_reached_per_pool_without_an_exchange_wide_pin`, `a_committed_batch_states_the_same_pin_in_family_rows_and_cursor` | aave `run/backfill/tests.rs`; `foundation/degenbot-pool-updater/tests/{coordinator_run_contract,coordinator_sync}.rs` |
| ... no-op / forward / below-target handling / ceiling refusal | Aave `an_already_advanced_target_acquires_no_chunk_evidence`, `a_target_above_the_fresh_ceiling_is_refused`, `a_numeric_target_is_exact_and_stays_exact_below_the_ceiling`, `a_target_above_the_fresh_ceiling_is_refused_and_moves_nothing`, `a_repeated_above_ceiling_request_proceeds_once_finality_admits_it`; pool `an_empty_factory_with_explicit_ceiling_completes`, `a_provisional_target_hash_reaches_completeness_at_its_height`, `a_ceiling_is_reached_per_pool_without_an_exchange_wide_pin`; target parsing `the_default_target_never_falls_back_when_finalized_is_unavailable` | aave `run/backfill/tests.rs`; `foundation/degenbot-pool-updater/tests/coordinator_run_contract.rs`; `foundation/degenbot-rpc/src/block_target.rs` |
| ... Aave Unknown reset | `an_unknown_origin_requires_a_reset`, `a_noncanonical_stored_cursor_requires_a_reset`, `a_reset_leaves_a_usable_cold_boot_triple`; pool `a_pool_reset_retires_the_coverage_claim`, `pool_reset_purges_one_exchange_and_re_seeds_its_cold_boot_substrate` | aave `run/backfill/tests.rs`; `foundation/degenbot-db/tests/discovery_coverage.rs`; `shells/degenbot-cli-core/tests/pool_arms.rs` |
| ... Continuous ModeMismatch | `a_continuous_origin_is_a_mode_mismatch_that_never_resets`; `a_backfill_run_refuses_the_continuous_lifecycle` | aave `run/backfill/tests.rs`; `foundation/degenbot-db/tests/sync_registry.rs` |
| ... finalized-tag unavailability | `a_finalized_tag_the_node_cannot_answer_is_typed_unsupported`, `a_null_finalized_observation_is_a_failed_observation`; `finalized_support_failures_are_typed_unsupported`, `the_default_target_never_falls_back_when_finalized_is_unavailable`; pool target resolution `an_explicit_latest_target_is_refused_when_finalized_is_unsupported`, `an_explicit_latest_target_is_refused_when_the_finalized_observation_fails` | aave `run/backfill/tests.rs`; `foundation/degenbot-rpc/src/block_target.rs`; `shells/degenbot-cli-core/tests/block_offset_resolution.rs` |
| ... migrated anchors, startup anchor mismatch, mid-run parent-hash mismatch | `a_forward_cursor_resumes_at_the_stored_terminal` (startup resumes only from the stored terminal hash), `a_chunk_that_does_not_build_on_the_stored_hash_is_refused`, `a_height_gap_with_the_matching_parent_hash_is_refused`, `a_zero_stored_forward_hash_is_malformed`; linked-range-end classification in `a_linked_range_end_keeps_the_range_end_past_the_markets_last_event` | aave `run/backfill/tests.rs`; `foundation/degenbot-db/src/sync/backfill/tests.rs`; `foundation/degenbot-db/src/sync/cursor_migration/tests.rs` |
| ... every migration branch: linked range-end, event-position rewind+reprocess, ambiguous/cross-branch Unknown | `a_linked_range_end_keeps_the_range_end_past_the_markets_last_event`, `a_range_end_at_the_event_position_is_forward`, `an_unprovable_range_end_rewinds_to_the_exact_event_position`, `an_ambiguous_range_end_anchor_rewinds_to_the_exact_event_position`, `a_range_end_anchored_on_another_chain_rewinds_to_the_exact_event_position`, `a_cross_branch_parent_link_is_unknown`, `a_missing_exact_anchor_is_unknown`, `a_contradicting_exact_anchor_is_unknown`, `a_numeric_claim_without_an_exact_cursor_is_unknown`, `malformed_identities_are_unknown` | `foundation/degenbot-db/src/sync/cursor_migration/tests.rs` |
| Asset stamps never exceed the new cursor | `asset_stamps_at_or_below_the_new_cursor_are_forward`, `an_asset_stamp_above_the_new_cursor_is_unknown` (the over-stamp is refused as Unknown, never carried forward), `an_empty_market_cold_boots_without_normalizing_its_asset_stamps` | `foundation/degenbot-db/src/sync/cursor_migration/tests.rs` |
| Aave Forward/Unknown cursor without an anchor refuses; ColdBoot proceeds; pool coordinator resumes from per-pool cursors | `a_forward_claim_without_its_terminal_hash_is_refused`, `a_chunk_that_does_not_advance_is_refused`, `a_forward_cursor_resumes_at_the_stored_terminal`; pool `crash_after_snapshot_commit_resumes_from_cursors`, `live_cursor_without_durable_claim_scans_genesis_for_v2_v3_and_v4` | `foundation/degenbot-db/src/sync/backfill/tests.rs`; aave `run/backfill/tests.rs`; `foundation/degenbot-pool-updater/tests/coordinator_sync.rs` |
| New BackfillChunkTx reproduces captured old-pipeline delta streams and natural-key digests; cross-chunking comparisons stay green | `the_update_cassette_matches_its_committed_oracle_through_the_forward_driver`, `the_config_cassette_...`, `the_first_mint_cassette_...`, `the_synthetic_two_refresh_fixture_...` (raw one-chunk stream vs the committed delta-stream golden, then natural-key digests), `every_named_fixture_has_a_committed_natural_key_oracle`, plus the several-granularity and reopened arms in the same file; committed oracles under `tests/fixtures/aave_projection/*.natural-key.json`; mutation probes `a_forward_arm_delta_mutation_is_detected_at_its_source_position`, `a_forward_arm_relational_mutation_moves_its_natural_digest` | `integrations/degenbot-aave/tests/aave_projection_equivalence.rs`; `tests/fixtures/aave_projection/` |
| Every production read uses the typed DB interface; raw doors absent by API deletion | The doors are gone from the crate's public surface, and the escape shapes are compile-fail: `connection(writer)`, `connection(handle)`, `lock(handle)`, `execute(handle)`, `raw(held)`, `raw(writer)`, `transaction(handle)`, `mint()`/`roll()`/`escape()` on every transaction typestate. No absence-only test exists, by ADR-087. | `foundation/degenbot-db/src/{sync/backfill,sync/pool_backfill,aave_updater,pool_updater,aave_diagnostics,aave_lifecycle,held_read,metadata,read_session}.rs`, `src/read_session/aave.rs` |
| Exchange configuration is exactly two doors: file-backed production through `ExchangeConfigWriter` (atomic `activate` / `deactivate_named`, independent `upsert_exchange` / `upsert_pool_manager`), fixtures through `FixtureDb`'s `sql-ledger`/test primitives; a refused activation rolls every effect back and an already-active activation writes nothing (manager repair stays explicit) | `an_activation_registers_the_row_and_its_manager_together`, `a_refused_activation_writes_no_manager_row`, `an_already_active_activation_repairs_no_manager`, `a_named_deactivation_reports_what_it_found`, `the_activation_machine_decides_every_stored_shape`, `the_capability_and_exclusive_maintenance_exclude_each_other`; the Python face: `test_an_activation_registers_the_exchange_and_its_manager_together`, `test_a_re_stated_activation_is_a_no_op_that_repairs_no_manager`, `test_a_refused_activation_rolls_back_the_manager_registration`, `test_a_refused_manager_registration_rolls_back_the_exchange_creation`, `test_deactivate_named_reports_what_it_found`; every fixture lane seeds through `FixtureDb` | `foundation/degenbot-db/src/{exchange_config,fixture}.rs`; `tests/database/test_discovery_seam.py`; `foundation/degenbot-db/tests/fixtures/generate_*.py` |
| Named compile-fail doctests: forged policy markers, Observe used as Current, FinalizedAt forgery, reader writes, backfill/catch-up recovery calls, following-phase catch_up, unfenced/stale-writer commits, maintenance/clear without its guard | 54 `compile_fail` snippets, executed by `just test-rust`'s doc-test leg. Named proofs: `forged()` (FinalizedAt forgery), `admitted_status(session: &ReadSession<'_, Observe>)` and `admitted_proof(...)` (Observe used as Current), `connection`/`commit`/`raw` on readers, `journal()`/`checkpoint()`/`apply_alone()` (backfill recovery calls), `compact_without_the_hold`/`cutover_without_the_hold`/`heal_without_the_hold`/`upgrade_without_the_hold`/`clear_without_the_maintenance_hold` (maintenance and clear without the guard), `connection(writer)`/`mint()` (unfenced or unminted commits). | `foundation/degenbot-db/src/**`; gate `just test-rust` |
| Following-phase `catch_up` | **Type-level, not asserted by absence (ADR-087):** `catch_up` is a private conversion on the startup-only `StartingWriter` — `StartingWriter::catch_up(self, StartupObservation) -> CatchUpWriter`, reached only from the startup classification's catching-up arms (`CursorOrigin::ColdBoot` and a forward cursor below its target, both answering `StartupOutcome::CatchUp`) — and the following phase is `ContinuousWriter`, minted only by the committed baseline and carrying no `catch_up` door at all. A following run therefore cannot re-enter catch-up, and nothing asserts the absent method: no doctest, grep, or gate keeps a retired name gone. | `foundation/degenbot-db/src/sync/continuous/writer/startup.rs` (`StartingWriter::catch_up`, `StartupOutcome::CatchUp`, `CatchUpWriter`); `foundation/degenbot-db/src/sync/continuous/writer/chunk.rs` (`ContinuousWriter`) |
| Runtime read tests: typed evidence, CursorAdvanced between peek/prove, noncanonical evidence, ObservationStale for evidence older than 30 s | `finality_evidence_binds_the_peek_the_observation_and_the_canonical_hash`, `a_cursor_advanced_between_the_peek_and_the_proof_refuses`, `a_same_height_noncanonical_cursor_hash_refuses`, `evidence_older_than_the_thirty_second_bound_refuses_with_the_observed_status`, `provider_facts_mint_a_fresh_observation_and_refuse_unusable_ones`, `no_provider_call_runs_inside_a_read_transaction`, `the_stored_origin_refusal_wins_over_missing_or_malformed_terminal_evidence` | `foundation/degenbot-db/src/read_session/tests/finalized.rs` |
| A Failed run blocks automatic restart until its declared clear, for every InterventionRequired outcome | `an_intervention_required_record_blocks_acquisition_until_its_pinned_clear`, `an_acknowledgement_is_invalidated_by_the_next_record_write`, `every_stop_reason_round_trips_with_its_disposition`, and the typed table `StopReason::disposition()` | `foundation/degenbot-db/tests/sync_registry.rs`; `foundation/degenbot-db/src/sync/lifecycle.rs` |
| Clean 0 / retryable 75 / OperatorActionRequired 64 / InterventionRequired 69 exits, exposed by `database status` | **Exit codes covered in M1.8p** — every disposition, acquisition refusal, and run stop reaches its code through the one table ([U2](#u2--closed-in-m18p-console-exit-dispositions)). The `database status` half is [U1](#u1--closed-in-m18q-database-status-reports-the-run-registry-and-cursor-state): the snapshot folds its most severe outstanding disposition into that same table (M1.8q). | `foundation/degenbot-db/src/sync/lifecycle.rs`; `shells/degenbot-cli-core/src/error.rs` |
| StaleWriter makes no terminal write; the successor row carries predecessor evidence | `a_superseded_writer_is_refused_and_writes_nothing`, `status_and_stop_compare_the_run_identity_and_advance_the_version` | `foundation/degenbot-db/tests/sync_registry.rs` |
| ResetRequired does not auto-restart; **Aave reset performs its clear**; ContinuousResetRequired stays retryable after finality advances | `an_unknown_origin_requires_a_reset` (refusal, no chunk), `a_reset_leaves_a_usable_cold_boot_triple`, `a_reset_acknowledges_the_run_record_it_clears_and_admits_the_next_acquisition`, `a_reset_never_acknowledges_a_record_that_declares_another_clear`, `reset_reports_read_back_facts_and_seeds_the_cold_boot_substrate` (no record, no fabricated acknowledgement), and `ContinuousResetRequired`'s disposition is Retryable. [U3](#u3--closed-in-m18o-the-aave-reset-writes-its-declared-clear) records the fixed clear. | aave `run/backfill/tests.rs`, `tests/aave_market_reset_module.rs`; `foundation/degenbot-db/src/aave_lifecycle.rs`, `src/sync/{lifecycle,registry}.rs` |
| Same-scope writers refuse overlap; disjoint projections commit concurrently | `a_scope_another_process_holds_is_refused_by_projection_and_path`, `disjoint_scopes_are_held_concurrently_across_processes`, `a_blocked_multi_scope_acquisition_holds_nothing`, `scopes_are_acquired_in_sorted_order_once_each`; `a_held_scope_fence_refuses_a_second_writer_and_admits_it_when_released`; pool `second_writer_is_refused_before_any_rpc_or_projection_write`, `multi_exchange_run_acquires_sorted_guards_one_run_identity_and_refuses_a_peer` | `foundation/degenbot-db/tests/sync_fences.rs`; `foundation/degenbot-pool-updater/tests/coordinator_run_contract.rs` |
| RunOwned/Diagnostic ack through clear-updater: writes `clear_ack`, permits post-clear acquisition, invalidates on every later write, preserves old-epoch StaleWriter refusal | `clear_updater_acknowledges_an_intact_fence_record`, `an_acknowledgement_is_invalidated_by_the_next_record_write`, `an_acknowledgement_pinned_to_a_stale_version_is_refused`, `a_superseded_writer_is_refused_and_writes_nothing`, `clear_updater_acknowledges_a_diagnostic_record` | `shells/degenbot-cli-core/tests/database_arms.rs`; `foundation/degenbot-db/tests/sync_registry.rs` |
| Ack then a new preview failure refuses ClearRequired again; aave reset writes a matching ColdBoot ack and permits the next acquisition | The re-block half: `an_intervention_required_record_blocks_acquisition_until_its_pinned_clear` (the pinned ack is version-bound, so a later write re-blocks), `an_acknowledgement_is_invalidated_by_the_next_record_write`. The reset half: `reset_acknowledges_the_record_that_declares_it_in_the_purge_transaction` (the acknowledgement commits with the cold-boot rewind), `reset_writes_no_acknowledgement_for_a_record_declaring_another_clear`, `reset_writes_no_acknowledgement_for_a_record_that_owes_no_clear`, `reset_reports_a_market_with_no_record_and_writes_no_acknowledgement`, `a_record_that_moved_under_the_reset_rolls_the_purge_back`, `reset_refuses_a_record_from_another_database_and_rolls_the_purge_back`, and the CLI arm `reset_acknowledges_a_reset_required_record_and_prints_the_cleared_version`; `clear_updater` still refuses such a record (`clear_updater_refuses_an_aave_reset_record`). | `foundation/degenbot-db/src/aave_lifecycle.rs`, `tests/sync_registry.rs`; `shells/degenbot-cli-core/tests/{database_arms,aave_arms}.rs`; aave `tests/aave_market_reset_module.rs` |
| RunOwned -> Diagnostic -> successor preserves RunId and Diagnostic origin | `a_diagnostic_record_carries_the_predecessor_and_no_epoch`, `a_preview_refusal_records_a_run_less_diagnostic`, `a_diagnostic_never_replaces_an_active_run` | `foundation/degenbot-db/tests/sync_registry.rs`; aave `run/backfill/tests.rs` |
| All-eligible multi-scope preview takes zero PreviewGuards and cannot return MarketHeld/RecordChanged from the preview phase | `a_preview_guard_excludes_a_writer_and_takes_the_sorted_scopes`, `a_blocked_multi_scope_acquisition_holds_nothing`; the preview phase is a read session plus `PreviewGuard` only after the all-eligible check (`a_preview_guard_from_another_database_is_refused`) | `foundation/degenbot-db/tests/sync_fences.rs`, `tests/sync_registry.rs` |
| Multi-scope preview busy/revalidation failure leaves no partial diagnostic writes; revalidation failure returns RecordChanged (75) | `a_diagnostic_batch_writes_all_scopes_or_none`, `a_diagnostic_batch_refuses_a_batch_holding_one_active_scope`, `a_stale_predecessor_version_writes_no_diagnostic`; `a_changed_record_is_the_one_retryable_refusal` (75) | `foundation/degenbot-db/tests/sync_registry.rs`; `shells/degenbot-cli-core/src/error.rs` |
| Multi-process: metadata-only bot writes, tracked held reads, writer-fence death detection, probe/acquire, probe/probe, probe/preview, 250 ms bounded retry | `a_metadata_write_lands_beside_a_frozen_held_read`, `a_metadata_write_never_advances_another_process_s_frozen_cut`, `held_read_transaction_freezes_view_across_concurrent_writer_commits`, `a_sigkilled_holder_releases_its_flock_and_keeps_the_file`, `a_live_writer_in_another_process_admits_require_current`, `a_short_hold_is_waited_out_within_the_bounded_retry`, `a_hold_past_the_bound_is_refused_as_market_held`, `a_preview_guard_excludes_a_writer_and_takes_the_sorted_scopes` | `foundation/degenbot-db/tests/{metadata_writer,sync_fences,wal_snapshot_isolation}.rs`, `src/read_session/tests/multiprocess.rs`, `src/held_read/tests.rs` |
| Held-file deletion FenceCompromised; missing-file Compromised health; guarded clear after process stop; old-epoch StaleWriter refusal after clear (with post-clear heartbeat) | `a_missing_active_fence_is_detected_not_silently_recreated`, `health_is_derived_from_the_fence_heartbeat_and_lag`, `clear_updater_recreates_a_missing_fence_after_the_failure_is_acknowledged`, `a_fence_replacement_during_the_apply_rolls_back_every_write`, `a_superseded_writer_is_refused_and_writes_nothing` | `foundation/degenbot-db/tests/{sync_fences,sync_registry}.rs`, `src/sync/backfill/tests.rs`, `shells/degenbot-cli-core/tests/database_arms.rs` |
| Clear recreates missing locks, re-records foreign inode identity, acknowledges intact-fence failures as separate cases | `clear_updater_recreates_a_missing_fence_after_the_failure_is_acknowledged`, `clear_updater_records_a_foreign_inode_without_replacing_the_file`, `clear_updater_acknowledges_an_intact_fence_record` | `shells/degenbot-cli-core/tests/database_arms.rs` |
| Coordinator per-pool commit CAS: canonical verification or a coverage/cursor refusal rolls family rows, receipts, coverage, and the frontier back together; recovery converges to the reference state | `a_head_hash_read_error_leaves_receipt_cursor_and_family_rows_untouched`, `a_head_only_hash_mismatch_leaves_receipt_cursor_and_family_rows_untouched`, `canonical_hash_error_writes_no_delta_receipt_or_coverage`, `coverage_refusal_rolls_back_family_rows_and_receipts`, `a_refused_v4_delta_rolls_back_its_receipt_and_coverage`, `a_refused_frontier_update_rolls_back_family_receipt_and_coverage`; `a_refused_family_write_rolls_the_batch_back_with_no_cursor_move`, `a_refused_family_apply_rolls_back_the_frontier_with_the_chunk`; `an_interruption_at_the_commit_seam_recovers_to_the_reference_state` | `foundation/degenbot-pool-updater/tests/{coordinator_v4_atomic,coordinator_sync,fault_campaign}.rs`, `foundation/degenbot-pool-updater/src/{coordinator,coordinator_run}.rs` |
| Aave backfill conflict is ResetRequired only for a noncanonical stored parent; continuous conflict recovers only for a noncanonical cursor and never rewinds a canonical foreign cursor | `a_noncanonical_stored_cursor_requires_a_reset`, `a_forward_cursor_resumes_at_the_stored_terminal`, `a_continuous_origin_is_a_mode_mismatch_that_never_resets`, and the mid-run arm `a_mid_run_replacement_is_a_typed_reset_that_never_recovers_in_place` (one run, reorged between its chunks: typed reset, committed chunk preserved, no continuous evidence written). The class is the substrate's own: `a_noncanonical_stored_parent_is_the_substrates_reset_class` pins `ChunkRefusal::ParentMismatch` → `ResetRequired`, and `a_reorg_while_idle_recovers_the_branch_and_continues_on_the_replacement` is the continuous arm | aave `run/backfill/tests.rs`, `run/continuous/tests/recovery.rs` |
| A restart whose stored continuous branch the chain no longer serves reaches the runtime recovery path and claims nothing before it commits; repeated recoveries stay inside the retained window and keep its bounds | `a_noncanonical_continuous_resume_states_no_claim_until_a_recovery_commits`, `a_restart_into_a_noncanonical_branch_claims_nothing_until_the_recovery_commits`, `sync_recovers_a_restarted_run_from_a_noncanonical_continuous_cursor`, `sync_recovers_at_the_finalized_watermark_as_a_valid_base` (the recovery's own observation is the claim), the unchanged-row restarts `sync_stops_reset_required_when_nothing_above_finality_is_canonical`, `sync_stops_at_the_finalized_boundary_when_the_watermark_block_is_replaced`, `a_failed_recovery_transaction_is_retryable_and_moves_nothing`, and `every_recovery_acquires_headers_over_the_retained_window_never_the_lag` (two recoveries; header reads bounded by the retained window plus the branch's next height, at most two checkpoints, abandoned frame and delta gone, retained chain linked from the recovery base to the branch cursor) | `foundation/degenbot-db/src/sync/continuous/writer/startup/tests.rs`; aave `run/continuous/tests/recovery.rs`; `shells/degenbot-cli-core/tests/aave_sync_arms.rs` |
| A post-recovery replacement candidate is judged by the run's evidence policy: it pauses at a cap without moving the recovered branch, numeric mirror, or evidence, and continues under a fresh observation | `a_recovered_run_pauses_its_replacement_candidate_at_the_block_cap` (Paused at `UnfinalizedBlocks`, then the same candidate commits once finality admits it; linked coverage re-proved), `a_recovered_run_rolls_back_its_replacement_candidate_over_the_byte_cap` (the candidate's own transaction, prune included, rolls back whole); the cap mechanisms themselves: `the_block_cap_admits_its_boundary_and_pauses_the_next_height`, `a_capped_run_resumes_the_same_block_under_a_fresh_finality`, `a_byte_capped_candidate_rolls_back_and_commits_once_finality_prunes_it` | aave `run/continuous/tests/{recovery,cap}.rs` |
| Every stop reason a refused run records is owned by the error type that states it, with no second copy in a caller | `recovery_refusals_keep_their_typed_classes`, `recovery_operational_faults_are_retryable`, `recovery_structural_defects_are_not_retryable`, `coordination_refusals_keep_the_substrates_classes`, `chunk_refusals_map_to_their_own_stop_reasons`; pool `CoordinatorRunError::stop_reason`/`error_stop_reason` exercised by `coordinator_run_records_outcome_heartbeat_checkpoint_and_releases_fence`, `forever_preparation_error_terminalizes_record_and_releases_fence`, `forever_family_preparation_error_terminalizes_and_releases_fence` | `foundation/degenbot-db/src/sync/{error,continuous/prune,continuous/recovery,continuous/writer/recovery}.rs`; aave `run/{backfill,recovery}.rs`; `foundation/degenbot-pool-updater/src/coordinator_run.rs`; `foundation/degenbot-pool-updater/tests/coordinator_run_contract.rs` |
| Fence replacement while held returns Failed/FenceCompromised; heartbeat age alone never permits takeover or maintenance/backup participation | `a_replaced_fence_rolls_back_every_write`, `a_fence_replacement_during_the_apply_rolls_back_every_write`, `health_is_derived_from_the_fence_heartbeat_and_lag` (age is health, not authority), `maintenance_and_participants_exclude_each_other`, `a_sigkilled_holder_releases_its_flock_and_keeps_the_file` | `foundation/degenbot-db/src/sync/backfill/tests.rs`, `tests/{sync_fences,metadata_writer}.rs` |
| Every permanent post-acquisition refusal has a Stopped+last-error outcome; transient observation failures follow their bounded retry policy | `chunk_refusals_map_to_their_own_stop_reasons`, `a_successful_run_whose_terminal_write_fails_is_not_a_success`, `a_typed_apply_refusal_keeps_its_own_error_and_rolls_the_chunk_back`; pool `forever_preparation_error_terminalizes_record_and_releases_fence`, `forever_family_preparation_error_terminalizes_record_and_releases_fence`, `http_503_scan_failure_keeps_family_cursors_and_receipts`, `retry_budget_exhaustion_keeps_family_cursors_and_receipts`, `transport_and_retry_exhaustion_failures_are_not_event_range_unavailable` | aave `run/backfill/tests.rs`; `foundation/degenbot-db/src/sync/backfill/tests.rs`; `foundation/degenbot-pool-updater/tests/coordinator_{run_contract,family_parity}.rs`; `foundation/degenbot-pool-updater/src/family_sync.rs` |
| RequireCurrent fails closed with NoStatus; the Aave strategy gate is activated only for strategies that declare Aave market DB state; pool strategies keep Observe + live feed | `requiring_current_still_fails_closed_while_a_set_observes_the_scope`, `requiring_current_on_an_aave_market_scope_fails_closed`; the activated seam: `startup_fails_closed_typed_when_no_continuous_updater_exists`, `a_current_read_fails_closed_with_no_status`, `a_pool_only_strategy_carries_no_gate` (the pool admission path still constructs Observe sessions and reads the live feed) | `foundation/degenbot-db/src/read_session/tests/{aggregates,current_state}.rs`; `engine/degenbot-strategy/tests/aave_admission.rs` |
| Python DB functions/classes and `degenbot.db` wrappers use the new capabilities; generated stubs; four named Python test families | `just lint-stub-drift` + `just lint-stubtest`; `tests/database/test_snapshot_seam_parity.py`, `tests/database/test_snapshot_explicit_deps.py`, `tests/uniswap/v3/test_uniswap_v3_snapshot.py`, `tests/ffi/test_pyclass_module_annotation.py` | `src/degenbot/db/`, `src/degenbot/_ffi/db.pyi`, `tests/` |
| Pool coordinator contract/parity/fault suites, DB parity/WAL tests, facade example/bench, standalone consumer, strategy tests converted | `foundation/degenbot-db/tests/{parity,wal_snapshot_isolation,discovery_parity,discovery_read_parity}.rs`, `foundation/degenbot-pool-updater/tests/{coordinator_family_contract,coordinator_family_parity,coordinator_run_contract,coordinator_run_property_matrix,coordinator_sync,coordinator_v4_atomic,fault_campaign,migration_contract,migration_production,v4_event_catch_up,v4_pinned_read}.rs`, `facade/degenbot/examples/standalone_consumer.rs` | named files; gates `just test`, `check-consumer-probes` |
| Schema migration preserves forward-only relational state; old binaries refuse newer schema | `upgrading_a_genuine_v9_file_classifies_it_and_converges_on_the_head`, `upgrading_a_v10_file_preserves_a_forward_drivers_exact_triple`, **`upgrading_a_genuine_v8_file_replays_every_step_and_admits_its_first_run`** (new: v8 -> final, resume anchor + origin preserved, first post-migration run admitted), `open_behind_the_binary_refuses_migration_required_for_both_roles`, `SchemaAhead` in `migrations.rs` tests | `foundation/degenbot-db/tests/schema_v10.rs`, `src/{migrations,connection}.rs` |
| Compact behaviour and the participant-stop procedure rehearsed on a DB copy | **New:** `the_stop_participants_procedure_gates_maintenance_and_admits_it_after_the_stop`, `compact_on_a_copy_reclaims_pages_and_never_moves_relational_state` — see [Rehearsals](#rehearsals-and-measured-costs) | `foundation/degenbot-db/tests/acceptance_rehearsal.rs` |
| Gates pass; production ObservationProvider issues EIP-1898 hash-pinned reads | Gate ledger below; `finalized_facts_report_the_canonical_hash_at_exactly_the_peeked_height`, `observation_reports_the_head_pair_and_the_wall_clock_it_was_taken_at`, and the EIP-1898 shape refusals in `chain_evidence.rs` | `integrations/degenbot-aave/src/observation.rs`; `foundation/degenbot-rpc/src/{chain_evidence,provider}.rs` |
| Exit-code tests for every disposition and acquisition refusal, preview-failure classes, multi-scope mixed dispositions, ineligible-preview 64, MarketHeld 75, BootRefused 78, Failure 1, StaleWriter 75 | **Covered in M1.8p**, with the `database status` fold covered in M1.8q ([U1](#u1--closed-in-m18q-database-status-reports-the-run-registry-and-cursor-state)). `every_terminal_disposition_maps_to_its_supervisor_code`, `every_stop_reason_exits_its_own_disposition`, `acquisition_refusals_map_to_their_supervisor_codes` (MarketHeld/StaleWriter/RecordChanged 75, ClearRequired/acquisition FenceCompromised 69, OperatorActionPending 64, other refusals 1), `a_run_stop_exits_its_recorded_disposition`, `target_and_database_refusals_keep_their_typed_codes` (FinalizedUnsupported 69, FinalizedObservationFailed 75, BootRefused 78, MigrationRequired 69), `invocation_failures_stay_diagnosed_failures` (1), `an_ineligible_preview_exits_operator_action_with_the_current_spec` (64, current spec named), `a_pending_action_carries_the_current_request_it_refused`, the mixed-report fold in `a_clean_report_is_success_and_a_mixed_report_is_its_most_severe_entry`, `a_stopped_entry_renders_its_disposition_and_never_advances`, the console's real stopped runs `a_stopped_run_exits_its_recorded_disposition` (64) and `a_run_that_requires_a_reset_exits_unavailable` (69), `a_record_awaiting_its_declared_clear_exits_unavailable` (69), and the corrected fence verdicts `a_held_projection_fence_is_the_named_mid_update_refusal` (75), `update_refuses_a_market_whose_projection_fence_another_writer_holds` (75), `the_cli_refuses_a_market_another_writer_holds` (75). | `shells/degenbot-cli-core/tests/{exit_dispositions,aave_arms,pool_arms}.rs`; `src/{error,aave,report}.rs` |

## Rehearsals and measured costs

All rehearsal tests run offline against temporary copies; the operator file is compared byte for byte
afterwards, so a rehearsal can never certify itself by mutating its own input.

### Migration sequences

- `upgrading_a_genuine_v8_file_replays_every_step_and_admits_its_first_run` (`degenbot-db/tests/schema_v10.rs`) — a genuine v8 file (v9 cursor shape, no run registry, stamped 8) upgrades to the final head (11). It asserts: full table/column convergence with a fresh head; the linked market keeps its exact Forward triple `(1010, hash(0xabc,1010), forward)`; a numeric claim without an exact anchor stays `unknown` with its height intact for the reset; pool exchange markers classify by presence (`cold_boot`/`forward`); eligibility is `not_evaluated` with no fabricated observation; and the first post-migration startup check admits a backfill run through `RunRegistry::start` without rewriting the cursor.
- `upgrading_a_genuine_v9_file_classifies_it_and_converges_on_the_head` — the M1.1-only -> M1.4 sequence: run history is preserved (`lifecycle=stopped`, cursor, `record_version=3`) and the cursor triple is classified. This is the M1.1-only -> M1.4 rehearsal section 11.1 names.
- `upgrading_a_v10_file_preserves_a_forward_drivers_exact_triple` — the M1.4-only -> final step preserves an exact forward triple and the continuous observation.

### Compact and the stop-participants procedure

`foundation/degenbot-db/tests/acceptance_rehearsal.rs`, re-measured by M1.8n on commit `189458877`:

| Rehearsal | Measured |
|---|---|
| Two participants hold shared participation; exclusive maintenance is requested | Refused with the typed `MaintenanceHeld` naming `degenbot-copy.db.maintenance.lock`; census and `integrity_check` unchanged |
| Maintenance after the participants stop, on a head-stamped copy | `upgrade_database` = `AlreadyCurrent` in 43.961 µs; `compact_database` 10.676 ms; live file 142 pages / 581,632 bytes |
| Guarded compact of a churned copy (4,000 token rows written then deleted) | 147 -> 142 pages, 602,112 -> 581,632 bytes, 9.410 ms; relational census identical, `integrity_check` = ok, source file byte-identical |

`auto_vacuum=FULL` makes the page-count win small by construction; the rehearsal records the
measurement rather than promising a large reclaim.

### Reset cost (Aave Unknown and above-F0)

`integrations/degenbot-aave/tests/aave_market_reset_module.rs::the_unknown_and_above_f0_resets_report_their_measured_cost`,
re-measured by M1.8n on commit `189458877` — both arms purge and re-seed the same populated market (1 market, 3 contract
rows, 1 asset, 1 user, 1 collateral + 1 debt position, 1 GHO row) and land the usable cold-boot
cursor at block 16,291,070:

| Arm | Reset cost | After |
|---|---|---|
| Unknown origin (migrated ambiguous state, no trustworthy cursor) | 3.180 ms | contracts 3 -> 1, assets 1 -> 0, users 1 -> 0, positions 1+1 -> 0+0; re-backfill span 9,839,375 blocks from 16,291,070 |
| Forward cursor above F0 (warm cursor 26,130,445, `continuous_reset_required`) | 1.611 ms | same cold-boot landing; the warm cursor is discarded, so the re-backfill span is again 9,839,375 blocks |

The measured cost of a reset is therefore the full re-backfill span, not the milliseconds of the
transaction: preserving a numeric cursor for backfill is never claimed as continuous eligibility.

## Gate ledger

Run by M1.8n on commit `189458877`, foreground and terminal (no detached or PENDING signoff). The
lane-scoped tables the M1.8o and M1.8p cards recorded are superseded by this whole-ladder run.

| Gate | Result |
|---|---|
| `just test` | **pass** — Rust lint (`-D warnings`) + retirement-tripwire ratchet; nextest **8067 passed / 48 skipped**; pytest **4278 passed / 67 skipped**; executor offline lanes; consumer probes |
| `just test-rust-ci` | **pass** — CI's build shape (`CARGO_PROFILE_DEV_DEBUG=0 CARGO_INCREMENTAL=0`): standalone smoke, cargo workspace suite with the compile-fail doc-tests (434 passing targets, no failure), release-profile leg |
| `just pre-push` | **pass** — Rust fmt, Python fmt, Rust clippy, Python lint, stubtest drift, retirement-tripwire ratchet, executor release ratchet, Rust tests of affected packages |
| `just check-rust-binding-no-default` | **pass** |
| `just test-rust-binding-no-default` | **pass** — 43 passed; the no-domain shape executed, not merely compiled |
| `just fmt-check` | **pass** |
| `just lint-markdown-check` | **pass** — 192 files, 0 issues |

Focused evidence re-run on the same tree (all green):

| Suite | Result |
|---|---|
| `just test-rust-nextest -p degenbot-db -E 'binary(updater_status)'` | **pass** — 15/15 |
| `just test-rust-nextest -p degenbot-db -E 'test(/v8_file_replays|stop_participants_procedure|compact_on_a_copy/)'` | **pass** — 3/3 |
| `just test-rust-nextest -p degenbot-cli-core -E 'binary(exit_dispositions) or binary(database_arms) or binary(aave_arms)'` | **pass** — 83/83 |
| `just test-rust-nextest -p degenbot-aave -E 'test(/a_reset_acknowledges_the_run_record|a_reset_never_acknowledges|the_unknown_and_above_f0_resets|reset_reports_read_back_facts/)'` | **pass** — 4/4 |

## Negative probes

The M1.8n rehearsals were each shown to fail when their claim is false, then restored byte for byte
(`sha256sum -c` identical) and re-run green:

| Probe | Red | Restored green |
|---|---|---|
| v8 rehearsal: `assert_eq!(record.lifecycle, Lifecycle::Starting)` -> `Stopped` | exit 100 | exit 0 |
| Compact rehearsal: `pages_after <= pages_before` -> `pages_after < pages_before - 100` | exit 100 | exit 0 |
| Markdown gate: an indented heading appended to this document | exit 1 (`MD023/heading-start-left` naming this file) | exit 0, 0 issues |

This diff adds no machine-emitted artifact (no golden, stub, or generated table), so no
generated-artifact drift gate's input changed; `just gates-check` and the stub-drift gate stayed
green in the pre-push stage.

## U3 — closed in M1.8o: the Aave reset writes its declared clear

`StopReason::ResetRequired` has disposition `InterventionRequired` and declares
`DeclaredClear::AaveReset` ("the administrative clear for this outcome is `degenbot aave reset`"), so
`clear_updater` refuses such a record by design (`clear_updater_refuses_an_aave_reset_record`
asserts `ClearMismatch { declared: ClearUpdater, expected: AaveReset }`). At the `f420180b3` audit no
reset path wrote that acknowledgement: `reset_aave_market` composed purge + activation seed only,
the `AaveLifecycleWriter` capability never named the registry, and the only writer of a `clear_ack`
was `RunRegistry::acknowledge_updater`, which refuses this declared clear. The operator ran the
command the record named, the relational purge succeeded, and the next acquisition still returned
`ClearRequired` — a functional dead end rather than a missing report.

M1.8o closes it inside the capability that already owns the exclusive maintenance hold:

- `AaveLifecycleWriter::record` reads the market's record under that hold, and
  `AaveLifecycleWriter::reset` composes the purge, the cold-boot rewind, the re-seed, and the
  `DeclaredClear::AaveReset` acknowledgement in ONE transaction through the registry's own
  `acknowledge_in` body (`acknowledge_updater` composes the identical body). The acknowledgement
  pins the `record_version` the clear produces.
- A record that moved since the caller's read refuses the clear with `RecordChanged`, and the purge
  rolls back with the refusal, so the cold-boot state and the clearance it authorizes can never
  separate.
- A record that owes no clear — none exists, its disposition is not `InterventionRequired`, or it
  declares another command's clear — writes nothing: the reset reports `NoRecord`, `NotBlocked`,
  or `OtherClear` instead, so no command silently clears another's record.
- The console renders the outcome and the operator pages state which command writes which
  acknowledgement.

| Claim | Test | Where |
|---|---|---|
| `ResetRequired` refuses the next acquisition, the reset writes the pinned ack, and the next acquisition is admitted | `a_reset_acknowledges_the_run_record_it_clears_and_admits_the_next_acquisition` | aave `tests/aave_market_reset_module.rs` |
| A record declaring another clear is never silently cleared and still blocks | `a_reset_never_acknowledges_a_record_that_declares_another_clear` | same |
| No record means no fabricated acknowledgement | `reset_reports_read_back_facts_and_seeds_the_cold_boot_substrate` | same |
| The acknowledgement commits with the purge, pins the produced version, and admits the next run | `reset_acknowledges_the_record_that_declares_it_in_the_purge_transaction` | `foundation/degenbot-db/src/aave_lifecycle.rs` |
| Wrong declared clear, no clear owed, and no record each write nothing | `reset_writes_no_acknowledgement_for_a_record_declaring_another_clear`, `reset_writes_no_acknowledgement_for_a_record_that_owes_no_clear`, `reset_reports_a_market_with_no_record_and_writes_no_acknowledgement` | same |
| A record that moved under the reset rolls the purge and the clear back; a foreign projection rolls the purge back | `a_record_that_moved_under_the_reset_rolls_the_purge_back`, `reset_refuses_a_record_from_another_database_and_rolls_the_purge_back` | same |
| The console writes the clear and prints the version it pinned | `reset_acknowledges_a_reset_required_record_and_prints_the_cleared_version` | `shells/degenbot-cli-core/tests/aave_arms.rs` |

## U2 — closed in M1.8p: console exit dispositions

Section 11.1 and ADR-112 D11 require `0` Clean, `75` Retryable, `64` OperatorActionRequired and
`69` InterventionRequired, with `MarketHeld`/`StaleWriter` at 75,
`ClearRequired`/acquisition `FenceCompromised`/`FinalizedUnsupported` at 69,
`OperatorActionPending` at 64, `FinalizedObservationFailed` at 75, `BootRefused` at 78, and the
invocation verdicts (`InvalidBlockTag`/`InvalidArgument`/`OperatorRefused`) at 1. M1.8p made the
disposition table the console's only route to a code: `impl From<TerminalDisposition> for ExitCode`
is the one table (`rust/crates/foundation/degenbot-db/src/sync/lifecycle.rs` declares the
dispositions, `rust/crates/shells/degenbot-cli-core/src/error.rs` maps them),
`CliError::disposition()` names the class of every typed failure (a `Sync` acquisition refusal, a
nested pool-run refusal, a run's own `RunError::stop_reason().disposition()`, the target classes),
and both the failure site and the completed-report path call it — so a multi-market report exits its
most severe entry and a stopped market is never an advance.

| Evidence | Test |
|---|---|
| Every disposition and every run stop exits its own code | `every_terminal_disposition_maps_to_its_supervisor_code`, `every_stop_reason_exits_its_own_disposition`, `a_run_stop_exits_its_recorded_disposition` |
| Acquisition refusals: `MarketHeld` 75, `StaleWriter` 75, `RecordChanged` 75, `ClearRequired` 69, acquisition `FenceCompromised` 69, `OperatorActionPending` 64, other substrate refusals 1 | `acquisition_refusals_map_to_their_supervisor_codes` |
| An ineligible preview exits 64 and the message carries the CURRENT request spec | `an_ineligible_preview_exits_operator_action_with_the_current_spec`, `a_pending_action_carries_the_current_request_it_refused` |
| Target and database classes: `TargetAboveAllowedCeiling` 64, `FinalizedUnsupported` 69, `FinalizedObservationFailed` 75, `MigrationRequired` 69, `BootRefused` 78 | `target_and_database_refusals_keep_their_typed_codes`, `pool_update_default_target_surfaces_an_unsupported_finalized_tag` |
| The invocation verdicts stay 1 | `invocation_failures_stay_diagnosed_failures` |
| A stopped entry renders `stopped …: <reason> (<disposition>)`, never `advanced`, and a mixed report exits its most severe entry | `a_stopped_entry_renders_its_disposition_and_never_advances`, `a_clean_report_is_success_and_a_mixed_report_is_its_most_severe_entry`, `a_stopped_run_reports_its_disposition_instead_of_advancing` |
| The console renders and exits a real stopped run: a continuous-origin mode mismatch 64, an ambiguous-origin reset 69 | `a_stopped_run_exits_its_recorded_disposition`, `a_run_that_requires_a_reset_exits_unavailable` |
| A record awaiting its declared clear refuses admission at 69; the reset still writes the clear | `a_record_awaiting_its_declared_clear_exits_unavailable`, `reset_acknowledges_a_reset_required_record_and_prints_the_cleared_version` |
| A held fence is the named mid-update refusal at 75; a failed finalized observation is 75 | `a_held_projection_fence_is_the_named_mid_update_refusal`, `the_drivers_target_refusal_keeps_the_console_taxonomy`, `update_refuses_a_market_whose_projection_fence_another_writer_holds`, `the_cli_refuses_a_market_another_writer_holds` |

All of these live in `shells/degenbot-cli-core/tests/{exit_dispositions,aave_arms,pool_arms}.rs` and
`shells/degenbot-cli-core/src/{error,aave,report}.rs`. The operator reference's exit-code table
(`docs/rust-cli.md`) now states the same table.

M1.8n re-ran these classes on commit `189458877` (83/83 across `exit_dispositions`, `database_arms`,
and `aave_arms`), so U2 is closed and the milestone's exit contract is the one table every surface
routes through.

## Acceptance blockers closed before M1 signoff

No section-11.1 requirement is unimplemented: U1, U2, and U3 all closed below or above, and no
requirement is carried as prose-only evidence.

## U1 — closed in M1.8q: `database status` reports the run registry and cursor state

Section 11.1 leans on one read-only console surface three times ("`database status` exposing the
same dispositions for supervisors that read it", "refused specs/pending actions visible in
`database status`", "the matching Diagnostic disposition visible in `database status`") and ADR-112
D11 states its full contract: every registered updater run's lifecycle and disposition, the refused
target spec and family, the offending `ProjectionId`, the declared administrative clear, the
predecessor `RunId` and `superseded_origin`, `record_version` and `clear_ack`, continuous
eligibility with the finalized observation and time that produced it, and the health the fence
derives — with no RPC and no maintenance hold. M1.8q added it.

`degenbot database status` (`DatabaseSub::Status` → `DatabaseCommand::Status` →
`degenbot_cli_core::database::status`) reads one snapshot from
`degenbot_db::read_updater_status` and renders it as `DatabaseReport::Status`. The read is one typed
capability (ADR-112 D2/D3): shared maintenance participation and the ordinary schema gate before the
file is opened, then ONE query-only transaction over `aave_v3_markets`, `exchanges`, and
`updater_run_registry` (`RunRegistry::records_on` is the registry half), with each scope's fence
probe taken beside it. A projection's own row is authoritative for its cursor and continuous
eligibility; the registry row is the run's record; a record whose projection row is gone is still
reported, because an intervention must stay visible.

The snapshot cannot issue RPC — the capability takes no provider and no observation, so there is no
endpoint to reach — and it never takes the exclusive maintenance hold: it takes the shared
participation every read takes, and it is refused by an active maintenance operation rather than
racing it. Two rendering rules follow from that: a stored eligibility claim whose observation is
missing renders as `unavailable`, never as eligible, and health is derived from the fence probe plus
the record's own heartbeat alone, so a `live` verdict never implies a chain observation the read did
not take. The console folds the most severe outstanding disposition into its exit code through
M1.8p's one table, and a record whose declared clear is acknowledged at its current record version
stops counting as blocking.

| Evidence | Test |
|---|---|
| An empty database reports an empty snapshot; a registered projection with no record reports its cursor row and no health | `a_fresh_database_reads_an_empty_snapshot`, `every_registered_projection_reports_its_authoritative_cursor_state`, `status_reports_no_records_on_a_database_with_no_projections`, `status_renders_a_registered_projection_without_a_run` |
| Every disposition class reads back and renders; the console exits it (0/75/64/69) | `every_disposition_class_reads_back`, `status_renders_every_disposition_class_and_exits_the_worst`, `status_exits_each_disposition_class` |
| Eligibility classes carry their observation; `not_evaluated` and observation-less claims never render eligible | `continuous_evidence_never_claims_eligibility_without_its_observation`, `status_renders_continuous_eligibility_with_its_observation`, `status_never_renders_unavailable_evidence_as_eligible` |
| A diagnostic successor keeps its origin, predecessor, and refused request; the pending action renders | `a_diagnostic_record_reports_its_origin_and_predecessor`, `clear_updater_acknowledges_a_diagnostic_record` (asserts the rendered `diagnostic record` line), `status_renders_a_refused_request_and_the_pending_action`, `status_renders_a_mode_pending_action` |
| A record with no projection row is still reported | `a_record_without_a_projection_row_is_still_reported` |
| Declared clears and their pinned acknowledgements render; a cleared record stops blocking | `status_renders_declared_clears_and_their_acknowledgements`, `a_cleared_record_alone_no_longer_exits_intervention`, `a_cleared_intervention_stops_blocking_the_snapshot_disposition` |
| Health: missing and replaced fences are compromised, a free fence is stale, a held fresh fence is live, and the lag axis is never judged | `a_missing_fence_under_an_active_record_is_compromised`, `a_replaced_fence_identity_under_an_active_record_is_compromised`, `a_held_fresh_fence_is_live_and_a_released_one_is_stale`, `status_renders_missing_and_replaced_fence_health`, `status_renders_stale_and_live_health`, `the_health_read_judges_no_lag_because_it_takes_no_chain_observation` |
| Evidence usage and the last error render | `evidence_usage_and_last_error_read_back` |
| The read takes shared participation and never the exclusive maintenance hold; an active maintenance operation refuses it | `the_status_read_takes_shared_participation_and_no_exclusive_maintenance_hold`, `status_takes_no_maintenance_hold_and_needs_no_rpc`, `an_exclusive_maintenance_operation_refuses_the_status_read` |
| No endpoint is needed and no schema is written: an empty environment reads it, an unmigrated file refuses 69, a foreign file refuses | `status_takes_no_maintenance_hold_and_needs_no_rpc`, `status_refuses_an_unmigrated_database_with_ex_unavailable`, `status_refuses_a_foreign_file` |

The behavior tests live in `foundation/degenbot-db/tests/updater_status.rs`; the console render and
exit-code tests live in `shells/degenbot-cli-core/tests/database_arms.rs` over
`shells/degenbot-cli-core/src/{database,report}.rs`. The operator reference (`docs/rust-cli.md`,
`docs/cli/database.md`) states the same contract.



## Identity-evidence acceptance (card `LPRXIO`)

The M2.6a soundness finding — a REAL retained span the shipped recovery refused with
`MissingRow("aave_v3_collateral_positions id=28080 (ScaledToken apply target)")` on the
production market — is closed by ADR-111 D12 (identity evidence) and ADR-112 D13's v13 schema
step. Each acceptance item is one named test, runnable through the lanes above:

| Acceptance item | Evidence |
|---|---|
| identity creation after the checkpoint, deletion/recreation, and a recreated position that is a NEW identity | `identities_created_after_the_base_replay_to_exact_parity_across_deletion_and_recreation` |
| every identity-bearing canonical delta over identities the window created (positions, users, configs, asset configs, e-mode categories, contracts, and the asset a `ReserveInitialized` creates mid-apply) | `every_identity_bearing_delta_type_replays_over_rows_the_window_created` |
| exact forward/recovery parity — the row dumps AND the ten-relation completed-market digest | both tests above |
| multiple creations in one chunk and a transfer to a new user's position | `identities_created_after_the_base_replay_to_exact_parity_across_deletion_and_recreation` |
| a restart between preparation and commit keeps the creation evidence | `a_restart_between_preparation_and_commit_keeps_the_creation_evidence` |
| atomic rollback: an ambiguous identity and a mid-replay fault each leave rows, evidence, and cursors untouched | `an_ambiguous_creation_refuses_and_rolls_the_whole_recovery_back`, `a_replay_fault_rolls_back_every_row_it_already_wrote` |
| fail-loud cut-over: a retained pre-identity delta is the typed reset outcome, a pre-identity file refuses an ordinary open, and the step marks the affected markets | `a_retained_pre_identity_delta_is_refused_with_the_typed_reset_outcome`, `an_ordinary_open_of_a_pre_identity_file_refuses_the_migration`, `the_step_marks_the_market_whose_retained_evidence_predates_the_identity_fix`, `the_identity_step_creates_the_relations_and_seeds_the_sequence_floor` |
| ids never recur across deletion, recreation, an explicit-id restore, or a restart | `a_deletion_never_returns_the_dead_id_to_a_new_logical_row`, `an_allocated_id_is_never_handed_out_again_after_a_deletion`, `a_reserve_keeps_the_sequence_above_an_explicit_restore_id`, `the_seed_brings_an_existing_database_onto_the_sequence` |
| journal-free backfill stays evidence-free: a backfill, forward, or fixture write emits NO creation-journal statement or row | `a_backfill_write_emits_no_creation_journal_row` |
| a same-parent crash/retry keeps its pending creations, and a replacement-parent commit discards the stale ones instead of attaching them to an unrelated frame | `a_same_parent_retry_keeps_the_pending_rows_it_needs`, `a_replacement_parent_commit_discards_the_stale_pending_rows` |
| the crash+reorg regression: exact digest and no stale rows | `a_crash_after_preparation_leaves_no_stale_creation_on_the_replacement_frame` |
| the recovery and the reaper clear pending rows under the same binding | `a_recovery_cleanup_drops_the_pending_rows_only` |

What that change did NOT claim: the M2.6a measurement numbers stood as recorded, and no
restore + replay + writeback SLO was validated there — card `TZWSTD` owned the real-market
re-measurement, recorded next.

## Real-market recovery revalidation (card `TZWSTD`, M2.6d)

The M2.6a soundness blocker is closed on the real production market: the two retained spans the
pre-`LPRXIO` evidence refused (the full-window replay and the mid-window replacement) complete
through the production `ContinuousWriter::recover` transaction with canonical digest parity, and
the provisional 12-second restore + replay + writeback SLO is validated on the measured
full-window worst case. The lane is the on-demand `just bench-evidence-capture` /
`just bench-continuous-evidence` pair over the M2.6a capture at schema v13; the generator requires
every rehearsal to complete and to match an independent canonical forward pass relation by
relation, and fails the run otherwise.

| Acceptance item | Evidence |
|---|---|
| the two formerly blocked real-market spans complete through the production recovery transaction | the rehearsal table in [updater-durability-measurements](updater-durability-measurements.md): 256-frame full replay (78 deltas, 29 identity creations) and 129-frame mid-window replacement (25 creations, 149 abandoned rows) |
| canonical digest parity at each recovery's ancestor height — all ten completed-market relations and the market cursor | the same run's `canonical digest parity` column, judged against an independent canonical forward pass over the same real blocks |
| identity creation, deletion, and id-safe recreation replay on the real market | the replayed window contains block 18353074's creation, the zero-balance deletion, and the recreation the M2.6a finding names |
| a measured worst-case recovery inside the 12-second SLO | 2615.620 ms for the whole 256-block window — 4.6x inside; verdict in the measurements report |
| the derived production values re-derive on measured full-span costs | the report's `Derivations and dispositions`: cadence 32, 256-block cap, 256 MiB cap, two-checkpoint retention, and the ~6x write-amplification budget all stand |

What this revalidation does NOT claim: no strategy activation and no concurrent soak — those are
cards `M2.6b`/`M2.6c`, and the cadence tradeoff is explicitly re-openable by `M2.6c`'s contention
measurements.

## Aave current-state strategy admission (card `GERUB2`, M2.6b)

The inventory of Aave strategy-facing DB reads and their composition roots, and what activation
did to each:

| Aave strategy-facing read | Composition root | Policy today |
|---|---|---|
| `AavePositionReader::read` / `read_current` over a market resolved by pool address (`read_session/aave.rs`) | `AavePositionObserver::new` bound at the bot session boot (`shells/degenbot-python/src/bot/mod.rs`) | `read` stays `Observe` for position show (plan 7.2); `read_current` / `read_position_current` are the activated `RequireCurrent` path |
| `ReadSession::aave_market_snapshot` / `aave_account` | Python `DatabasePositionQuery` (`shells/degenbot-python/src/db/aave.rs`) and the offline analysis | `Observe` (exploratory/analysis reads, plan 7.2) — the doors now exist on every policy, so a current session reads the same rows under its own admission |
| Aave-dependent strategy work, declared through the facet's `aave_markets` config key | `compose_boot_gate` + `AaveStateGate` on `MarketContext` (`engine/degenbot-strategy/src/aave_state.rs`), composed and admitted at `BackrunDriver::start` (`backrun_driver/driver_loop.rs`), per-frame admission at `run_frame` | `RequireCurrent` per declared market scope, at startup and before every new work unit |

| Acceptance item | Evidence |
|---|---|
| startup fails closed typed without a healthy continuous updater: `NoStatus`, `Starting`, `CatchingUp`, `Recovering`, `Paused`, `Stopping`, `Stopped`, `Stale`, `Lagging`, `Compromised`, stale evidence | at the real composition root: `a_declared_startup_without_a_healthy_updater_refuses_at_the_driver_boot` (`BackrunDriver::start` over a boot product whose facet declared `aave_markets`); the seam-level matrix: `startup_fails_closed_typed_when_no_continuous_updater_exists`, `startup_refuses_each_unhealthy_updater_state_with_a_bounded_reason`, `a_stopped_run_refuses_startup_until_a_new_run_follows`, `a_sigkilled_writer_fails_startup_immediately_on_the_free_fence`, `a_lagging_market_refuses_startup_typed`, `a_missing_fence_under_an_active_run_refuses_startup_as_compromised`, `stale_evidence_blocks_new_work_typed`; every refusal carries its scope, the status's own verdict, and a named operator remedy |
| the transition lives at the real seam, not a status helper | `a_gated_unhealthy_frame_ends_aave_work_refused_before_pipeline_state_reads` (the `run_frame` pass ends before any pipeline stage reads state), `a_gated_healthy_frame_runs_through_on_its_admitted_pin` (the work unit anchors on its own pin's chain head and carries its snapshot facts), `an_ungated_pool_only_frame_is_unchanged` — `engine/degenbot-strategy/src/backrun_driver/tests.rs`; the decision path at its actual callers: `the_settlement_and_backrun_arms_share_one_position_through_the_real_boot` (healthy reads, then a paused updater refuses both arms typed) and `a_booted_session_reads_a_position_no_test_installed_an_observer_for` (`shells/degenbot-python/src/bot/mod.rs`) |
| `Following + Live` with fresh observation admits, and the pin carries the chain anchor and the admitted snapshot | `startup_admits_a_following_live_market_and_pins_its_anchor`; `a_current_position_read_admits_a_following_live_market` (`integrations/degenbot-aave/tests/position_current.rs`) |
| health loss blocks NEW work at the work-admission seam, while admitted work finishes on its prior pin with no downgrade | `health_loss_between_admission_and_new_work_blocks_only_new_work` (the pin is byte-equal after the loss and carries its original anchor), `a_sigkilled_writer_blocks_new_work_immediately_after_admission`, `a_current_position_read_never_downgrades_to_the_observe_read` (the observe read beside it answers; the current read refuses) |
| the transition lives at the real seam, not a status helper | the frame loop's `run_frame` refuses the pass before any state read and ends it with the `aave_work_refused` decision reason (`backrun_driver/driver_loop.rs`); the gate is the only route to `admit_new_work` |
| SIGKILL/free-fence immediate stale admission | `a_sigkilled_writer_fails_a_current_read_immediately_on_the_free_fence` (`foundation/degenbot-db/src/read_session/tests/current_state.rs`) and the two strategy/aave arms above — the fence probe, not the heartbeat timeout |
| restart/recovery transitions | `a_stopped_run_refuses_startup_until_a_new_run_follows` (stopped refuses, a fresh following run admits) |
| pool-only / no-Aave behavior unchanged | `a_pool_only_strategy_carries_no_gate` (a context that declares nothing carries no gate and imposes no updater requirement); the whole pre-existing pool/strategy suite runs unchanged |
| standalone Rust and composed/facade/Python compatibility | `the_umbrella_path_admits_and_pins_like_the_strategy_crate`, `the_umbrella_path_blocks_new_work_on_health_loss` (`facade/degenbot/tests/aave_strategy_admission.rs`); no Python-visible surface changed, so the binding and stub gates prove compatibility by staying green |
| bounded health-loss telemetry | `the_health_loss_labels_are_a_closed_bounded_set` (closed `HealthLossReason` set, unique labels, every one actionable); emission on the `aave` telemetry domain + the offline-review capture (`aave_health_loss`) |
| the obsolete advancement warning | the retired held-read era's "DB advanced = operator discipline violation" canary lived on the `RetainedSnapshotTx` surface ADR-112 D4 replaced; nothing in the tree warns on expected updater advancement, and the docs now state advancement is expected (ADR-112 D7, `docs/rust-cli.md`) |

What this activation does NOT claim: the concurrent active-bot + updater + backup/WAL/fault-injection
soak — that is card `M2.6c`'s, over this exact seam.

## Concurrent continuous-sync acceptance soak (card `6B3BAT`, M2.6c)

The concurrent acceptance carded here runs the REAL continuous runner
(`ContinuousSyncRunner` — the same startup classification, catch-up handoff,
branch proof and recovery, bounded observation rounds, reap watermark, and one
terminal epilogue the console's `aave sync` drives) and the real `run_frame`
work-admission path CONCURRENTLY over a production capture's market-scale state,
under a seeded fault schedule. The committed report — exact configuration,
duration, operations/fault counts, latency/resource results, and the full
verdict table — is [updater-durability-concurrent-soak](updater-durability-concurrent-soak.md);
reproduce with `just concurrent-soak` (on-demand only, never in `test`,
pre-push, or CI). Every acceptance item of the card is one named soak verdict
plus the seam tests it stands beside. Every run count below is the soak
report's own — the driver's `--report` recorder is the single source, so the
map names facts whose exact values live in one place:

| Acceptance item | Evidence |
|---|---|
| an on-demand `just` soak over production-market-scale state through the REAL continuous runner and `run_frame` admission path | the `concurrent-soak` recipe → `scripts/concurrent-soak.sh` → the `soak`-feature `concurrent_soak` driver (`facade/degenbot/src/soak.rs`, argv in `facade/degenbot/src/soak/args.rs`, over the strategy plane's dependency-free frame seam `engine/degenbot-strategy/src/backrun_driver/soak.rs`): one production copy (schema v13, 19,418 users / 21,639 positions), the production `ContinuousSyncRunner` driving `ContinuousBlockEngine` (catch-up, per-block commits, reap, typed lifecycle contract, the one fenced recovery transaction) over the very run-registry rows the gate admits against, and two real `run_frame` lanes (gated + pool-only) — the verdicts `following_plus_live_admits_and_pins`, `admitted_frames_anchor_on_their_own_pin`, `pool_only_frames_are_unchanged` |
| active Aave-dependent work with continuous Following, health loss blocking new work, pinned in-flight completion, recovery back to Following, no silent Observe downgrade | `health_loss_blocks_new_work_and_keeps_the_pin` (the REAL evidence-cap pause; the in-flight pin keeps its own admission's anchor and snapshot facts byte-for-byte), `recovery_back_to_following_without_a_new_run`, `the_recovery_lifecycle_blocks_new_work_at_the_seam`, `reorg_recovery_restores_admission_on_the_replacement_branch` (refusals observed across the recovery window: catching_up + recovering; every refusal typed — admission never degrades to an Observe-flavored read); beside the named GERUB2 seam tests |
| pool-only Observe + live-feed behavior unchanged | `pool_only_frames_are_unchanged` — 2,438 ungated frames, no gate, no pin, never refused, anchored on the loop's own head (with `a_pool_only_strategy_carries_no_gate`) |
| backup/shared maintenance participation, WAL growth/checkpoint behavior | `backup_runs_and_maintenance_excludes_participants`, `maintenance_admits_after_the_participants_stop`, `sustained_concurrent_traffic_stays_coherent` (60 s of concurrent traffic with a second backup), `wal_and_database_growth_stay_inside_declared_bounds`, `checkpoints_and_evidence_stay_bounded` (≤ 2 retained checkpoints throughout) |
| updater restart, SIGKILL/free-fence stale detection, administrative stop | `sigkill_free_fence_refuses_immediately_on_the_fence_probe` (a REAL child process SIGKILLed mid-run; the gate refused `stale` with the record's heartbeat 6 ms old — the fence probe, never the 30 s timeout — and a concurrent second-acquisition probe met the typed `MarketHeld`), `updater_restart_supersedes_and_admits_again` (the successor carries predecessor evidence), `administrative_stop_is_terminal_and_blocks_new_work` |
| RPC/finality/reorg fault injection with atomicity and resource assertions | the faults enter through the runner's own adapters, never a production writer's round door: `finalized_null_pauses_and_a_canonical_pass_resumes_the_run` (a null finalized tag on the scripted chain → persisted Paused → gate refusal → same-RunId resume), `a_spent_observation_budget_pauses_and_a_canonical_pass_resumes_the_run` (the observation adapter's transport fault → Paused → resume), `three_consecutive_finalized_null_rounds_stop_the_run_typed` (→ Stopped(`finalized_unsupported`) + the gate's Stopped refusal), `the_runner_persists_recovering_before_its_canonical_header_reads` (the committed `Recovering` transition parks the recovery's canonical header read at the chain's per-method barrier, so the persisted lifecycle and the gate's Recovering refusal are asserted inside the pass), `a_reorg_at_the_finalized_watermark_stops_typed_and_moves_nothing` (typed ResetRequired, state byte-identical across the refused recovery), `the_declared_clears_are_typed_and_gate_the_next_acquisition` (ClearUpdater lands through the maintenance-guarded path; the reset-required record refuses the wrong clear with the typed `ClearMismatch` and gates acquisition behind its declared `AaveReset` runbook), `refused_frames_end_before_pipeline_state_reads` (48 refused frames, zero pipeline leaks), plus the per-commit evidence-chain probe (deltas attach to committed frames, frames link parent-hash to parent-hash, the cursor is the last frame) run at every phase boundary |
| lifecycle/health/evidence-cap instruments and strategy-visible health-loss telemetry | `health_loss_telemetry_is_bounded_and_strategy_visible` — the `aave_health_loss` events carry only `HealthLossReason`'s closed label set (`paused`, `stopped`, `stale`, `recovering`, `catching_up`, `lagging`, `starting` observed), the cap instrument's pause pressure fired 3 times, and the lifecycles observed on the live record are exactly the machine's set |
| committed soak report with exact configuration, duration, counts, latency/resources, verdicts; no detached soak | [updater-durability-concurrent-soak](updater-durability-concurrent-soak.md); the run exits terminal in 61.823 s with a nonzero exit on any failed verdict and leaves no process behind |

What this soak does NOT claim is stated in the report: empty blocks above the
capture's cursor (production STATE scale, not production event volume — that is
`TZWSTD`'s real-window rehearsal), the pre-detection reorg window (a pinned unit
can still admit until the driver records its health loss), and the `AaveReset`
runbook beyond its fail-loud boundary.

## Milestone-two clause map (plan section 11.2)

Every section-11.2 clause to its executable evidence, at this tree. The soak
column names a verdict in [updater-durability-concurrent-soak](updater-durability-concurrent-soak.md);
the rest are named tests runnable through the lanes above.

| Section 11.2 clause | Evidence |
|---|---|
| Baseline below/at F0 through journal-free `catch_up` after a canonical Forward-anchor check; Forward>F0 → `ContinuousResetRequired` + Stopping→Stopped; valid continuous resume above the watermark; ColdBoot catch-up; empty-block progress; graceful stop/restart; reset produces usable ColdBoot state | `a_catch_up_reaches_its_baseline_and_preserves_the_run_identity`, `a_two_chunk_cold_boot_run_commits_only_the_range_end_triple_and_its_mirror`, `a_fresh_activation_is_a_cold_boot_the_live_run_advances`, `an_unknown_origin_requires_a_reset`, `a_reset_leaves_a_usable_cold_boot_triple`, `reset_reports_read_back_facts_and_seeds_the_cold_boot_substrate` (aave `run/{backfill,continuous}/tests`, `tests/aave_market_reset_module.rs`); the soak's startup classes (its first run baselines at F0 from the stored Forward anchor; its runs resume above the watermark) and its graceful stop/restart verdicts (`administrative_stop_is_terminal_and_blocks_new_work`, `updater_restart_supersedes_and_admits_again`) |
| `BackfillChunkTx` and `ContinuousChunkTx` produce identical delta streams and natural-key digests over the same range | `the_update_cassette_matches_its_committed_oracle_through_the_forward_driver` and the projection-equivalence suite (named above), plus the continuous arm of the same fixtures |
| Reorgs succeed at depths spanning checkpoint and finality boundaries, including an ancestor at an empty block | `a_reorg_while_idle_recovers_the_branch_and_continues_on_the_replacement` and the recovery suite (aave `run/continuous/tests/recovery.rs`); the soak's `reorg_recovery_restores_admission_on_the_replacement_branch` (a fork at the branch's own terminal block, base at the finalized watermark) |
| Reorg at or below the finalized watermark exits Stopping→Stopped with ResetRequired without moving state | soak `a_reorg_at_the_finalized_watermark_stops_typed_and_moves_nothing` (byte-identical state across the refused recovery) + `sync_stops_at_the_finalized_boundary_when_the_watermark_block_is_replaced` |
| Fault injection at relational apply, frame append, checkpoint capture, status update, and reaper rolls back coherently; fresh DB reads after pruning prove the retained linked-frame/contiguous-delta chain | `a_replay_fault_rolls_back_every_row_it_already_wrote`, `a_failed_recovery_transaction_is_retryable_and_moves_nothing`, `an_apply_that_moves_the_record_rolls_back_and_records_the_failure`, `a_fence_replacement_during_the_apply_rolls_back_every_write` (named above); the soak's per-phase evidence-chain probe (`refused_frames_end_before_pipeline_state_reads` family) |
| Long-running sync retains at most two checkpoints and bounded inline frames/deltas; no global anchor rows exist | soak `checkpoints_and_evidence_stay_bounded` (peak 2 checkpoints, 34 evidence rows) across 325 commits + 60 s sustained traffic; `every_recovery_acquires_headers_over_the_retained_window_never_the_lag`; the schema carries no global anchor table |
| Finality stall pauses before configured block/byte caps without unsafe pruning | `the_block_cap_admits_its_boundary_and_pauses_the_next_height`, `a_capped_run_resumes_the_same_block_under_a_fresh_finality`, `a_byte_capped_candidate_rolls_back_and_commits_once_finality_prunes_it`; the soak's cap-pause phase (15 real `EvidencePressure` pauses with the run's evidence untouched) |
| Checkpoint capture/write/restore/replay/prune, transient memory, and per-commit write amplification have committed production-market measurements; cadence/caps derived; the 12 s SLO validated or rejected | the [measurements](updater-durability-measurements.md) report (M2.6a + `TZWSTD` re-measurement: worst-case full-window recovery 2,615.620 ms, 4.6× inside the SLO) |
| A SIGKILLed writer fails RequireCurrent immediately through the fence probe even before the heartbeat timeout; probe/acquire interleaving produces no spurious permanent MarketHeld | soak `sigkill_free_fence_refuses_immediately_on_the_fence_probe` (6 ms-old heartbeat; the concurrent probe met the typed `MarketHeld` and never wedged) + `a_sigkilled_writer_fails_a_current_read_immediately_on_the_free_fence`, `a_sigkilled_writer_fails_startup_immediately_on_the_free_fence` |
| ContinuousChunkTx and reorg recovery commit `last_update_block/hash`, the exact branch cursor, frame/delta/checkpoint changes, and run status atomically; fault injection cannot separate numeric and exact progress | `the_chunk_commit_refuses_a_moved_marker_and_preserves_the_apply_refusal`, `an_apply_failure_rolls_back_every_exchange_and_registry_mirror`, `a_divergent_chunk_rolls_back_every_cursor_and_a_clean_retry_matches_the_golden`, `a_record_that_moved_under_the_reset_rolls_the_purge_back`; the soak's evidence-chain probe across every fault window |
| Three consecutive latest-valid/finalized-null cycles exit Following→Stopping→Stopped with FinalizedUnsupported; backfill does not promote a null within one invocation; provider exhaustion ends Stopped with `FinalizedObservationFailed`; transport failures retain Paused retry | soak `three_consecutive_finalized_null_rounds_stop_the_run_typed` (the terminal class, driven through the runner) + `finalized_null_pauses_and_a_canonical_pass_resumes_the_run` and `a_spent_observation_budget_pauses_and_a_canonical_pass_resumes_the_run` (the paused rounds) + `every_stop_reason_round_trips_with_its_disposition`, `finalized_support_failures_are_typed_unsupported`, `a_null_finalized_observation_is_a_failed_observation` |
| A mid-Following finalized/anchor observation failure enters Paused with capped retry and resumes Following/CatchingUp/Recovering by cursor state without a new RunId; backfill provider exhaustion exits Stopped after exactly five transport attempts | the soak's same-RunId resume arms (`recovery_back_to_following_without_a_new_run`, `finalized_null_pauses_and_a_canonical_pass_resumes_the_run`, `a_spent_observation_budget_pauses_and_a_canonical_pass_resumes_the_run` — each asserts the persisted run identity) + `RETRY_DELAY_MS`/strike-count pins in the lifecycle contract's tests |
| Active strategy bot plus continuous updater passes a concurrent soak: health loss blocks new work, pinned in-flight work coherent, pool Observe+live-feed unchanged, backup/WAL within declared bounds | the whole [soak report](updater-durability-concurrent-soak.md): `health_loss_blocks_new_work_and_keeps_the_pin`, `admitted_frames_anchor_on_their_own_pin`, `pool_only_frames_are_unchanged`, `wal_and_database_growth_stay_inside_declared_bounds`, `sustained_concurrent_traffic_stays_coherent` |
| Lifecycle/health/evidence-cap instruments and strategy-visible health-loss events exercised | soak `health_loss_telemetry_is_bounded_and_strategy_visible` + the observed-lifecycle set + the cap-instrument pauses |
| Default gates, `just test-fork`, and the concurrent soak pass | the gate ledger below |

## Explicitly out of scope (carried from the plan and this card)

- No event-volume production soak: the soak's blocks are empty over
  production-scale state; production event replay is the `TZWSTD`/bench lanes.
- No live-RPC fault injection (the fork lane is `just test-fork`); the soak's
  faults are deterministic on the scripted transport.
- The operator's `AaveReset` runbook is exercised only at its fail-loud
  boundary; its full purge/re-seed/cold-boot behavior is
  `aave_market_reset_module.rs` + `just aave-soak`.
- No Python/binding surface moved; no pool continuous sync (plan §12 unchanged).
- Final PM acceptance: `just test`, `just test-fork`, `just concurrent-soak`, and
  `just pre-push` passed; every epic task and `S5PQFM` are done.

## Foreign surfaces

`.ergo/` and `docs/architecture/adr-105-*` are untouched by this change; `GLOSSARY.md` and the
ADR vocabulary carry its terms. ADR-111, ADR-112, and the ADR index state **M1 and M2 accepted**
in the same change as this acceptance: both milestone scopes are complete, this document is their
evidence map, and epic `S5PQFM` is closed.
