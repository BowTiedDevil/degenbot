//! The frozen metric-name parity gate (ADR-083).
//!
//! `instruments.rs` is the one owner of the metric names, and those names are
//! COUPLED verbatim to Grafana dashboards and alert queries (e.g.
//! `degenbot_epoch_header_to_publish_seconds`). This gate pins the closed
//! name set bidirectionally against the construction calls in
//! `instruments.rs`: a rename in code without moving the dashboard + alert
//! consumers fails HERE — the same moment the developer is editing the
//! census, not a silent scrape regression.

#![expect(clippy::expect_used, reason = "test assertions fail loudly")]

use std::path::{Path, PathBuf};

/// The frozen `OTel` instrument names `instruments.rs` may construct. Add a
/// name ONLY in the same change that moves every dashboard/alert consumer
/// (see the PROMETHEUS NAME COUPLING notes on the fields).
const FROZEN_NAMES: &[&str] = &[
    "degenbot.backfills.executed",
    "degenbot.backrun.feed.connected",
    "degenbot.backrun.feed.dropped_ring",
    "degenbot.backrun.feed.frames",
    "degenbot.backrun.feed.reconnects",
    "degenbot.backrun.feed.rejected_chain_id",
    "degenbot.backrun.feed.rejected_parse",
    "degenbot.backrun.feed.seconds_since_event",
    "degenbot.backrun.frame.observed",
    "degenbot.block.header_to_first_log",
    "degenbot.block.header_to_solved",
    "degenbot.block.log_burst",
    "degenbot.block.settle_wait",
    "degenbot.blocks.observed",
    "degenbot.candidates.found",
    "degenbot.cgroup.throttled",
    "degenbot.delivery.admission_floored",
    "degenbot.delivery.admission_unpriced",
    "degenbot.delivery.holds_entered",
    "degenbot.delivery.holds_swept",
    "degenbot.delivery.slots_parked",
    "degenbot.delivery.verdicts",
    "degenbot.detached.applied",
    "degenbot.detached.in_flight",
    "degenbot.detached.leads_expired",
    "degenbot.detached.merge_panic",
    "degenbot.detached.send_failed",
    "degenbot.detached.shed",
    "degenbot.detached.stale_dropped",
    "degenbot.dispatch.gas_used",
    "degenbot.dispatch.gross_profit",
    "degenbot.dispatch.net_profit",
    "degenbot.dispatch.storage",
    "degenbot.engine.quarantined_pools",
    "degenbot.engine.registered_paths",
    "degenbot.epoch.header_to_publish",
    "degenbot.epoch.logs_applied",
    "degenbot.epoch.logs_block",
    "degenbot.epoch.logs_ignored",
    "degenbot.epoch.logs_received",
    "degenbot.epoch.logs_seen",
    "degenbot.epoch.stale_drops",
    "degenbot.errors",
    "degenbot.fleet.intake_backlog",
    "degenbot.fleet.profile",
    "degenbot.jit.code_bytes",
    "degenbot.jit.compile_duration",
    "degenbot.jit.compilations",
    "degenbot.jit.lookup",
    "degenbot.jit.resident_programs",
    "degenbot.late_log.admitted",
    "degenbot.log.decode",
    "degenbot.logs.applied",
    "degenbot.logs.apply_missed",
    "degenbot.logs.decoded",
    "degenbot.logs.received",
    "degenbot.logs.undecoded",
    "degenbot.monitor.outcomes",
    "degenbot.nonce.leases_swept",
    "degenbot.prefetch.batches",
    "degenbot.prefetch.derived",
    "degenbot.prefetch.learned",
    "degenbot.prefetch.requested",
    "degenbot.prefetch.seeded",
    "degenbot.prefetch.skipped",
    "degenbot.process.rss",
    "degenbot.pump.seconds_since_apply",
    "degenbot.pump.seconds_since_header",
    "degenbot.quiesce.window_ms",
    "degenbot.registration.skips",
    "degenbot.reorg.depth_blocks",
    "degenbot.reorg.recovery_dropped",
    "degenbot.reorg.unwound_pools",
    "degenbot.reorg.windows",
    "degenbot.selection.all_targets_declined",
    "degenbot.sim.degrades",
    "degenbot.sim.error_reason",
    "degenbot.simulate.duration",
    "degenbot.simulate.verdicts",
    "degenbot.solve.duration",
    "degenbot.solve.gate_duration",
    "degenbot.solve.mutex_hold",
    "degenbot.solve.path_duration",
    "degenbot.solver.clamps",
    "degenbot.solver.clamp_misaligned",
    "degenbot.solver.walk_memo_cache_plays",
    "degenbot.solver.walk_memo_hits",
    "degenbot.solver.walk_memo_negative_entries",
    "degenbot.solver.walk_memo_negatives_played",
    "degenbot.solver.walk_memo_probes",
    "degenbot.solves.executed",
    "degenbot.stage.publish_cycle",
    "degenbot.stage.rewind",
    "degenbot.stage.rewind_duration",
    "degenbot.stage.streaming_age",
    "degenbot.state.apply",
    "degenbot.state.head_lag_blocks",
    "degenbot.state_lock.hold",
    "degenbot.state_lock.wait",
    "degenbot.submission.access_list_fallback",
    "degenbot.submit.latency",
    "degenbot.submit.outcomes",
    "degenbot.updater.rpc_round_trips",
    "degenbot.updater.stage.duration",
    "degenbot.updater.write_lock_hold",
    "degenbot.updater.write_lock_hold_last",
    "degenbot.worker.census",
    "degenbot.ws.logs.seen",
];

fn instruments_source() -> String {
    let path = Path::new(env!("CARGO_MANIFEST_DIR")).join("src/instruments.rs");
    #[expect(clippy::expect_used)] // the census module's source is part of the crate
    std::fs::read_to_string(path).expect("instruments.rs is readable")
}

/// Every instrument constructed in `instruments.rs` is in the frozen set.
/// live-invariant gate (ADR-087 D2): watches every instrument name the live `instruments.rs` constructs against the frozen census; not tripwire precedent.
#[test]
fn every_constructed_name_is_frozen() {
    let source = instruments_source();
    let mut constructed: Vec<&str> = Vec::new();
    for ctor in [
        "f64_histogram(\"",
        "u64_counter(\"",
        "f64_gauge(\"",
        "u64_gauge(\"",
        "u64_histogram(\"",
    ] {
        let mut rest = source.as_str();
        while let Some(idx) = rest.find(ctor) {
            let after = &rest[idx + ctor.len()..];
            if let Some(end) = after.find('"') {
                constructed.push(&after[..end]);
                rest = &after[end..];
            } else {
                break;
            }
        }
    }
    let mut unnamed: Vec<&str> = constructed
        .iter()
        .copied()
        .filter(|name| !FROZEN_NAMES.contains(name))
        .collect();
    unnamed.sort_unstable();
    unnamed.dedup();
    assert!(
        unnamed.is_empty(),
        "instrument names constructed but not frozen (move the dashboard + \n  alert consumers in the SAME change): {unnamed:?}"
    );
}

/// Every frozen name is actually constructed — a stale frozen row is a lie
/// about the census (and a dashboard querying a retired metric).
/// live-invariant gate (ADR-087 D2): watches every frozen metric name against the constructors live in `instruments.rs`; not tripwire precedent.
#[test]
fn every_frozen_name_is_constructed() {
    let source = instruments_source();
    let missing: Vec<&str> = FROZEN_NAMES
        .iter()
        .copied()
        .filter(|name| !source.contains(&format!("\"{name}\"")))
        .collect();
    assert!(
        missing.is_empty(),
        "frozen names no longer constructed (retire the row AND its dashboard \n  consumers): {missing:?}"
    );
}
// ---------------------------------------------------------------------------
// Producer parity: a counter that renders a zero must name where it can stop
// being zero.
//
// The zero-init block in `instruments.rs` makes every counter it touches render
// an explicit `0` before it ever fires, so a scraped `0` reads as "the
// production arm did not happen". That promise breaks the moment the arm goes
// away: the series keeps rendering a healthy zero it never measured. ADR-087
// retires the instrument with the arm, and this gate is the tripwire on any
// survivor.
// ---------------------------------------------------------------------------

/// The workspace `rust/` root — the tree that holds the `[workspace]` table.
fn workspace_root() -> PathBuf {
    let mut dir = Path::new(env!("CARGO_MANIFEST_DIR"));
    loop {
        let manifest = dir.join("Cargo.toml");
        if let Ok(text) = std::fs::read_to_string(&manifest) {
            if text.contains("[workspace]") {
                return dir.to_path_buf();
            }
        }
        dir = dir
            .parent()
            .expect("the workspace root sits above the bot crate");
    }
}

/// Every production `*.rs` source in the workspace: test targets, benches, and
/// `#[cfg(test)]` items are excluded, so what remains is code that can run in
/// a shipped binary. `instruments.rs`/`census.rs` are excluded too — they
/// define the doors this gate is checking, they are not emit sites.
fn production_sources() -> Vec<(PathBuf, String)> {
    let root = workspace_root();
    let mut files = Vec::new();
    for top in ["crates", "tools", "examples"] {
        let dir = root.join(top);
        if dir.is_dir() {
            collect_sources(&dir, &root, &mut files);
        }
    }
    files
}

fn collect_sources(dir: &Path, root: &Path, out: &mut Vec<(PathBuf, String)>) {
    let Ok(entries) = std::fs::read_dir(dir) else {
        return;
    };
    for entry in entries.flatten() {
        let path = entry.path();
        if path.is_dir() {
            let name = path
                .file_name()
                .and_then(|n| n.to_str())
                .unwrap_or_default();
            if matches!(name, "target" | "tests" | "benches" | "node_modules") {
                continue;
            }
            collect_sources(&path, root, out);
            continue;
        }
        if path.extension().and_then(|e| e.to_str()) != Some("rs") {
            continue;
        }
        let relative = path.strip_prefix(root).unwrap_or(&path).to_string_lossy();
        if relative.ends_with("degenbot-bot/src/instruments.rs")
            || relative.ends_with("degenbot-bot/src/census.rs")
        {
            continue;
        }
        if let Ok(text) = std::fs::read_to_string(&path) {
            out.push((path, without_test_items(&text)));
        }
    }
}

/// Drop every `#[cfg(test)]` item (module or function) from a source, so a
/// test-only call site cannot pass for a production emit site.
fn without_test_items(source: &str) -> String {
    let mut out = String::with_capacity(source.len());
    let mut rest = source;
    while let Some(idx) = rest.find("#[cfg(test)]") {
        out.push_str(&rest[..idx]);
        let after = &rest[idx..];
        match gated_item_len(after) {
            Some(len) => rest = &after[len..],
            None => rest = &after["#[cfg(test)]".len()..],
        }
    }
    out.push_str(rest);
    out
}

/// Length of the item a `#[cfg(test)]` attribute gates, when the gated item is
/// a block (`mod tests { .. }`, `fn helper() { .. }`). `None` for a gated
/// statement, whose block belongs to the surrounding production code.
fn gated_item_len(attribute: &str) -> Option<usize> {
    let open = attribute.find('{')?;
    let head = &attribute[..open];
    if !(head.contains("mod ") || head.contains("fn ") || head.contains("impl ")) {
        return None;
    }
    let mut depth = 0_i32;
    for (offset, ch) in attribute[open..].char_indices() {
        match ch {
            '{' => depth += 1,
            '}' => {
                depth -= 1;
                if depth == 0 {
                    return Some(open + offset + 1);
                }
            }
            _ => {}
        }
    }
    None
}

/// The body of the block opening at the first `{` at or after `from`.
fn block_body(source: &str, from: usize) -> &str {
    let open = from + source[from..].find('{').expect("the item has a body");
    let mut depth = 0_i32;
    for (offset, ch) in source[open..].char_indices() {
        match ch {
            '{' => depth += 1,
            '}' => {
                depth -= 1;
                if depth == 0 {
                    return &source[open + 1..open + offset];
                }
            }
            _ => {}
        }
    }
    &source[open + 1..]
}

/// `(field, dotted instrument name)` for every instrument `instruments.rs`
/// constructs.
fn instrument_pairs(source: &str) -> Vec<(String, String)> {
    let mut pairs = Vec::new();
    let lines: Vec<&str> = source.lines().collect();
    for (index, line) in lines.iter().enumerate() {
        let Some(field) = line.trim().strip_suffix(": meter") else {
            continue;
        };
        for follow in lines.iter().skip(index + 1).take(3) {
            let trimmed = follow.trim_start();
            let Some(after) = trimmed.strip_prefix('.') else {
                continue;
            };
            let Some((_, quoted)) = after.split_once("(\"") else {
                continue;
            };
            let Some(end) = quoted.find('"') else {
                continue;
            };
            pairs.push((field.trim().to_owned(), quoted[..end].to_owned()));
            break;
        }
    }
    pairs
}

/// The counters `instruments.rs` zero-initializes (the ones that render a `0`
/// before they ever fire).
fn zero_initialized_fields(source: &str) -> Vec<String> {
    source
        .lines()
        .filter_map(|line| {
            let rest = line.trim_start().strip_prefix("instruments.")?;
            let (field, call) = rest.split_once(".add(0, &[]);")?;
            if call.is_empty() {
                Some(field.to_owned())
            } else {
                None
            }
        })
        .collect()
}

/// `method -> fields` for every method that writes an instrument.
fn emitters(source: &str) -> Vec<(String, Vec<String>)> {
    let mut out = Vec::new();
    let mut cursor = 0;
    while let Some(found) = source[cursor..].find("    pub fn ") {
        let start = cursor + found + "    pub fn ".len();
        let Some(name_end) = source[start..].find('(') else {
            break;
        };
        let name = source[start..start + name_end].to_owned();
        let body = block_body(source, start + name_end);
        let mut fields = Vec::new();
        let mut inner = 0;
        while let Some(hit) = body[inner..].find("self.") {
            let at = inner + hit + "self.".len();
            let tail = &body[at..];
            let end = tail
                .find(|c: char| !c.is_alphanumeric() && c != '_')
                .unwrap_or(tail.len());
            if tail[end..].trim_start().starts_with('.') {
                fields.push(tail[..end].to_owned());
            }
            inner = at + end;
        }
        out.push((name, fields));
        cursor = start + name_end;
    }
    out
}

/// `CensusEvent variant -> dispatching instrument method` for the census's one
/// door (`PipelineInstruments::apply`).
fn census_arms(source: &str) -> Vec<(String, String)> {
    let door = source.find("fn apply(").expect("the census door exists");
    let body = block_body(source, door);
    let mut out = Vec::new();
    let mut cursor = 0;
    while let Some(found) = body[cursor..].find("CensusEvent::") {
        let start = cursor + found + "CensusEvent::".len();
        let tail = &body[start..];
        let variant_end = tail
            .find(|c: char| !c.is_alphanumeric())
            .unwrap_or(tail.len());
        let variant = &tail[..variant_end];
        cursor = start + variant_end;
        let Some(window) = body.get(cursor..cursor + 400) else {
            continue;
        };
        let Some(arm) = window.find("self.") else {
            continue;
        };
        let method_tail = &window[arm + "self.".len()..];
        let method_end = method_tail
            .find(|c: char| !c.is_alphanumeric() && c != '_')
            .unwrap_or(method_tail.len());
        if method_tail[method_end..].starts_with('(') {
            out.push((variant.to_owned(), method_tail[..method_end].to_owned()));
        }
    }
    out
}

/// live-invariant gate (ADR-087 D2): every counter that renders a zero before
/// it fires names a production emit site — the arm that can move it off zero.
/// Retire the instrument with its arm, or wire the replacement arm; a survivor
/// renders health nobody measured.
#[test]
fn every_counter_that_renders_a_zero_has_a_production_emit_site() {
    let source = instruments_source();
    let pairs = instrument_pairs(&source);
    let zero_initialized = zero_initialized_fields(&source);
    assert!(
        !pairs.is_empty() && !zero_initialized.is_empty(),
        "the producer gate parsed no instruments — its source shape moved"
    );
    let emitters = emitters(&source);
    let arms = census_arms(&source);
    let sources = production_sources();

    let mut unproduced: Vec<String> = Vec::new();
    for field in &zero_initialized {
        let Some((_, name)) = pairs.iter().find(|(parsed, _)| parsed == field) else {
            unproduced.push(format!("{field} (no constructed instrument)"));
            continue;
        };
        let methods: Vec<&str> = emitters
            .iter()
            .filter(|(_, fields)| fields.contains(field))
            .map(|(method, _)| method.as_str())
            .collect();
        let produced = methods.iter().any(|method| {
            let direct = sources
                .iter()
                .any(|(_, text)| text.contains(&format!(".{method}(")));
            let via_census = arms
                .iter()
                .filter(|(_, arm)| arm == method)
                .any(|(variant, _)| {
                    sources
                        .iter()
                        .any(|(_, text)| text.contains(&format!("CensusEvent::{variant}")))
                });
            direct || via_census
        });
        if !produced {
            unproduced.push(format!("{name} ({methods:?})"));
        }
    }
    assert!(
        unproduced.is_empty(),
        "counters render a 0 that can never move off it — no production emit site \
         reaches them (retire the instrument with its arm, per ADR-087): {unproduced:#?}"
    );
}
// ---------------------------------------------------------------------------
// Panel parity: every Grafana query resolves to a series this crate renders.
//
// The module doc above says the names are coupled verbatim to the dashboards and
// alerts, and until this gate the coupling was a comment: the census tests pin
// which names exist, not which names the PANELS query. A rename therefore moved
// the crate and left the dashboard querying a series no scrape can produce — an
// empty panel and an alert that cannot fire, both silent.
//
// The scan reads QUERY EXPRESSIONS only ("expr" in the dashboard JSON, expr: in
// the alerting YAML). Description and history text is prose: retirement notes
// name series that are deliberately gone, and scanning them would fail the gate
// for telling the truth. `the_query_scanner_reads_expressions_and_not_notes`
// pins that distinction against a retired name still named in the files.
// ---------------------------------------------------------------------------

/// The unit suffixes `opentelemetry-prometheus` (0.33.1, `src/utils.rs`
/// `get_prom_units`) spells into a rendered series name, transcribed so the gate
/// can predict the exported name without building an exporter per instrument.
///
/// A unit OUTSIDE this table is dropped rather than appended, which is why
/// `degenbot.profit.realized` (unit `wei`) renders as
/// `degenbot_profit_realized_total`: `wei` is not a UCUM unit.
/// `an_unmatched_unit_is_dropped_from_the_rendered_name` pins that with the
/// exporter itself rather than with this transcription.
const UNIT_SUFFIXES: &[(&str, &str)] = &[
    ("d", "days"),
    ("h", "hours"),
    ("min", "minutes"),
    ("s", "seconds"),
    ("ms", "milliseconds"),
    ("us", "microseconds"),
    ("ns", "nanoseconds"),
    ("By", "bytes"),
    ("KiBy", "kibibytes"),
    ("MiBy", "mebibytes"),
    ("GiBy", "gibibytes"),
    ("TiBy", "tibibytes"),
    ("KBy", "kilobytes"),
    ("MBy", "megabytes"),
    ("GBy", "gigabytes"),
    ("TBy", "terabytes"),
    ("B", "bytes"),
    ("KB", "kilobytes"),
    ("MB", "megabytes"),
    ("GB", "gigabytes"),
    ("TB", "terabytes"),
    ("m", "meters"),
    ("V", "volts"),
    ("A", "amperes"),
    ("J", "joules"),
    ("W", "watts"),
    ("g", "grams"),
    ("Cel", "celsius"),
    ("Hz", "hertz"),
    ("1", "ratio"),
    ("%", "percent"),
];

/// The instrument kinds the constructors name, which decide the sample suffixes
/// Prometheus renders.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Shape {
    /// Renders `<family>_total`.
    Counter,
    /// Renders `<family>`.
    Gauge,
    /// Renders `<family>_{bucket,count,sum}`.
    Histogram,
}

/// One instrument as `instruments.rs` constructs it.
struct Constructed {
    name: String,
    shape: Shape,
    unit: Option<String>,
}

/// Every instrument the census constructs, with the unit its builder chain sets.
fn constructed_instruments(source: &str) -> Vec<Constructed> {
    const CTORS: &[(&str, Shape)] = &[
        ("f64_counter(\"", Shape::Counter),
        ("u64_counter(\"", Shape::Counter),
        ("f64_gauge(\"", Shape::Gauge),
        ("u64_gauge(\"", Shape::Gauge),
        ("f64_histogram(\"", Shape::Histogram),
        ("u64_histogram(\"", Shape::Histogram),
    ];
    let mut out = Vec::new();
    for (ctor, shape) in CTORS {
        let mut rest = source;
        while let Some(idx) = rest.find(ctor) {
            let after = &rest[idx + ctor.len()..];
            let Some(name_end) = after.find('"') else {
                break;
            };
            let chain_end = after.find(".build()").unwrap_or(after.len());
            let chain = &after[name_end..chain_end];
            let unit = chain.find(".with_unit(\"").and_then(|unit_at| {
                let tail = &chain[unit_at + ".with_unit(\"".len()..];
                tail.find('"').map(|end| tail[..end].to_string())
            });
            out.push(Constructed {
                name: after[..name_end].to_string(),
                shape: *shape,
                unit,
            });
            rest = &after[name_end..];
        }
    }
    out
}

/// The `OTel` name as Prometheus spells it: every dot a label-safe underscore.
fn sanitized(name: &str) -> String {
    name.replace('.', "_")
}

/// The series one instrument renders, by the exporter's own naming rules.
fn rendered_series(instruments: &[Constructed]) -> std::collections::BTreeSet<String> {
    let mut out = std::collections::BTreeSet::new();
    for instrument in instruments {
        let mut family = sanitized(&instrument.name);
        if let Some(suffix) = instrument
            .unit
            .as_deref()
            .and_then(|unit| UNIT_SUFFIXES.iter().find(|(u, _)| *u == unit))
            .map(|(_, suffix)| *suffix)
        {
            family.push('_');
            family.push_str(suffix);
        }
        match instrument.shape {
            Shape::Counter => {
                out.insert(format!("{family}_total"));
            }
            Shape::Gauge => {
                out.insert(family);
            }
            Shape::Histogram => {
                for sample in ["bucket", "count", "sum"] {
                    out.insert(format!("{family}_{sample}"));
                }
            }
        }
    }
    out
}

/// The bot's series the panels are checked against: the census' instruments
/// unioned with the metric module's own registrations. `degenbot.metric_series`
/// is installed by `metrics.rs`, not `instruments.rs`, so a census-only resolver
/// reports it as a dangling panel query.
fn registered_series() -> std::collections::BTreeSet<String> {
    let manifest = Path::new(env!("CARGO_MANIFEST_DIR"));
    let census = std::fs::read_to_string(manifest.join("src/instruments.rs"))
        .expect("instruments.rs is readable");
    let mut series = rendered_series(&constructed_instruments(&census));

    let metrics =
        std::fs::read_to_string(manifest.join("src/metrics.rs")).expect("metrics.rs is readable");
    for ctor in ["u64_observable_gauge(\"", "f64_observable_gauge(\""] {
        let mut rest = metrics.as_str();
        while let Some(idx) = rest.find(ctor) {
            let after = &rest[idx + ctor.len()..];
            let Some(end) = after.find('"') else {
                break;
            };
            series.insert(sanitized(&after[..end]));
            rest = &after[end..];
        }
    }
    series
}

/// Every panel and alert file under `grafana/`, walking the provisioning
/// subtrees.
fn grafana_files() -> Vec<PathBuf> {
    let grafana = workspace_root()
        .parent()
        .expect("the repo root sits above rust/")
        .join("grafana");
    let mut files = Vec::new();
    collect_grafana(&grafana, &mut files);
    files.sort();
    files
}

fn collect_grafana(dir: &Path, out: &mut Vec<PathBuf>) {
    let Ok(entries) = std::fs::read_dir(dir) else {
        return;
    };
    for entry in entries.flatten() {
        let path = entry.path();
        if path.is_dir() {
            collect_grafana(&path, out);
            continue;
        }
        if matches!(
            path.extension().and_then(|e| e.to_str()),
            Some("json" | "yml" | "yaml")
        ) {
            out.push(path);
        }
    }
}

/// Every query expression the committed panels and alerts carry, with the file
/// it came from. Descriptions and annotations are never read.
fn query_expressions() -> Vec<(String, String)> {
    let mut out = Vec::new();
    for path in grafana_files() {
        let Ok(text) = std::fs::read_to_string(&path) else {
            continue;
        };
        let label = path.to_string_lossy().to_string();
        let found = if path.extension().and_then(|e| e.to_str()) == Some("json") {
            json_expressions(&text)
        } else {
            yaml_expressions(&text)
        };
        out.extend(found.into_iter().map(|expr| (label.clone(), expr)));
    }
    out
}

/// The `"expr": "..."` values of a dashboard JSON.
fn json_expressions(text: &str) -> Vec<String> {
    let mut out = Vec::new();
    let mut rest = text;
    while let Some(idx) = rest.find("\"expr\"") {
        let after = &rest[idx + "\"expr\"".len()..];
        let Some(value) = after.trim_start().strip_prefix(':') else {
            rest = after;
            continue;
        };
        let Some(after_quote) = value.trim_start().strip_prefix('"') else {
            rest = after;
            continue;
        };
        let mut value = String::new();
        let mut chars = after_quote.char_indices();
        let mut consumed = after_quote.len();
        while let Some((at, ch)) = chars.next() {
            match ch {
                '\\' => {
                    if let Some((_, escaped)) = chars.next() {
                        value.push(escaped);
                    }
                }
                '"' => {
                    consumed = at + 1;
                    break;
                }
                other => value.push(other),
            }
        }
        out.push(value);
        rest = &after_quote[consumed..];
    }
    out
}

/// The `expr:` values of an alerting YAML, block scalars included.
fn yaml_expressions(text: &str) -> Vec<String> {
    let mut out = Vec::new();
    let lines: Vec<&str> = text.lines().collect();
    let mut index = 0;
    while index < lines.len() {
        let line = lines[index];
        let indent = line.len() - line.trim_start().len();
        let Some(value) = line.trim_start().strip_prefix("expr:") else {
            index += 1;
            continue;
        };
        let value = value.trim();
        index += 1;
        if value.is_empty() || value.starts_with('>') || value.starts_with('|') {
            let mut block = Vec::new();
            while index < lines.len() {
                let next = lines[index];
                let next_indent = next.len() - next.trim_start().len();
                if !next.trim().is_empty() && next_indent <= indent {
                    break;
                }
                block.push(next.trim());
                index += 1;
            }
            out.push(block.join(" "));
            continue;
        }
        out.push(value.to_string());
    }
    out
}

/// The `degenbot_`-prefixed identifiers an expression mentions.
fn degenbot_tokens(expression: &str) -> Vec<&str> {
    let mut out = Vec::new();
    let mut rest = expression;
    while let Some(idx) = rest.find("degenbot_") {
        let tail = &rest[idx..];
        let end = tail
            .find(|ch: char| !(ch.is_ascii_alphanumeric() || ch == '_'))
            .unwrap_or(tail.len());
        out.push(&tail[..end]);
        rest = &tail[end..];
    }
    out
}

/// Every query token that resolves to no rendered series, with its expression.
fn dangling_queries(
    registered: &std::collections::BTreeSet<String>,
    expressions: &[(String, String)],
) -> Vec<String> {
    let mut dangling: Vec<String> = Vec::new();
    for (path, expression) in expressions {
        for token in degenbot_tokens(expression) {
            if !registered.contains(token) {
                dangling.push(format!("{path}: `{token}` in expr `{expression}`"));
            }
        }
    }
    dangling.sort();
    dangling.dedup();
    dangling
}

/// Every panel and alert query resolves to a series this crate renders, so a
/// rename in the census without moving the consumers fails here: the moment the
/// name changes, not as a silently empty panel.
#[test]
fn every_panel_query_resolves_to_a_rendered_series() {
    let registered = registered_series();
    let expressions = query_expressions();
    assert!(
        expressions.len() >= 20,
        "the scanner must read the committed dashboards and alerts; it read {} expressions",
        expressions.len()
    );
    let tokens: usize = expressions
        .iter()
        .map(|(_, expression)| degenbot_tokens(expression).len())
        .sum();
    assert!(
        tokens >= 100,
        "the query scan must cover the panels' series references; it saw {tokens}"
    );

    let dangling = dangling_queries(&registered, &expressions);
    assert!(
        dangling.is_empty(),
        "panel/alert queries name series this crate never renders (an empty panel \
         and an alert that can never fire):\n{}",
        dangling.join("\n")
    );
}

/// The resolver detects an unrendered name and accepts a rendered one — a probe
/// on the gate itself, so a matcher that resolves everything cannot pass the
/// panels it is supposed to check.
#[test]
fn a_query_naming_an_unrendered_series_is_reported() {
    let registered = registered_series();
    let unrendered = "rate(degenbot_not_a_series_total[5m])";
    let probe = vec![("probe.json".to_string(), unrendered.to_string())];
    let dangling = dangling_queries(&registered, &probe);
    assert_eq!(
        dangling.len(),
        1,
        "the unrendered token must be reported: {dangling:?}"
    );
    assert_eq!(
        dangling[0],
        format!("probe.json: `degenbot_not_a_series_total` in expr `{unrendered}`")
    );

    let rendered = vec![(
        "probe.json".to_string(),
        "degenbot_blocks_observed_total".to_string(),
    )];
    assert!(
        dangling_queries(&registered, &rendered).is_empty(),
        "a rendered series resolves"
    );
}

/// The scan reads query expressions, never description text: a retirement note
/// that names a deliberately-absent series stays truthful and must not fail the
/// gate.
#[test]
fn the_query_scanner_reads_expressions_and_not_notes() {
    const RETIRED: &str = "degenbot_drain_queue_depth";
    let mut notes = 0;
    for path in grafana_files() {
        let Ok(text) = std::fs::read_to_string(&path) else {
            continue;
        };
        if !text.contains(RETIRED) {
            continue;
        }
        notes += 1;
        let expressions = if path.extension().and_then(|e| e.to_str()) == Some("json") {
            json_expressions(&text)
        } else {
            yaml_expressions(&text)
        };
        assert!(
            !expressions.iter().any(|expr| expr.contains(RETIRED)),
            "{} queries the retired series {RETIRED} — a note may name it, a query may not",
            path.display()
        );
    }
    assert!(
        notes > 0,
        "the retired-series note this test pins has moved; point RETIRED at a live note"
    );
}

/// The transcription this gate resolves names with is checked against the
/// exporter for the one unit the census uses that is not UCUM: `wei` is dropped,
/// so `degenbot.profit.realized` renders as `degenbot_profit_realized_total`
/// and the committed panels are right to query it.
#[cfg(feature = "otel")]
#[expect(clippy::expect_used)] // otel-gated: fires only under --features otel
#[test]
fn an_unmatched_unit_is_dropped_from_the_rendered_name() {
    use degenbot_bot::metrics::{build_prometheus_provider, render};
    use opentelemetry::metrics::MeterProvider as _;

    let (provider, registry) = build_prometheus_provider().expect("build provider");
    let meter = provider.meter("degenbot-bot");
    let wei = meter
        .f64_counter("degenbot.probe.wei_unit")
        .with_unit("wei")
        .build();
    wei.add(1.0, &[]);
    let seconds = meter
        .f64_counter("degenbot.probe.seconds_unit")
        .with_unit("s")
        .build();
    seconds.add(1.0, &[]);

    let text = render(&registry);
    assert!(
        text.contains("degenbot_probe_wei_unit_total"),
        "an unmatched unit is dropped from the rendered name:\n{text}"
    );
    assert!(
        !text.contains("degenbot_probe_wei_unit_wei_total"),
        "the unmatched unit must not be appended:\n{text}"
    );
    assert!(
        text.contains("degenbot_probe_seconds_unit_seconds_total"),
        "a UCUM unit IS appended, which is why the table stays:\n{text}"
    );
}
