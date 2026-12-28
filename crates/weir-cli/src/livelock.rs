// SPDX-License-Identifier: Apache-2.0
//! Bounded livelock and compaction-thrash detector (arXiv:2612.29384).
//!
//! Tracks repeated `(tool, args_hash)` signatures and compaction frequency per
//! hashed session across a sliding turn window, tripping a bounded circuit-
//! breaker and emitting JSON guard receipts compatible with Artesian
//! `telemetry_v2` / `HookGovernor`.

use anyhow::Result;
use clap::{Args, Subcommand};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::time::{Instant, SystemTime, UNIX_EPOCH};

use crate::config::{self, Livelock};

const MAX_SESSIONS: usize = 32;
const DEFAULT_CALL_TOKENS: u64 = 1200;

#[derive(Args)]
pub struct LivelockArgs {
    #[command(subcommand)]
    command: LivelockCommand,
}

#[derive(Subcommand)]
enum LivelockCommand {
    /// Evaluate a tool call or compaction event against the circuit-breaker
    Check {
        /// Tool name (required unless --compaction is set)
        #[arg(long, default_value = "compact")]
        tool: String,
        /// Tool input JSON string (hashed; raw arguments are never persisted)
        #[arg(long, default_value = "{}")]
        args: String,
        /// Session identifier (hashed; raw identifier is never persisted)
        #[arg(long, default_value = "default")]
        session: String,
        /// Record a compaction event instead of a tool call
        #[arg(long)]
        compaction: bool,
        /// Harness label recorded in the guard receipt
        #[arg(long, default_value = "weir")]
        harness: String,
        /// Override state file path
        #[arg(long)]
        state: Option<PathBuf>,
        /// Override JSONL receipt log path
        #[arg(long)]
        receipt_log: Option<PathBuf>,
        /// Emit full JSON decision and receipt
        #[arg(long)]
        json: bool,
    },
    /// Inspect persisted livelock state
    Status {
        /// Filter to a single session identifier (hashed before lookup)
        #[arg(long)]
        session: Option<String>,
        /// Override state file path
        #[arg(long)]
        state: Option<PathBuf>,
        /// Emit JSON instead of plain text
        #[arg(long)]
        json: bool,
    },
    /// Clear persisted livelock state for one session or all sessions
    Reset {
        /// Clear only this session identifier (hashed before lookup)
        #[arg(long)]
        session: Option<String>,
        /// Override state file path
        #[arg(long)]
        state: Option<PathBuf>,
    },
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Decision {
    Allow,
    Warn,
    Break,
    Noop,
}

/// Artesian `telemetry_v2` / `HookGovernor`-compatible JSON guard receipt.
/// Contains zero raw session UUIDs or tool arguments.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct GuardReceipt {
    pub ts: String,
    pub op: String,
    pub kind: String,
    pub collection: String,
    pub harness: String,
    pub session_hash: String,
    pub returned_tokens: u64,
    pub corpus_baseline_tokens: u64,
    pub saved_tokens: u64,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub hook_latency_ms: Option<u64>,
    pub source: &'static str,
    pub decision: Decision,
    pub rule: &'static str,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub signature_hash: Option<String>,
    pub repeat_count: u32,
    pub compaction_count: u32,
    pub suppressed: bool,
    pub reason: String,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
struct TurnSig {
    turn: u64,
    sig: String,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
struct SessionState {
    turn: u64,
    recent_calls: Vec<TurnSig>,
    compaction_turns: Vec<u64>,
    trips: u64,
    suppressed_calls: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    last_reason: Option<String>,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct LivelockState {
    sessions: BTreeMap<String, SessionState>,
}

#[optimize(speed)]
fn fnv1a_64(bytes: &[u8]) -> u64 {
    let mut hash: u64 = 0xcbf2_9ce4_8422_2325;
    for &b in bytes {
        hash ^= u64::from(b);
        hash = hash.wrapping_mul(0x0100_0000_01b3);
    }
    hash
}

#[optimize(speed)]
pub fn hash_args(tool: &str, args: &Value) -> String {
    let canonical = canonicalize(args);
    let encoded = serde_json::to_string(&canonical).unwrap_or_default();
    let mut buf = Vec::with_capacity(tool.len() + 1 + encoded.len());
    buf.extend_from_slice(tool.as_bytes());
    buf.push(0);
    buf.extend_from_slice(encoded.as_bytes());
    format!("{:016x}", fnv1a_64(&buf))
}

#[optimize(speed)]
pub fn hash_session(session_id: &str) -> String {
    format!("{:016x}", fnv1a_64(session_id.as_bytes()))
}

fn canonicalize(v: &Value) -> Value {
    match v {
        Value::Object(map) => {
            let sorted: BTreeMap<String, Value> = map
                .iter()
                .map(|(k, val)| (k.clone(), canonicalize(val)))
                .collect();
            let mut out = serde_json::Map::with_capacity(sorted.len());
            for (k, val) in sorted {
                out.insert(k, val);
            }
            Value::Object(out)
        }
        Value::Array(items) => Value::Array(items.iter().map(canonicalize).collect()),
        other => other.clone(),
    }
}

/// Format current UTC time as RFC 3339 without external date crates.
fn now_rfc3339() -> String {
    let secs = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0);
    format_unix_rfc3339(secs)
}

fn format_unix_rfc3339(secs: u64) -> String {
    let days = (secs / 86_400) as i64;
    let rem = secs % 86_400;
    let hour = rem / 3_600;
    let minute = (rem % 3_600) / 60;
    let second = rem % 60;
    // Howard Hinnant's civil-from-days algorithm.
    let z = days + 719_468;
    let era = z.div_euclid(146_097);
    let doe = z.rem_euclid(146_097) as u64;
    let yoe = (doe - doe / 1_460 + doe / 36_524 - doe / 146_096) / 365;
    let y = yoe as i64 + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = doy - (153 * mp + 2) / 5 + 1;
    let m = if mp < 10 { mp + 3 } else { mp - 9 };
    let year = if m <= 2 { y + 1 } else { y };
    format!("{year:04}-{m:02}-{d:02}T{hour:02}:{minute:02}:{second:02}Z")
}

fn default_dir() -> PathBuf {
    if let Some(dir) = std::env::var_os("ARTESIAN_STATE_DIR")
        && !dir.is_empty()
    {
        return PathBuf::from(dir);
    }
    if let Some(dir) = std::env::var_os("XDG_STATE_HOME")
        && !dir.is_empty()
    {
        return PathBuf::from(dir).join("artesian");
    }
    std::env::var_os("HOME")
        .map(PathBuf::from)
        .unwrap_or_default()
        .join(".weir")
}

pub fn default_state_path() -> PathBuf {
    default_dir().join("weir-livelock.json")
}

pub fn default_receipt_path(cfg: &Livelock) -> PathBuf {
    cfg.receipt_log
        .as_ref()
        .map(PathBuf::from)
        .unwrap_or_else(|| default_dir().join("weir-livelock-receipts.jsonl"))
}

pub fn load_state(path: &Path) -> LivelockState {
    std::fs::read_to_string(path)
        .ok()
        .and_then(|s| serde_json::from_str(&s).ok())
        .unwrap_or_default()
}

pub fn save_state(path: &Path, state: &LivelockState) {
    if let Some(parent) = path.parent() {
        let _ = std::fs::create_dir_all(parent);
    }
    if let Ok(encoded) = serde_json::to_string(state) {
        let _ = std::fs::write(path, encoded);
    }
}

pub fn append_receipt(path: &Path, receipt: &GuardReceipt) {
    use std::io::Write;
    if let Some(parent) = path.parent() {
        let _ = std::fs::create_dir_all(parent);
    }
    if let Ok(mut f) = std::fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(path)
        && let Ok(line) = serde_json::to_string(receipt)
    {
        let _ = writeln!(f, "{line}");
    }
}

fn bound_sessions(state: &mut LivelockState) {
    while state.sessions.len() > MAX_SESSIONS {
        let oldest = state
            .sessions
            .iter()
            .min_by_key(|(_, s)| s.turn)
            .map(|(k, _)| k.clone());
        if let Some(k) = oldest {
            state.sessions.remove(&k);
        } else {
            break;
        }
    }
}

impl LivelockState {
    /// Evaluate a tool call signature `(tool, args)` against the bounded window.
    #[optimize(speed)]
    pub fn check_tool(
        &mut self,
        session_id: &str,
        tool: &str,
        args: &Value,
        harness: &str,
        cfg: &Livelock,
        est_tokens: u64,
    ) -> GuardReceipt {
        let start = Instant::now();
        let sess_hash = hash_session(session_id);
        let sig = hash_args(tool, args);
        let baseline = est_tokens.max(DEFAULT_CALL_TOKENS);

        if !cfg.enabled {
            return GuardReceipt {
                ts: now_rfc3339(),
                op: "hook.noop".into(),
                kind: "hook_noop".into(),
                collection: "weir-livelock".into(),
                harness: harness.into(),
                session_hash: sess_hash,
                returned_tokens: 0,
                corpus_baseline_tokens: baseline,
                saved_tokens: 0,
                hook_latency_ms: Some(start.elapsed().as_millis() as u64),
                source: "weir",
                decision: Decision::Noop,
                rule: "livelock_ok",
                signature_hash: Some(sig),
                repeat_count: 0,
                compaction_count: 0,
                suppressed: false,
                reason: "livelock detector disabled".into(),
            };
        }

        let session = self.sessions.entry(sess_hash.clone()).or_default();
        session.turn = session.turn.saturating_add(1);
        let window = cfg.window_turns.max(1) as u64;
        let min_turn = session.turn.saturating_sub(window);
        session.recent_calls.retain(|c| c.turn > min_turn);
        session.compaction_turns.retain(|&t| t > min_turn);
        session.recent_calls.push(TurnSig {
            turn: session.turn,
            sig: sig.clone(),
        });

        let repeat_count = session.recent_calls.iter().filter(|c| c.sig == sig).count() as u32;
        let compaction_count = session.compaction_turns.len() as u32;
        let threshold = cfg.max_repeated_calls.max(1);

        let (decision, op, kind, suppressed, saved_tokens, reason) = if repeat_count > threshold {
            session.trips = session.trips.saturating_add(1);
            session.suppressed_calls = session.suppressed_calls.saturating_add(1);
            let msg = format!(
                "circuit-breaker tripped: `{tool}` signature repeated {repeat_count}x in {window}-turn window (max {threshold})"
            );
            session.last_reason = Some(msg.clone());
            (
                Decision::Break,
                "hook.livelock_break",
                "hook",
                true,
                baseline,
                msg,
            )
        } else if repeat_count == threshold {
            let msg = format!(
                "livelock warning: `{tool}` signature repeated {repeat_count}x in {window}-turn window; next repeat trips breaker"
            );
            session.last_reason = Some(msg.clone());
            (Decision::Warn, "hook.livelock_warn", "hook", false, 0, msg)
        } else {
            (
                Decision::Allow,
                "hook.noop",
                "hook_noop",
                false,
                0,
                format!("ok ({repeat_count}/{threshold} in window)"),
            )
        };

        bound_sessions(self);

        GuardReceipt {
            ts: now_rfc3339(),
            op: op.into(),
            kind: kind.into(),
            collection: "weir-livelock".into(),
            harness: harness.into(),
            session_hash: sess_hash,
            returned_tokens: if suppressed { 0 } else { baseline },
            corpus_baseline_tokens: baseline,
            saved_tokens,
            hook_latency_ms: Some(start.elapsed().as_millis() as u64),
            source: "weir",
            decision,
            rule: "livelock_repeat",
            signature_hash: Some(sig),
            repeat_count,
            compaction_count,
            suppressed,
            reason,
        }
    }

    /// Evaluate a compaction event against the bounded compaction-thrash limit.
    #[optimize(speed)]
    pub fn check_compaction(
        &mut self,
        session_id: &str,
        harness: &str,
        cfg: &Livelock,
    ) -> GuardReceipt {
        let start = Instant::now();
        let sess_hash = hash_session(session_id);
        let baseline = DEFAULT_CALL_TOKENS * 2;

        if !cfg.enabled {
            return GuardReceipt {
                ts: now_rfc3339(),
                op: "hook.noop".into(),
                kind: "hook_noop".into(),
                collection: "weir-livelock".into(),
                harness: harness.into(),
                session_hash: sess_hash,
                returned_tokens: 0,
                corpus_baseline_tokens: baseline,
                saved_tokens: 0,
                hook_latency_ms: Some(start.elapsed().as_millis() as u64),
                source: "weir",
                decision: Decision::Noop,
                rule: "livelock_ok",
                signature_hash: None,
                repeat_count: 0,
                compaction_count: 0,
                suppressed: false,
                reason: "livelock detector disabled".into(),
            };
        }

        let session = self.sessions.entry(sess_hash.clone()).or_default();
        session.turn = session.turn.saturating_add(1);
        let window = cfg.window_turns.max(1) as u64;
        let min_turn = session.turn.saturating_sub(window);
        session.recent_calls.retain(|c| c.turn > min_turn);
        session.compaction_turns.retain(|&t| t > min_turn);
        session.compaction_turns.push(session.turn);

        let compaction_count = session.compaction_turns.len() as u32;
        let threshold = cfg.max_compactions_in_window.max(1);

        let (decision, op, kind, suppressed, saved_tokens, reason) = if compaction_count > threshold
        {
            session.trips = session.trips.saturating_add(1);
            session.suppressed_calls = session.suppressed_calls.saturating_add(1);
            let msg = format!(
                "compaction thrash circuit-breaker tripped: {compaction_count} compactions in {window}-turn window (max {threshold})"
            );
            session.last_reason = Some(msg.clone());
            (
                Decision::Break,
                "hook.compaction_thrash",
                "hook",
                true,
                baseline,
                msg,
            )
        } else if compaction_count == threshold {
            let msg = format!(
                "compaction thrash warning: {compaction_count} compactions in {window}-turn window; next compaction trips breaker"
            );
            session.last_reason = Some(msg.clone());
            (
                Decision::Warn,
                "hook.compaction_thrash",
                "hook",
                false,
                0,
                msg,
            )
        } else {
            (
                Decision::Allow,
                "hook.noop",
                "hook_noop",
                false,
                0,
                format!("ok ({compaction_count}/{threshold} compactions in window)"),
            )
        };

        bound_sessions(self);

        GuardReceipt {
            ts: now_rfc3339(),
            op: op.into(),
            kind: kind.into(),
            collection: "weir-livelock".into(),
            harness: harness.into(),
            session_hash: sess_hash,
            returned_tokens: if suppressed { 0 } else { baseline },
            corpus_baseline_tokens: baseline,
            saved_tokens,
            hook_latency_ms: Some(start.elapsed().as_millis() as u64),
            source: "weir",
            decision,
            rule: "compaction_thrash",
            signature_hash: None,
            repeat_count: 0,
            compaction_count,
            suppressed,
            reason,
        }
    }
}

pub fn run(args: LivelockArgs) -> Result<()> {
    let cfg = config::load(std::env::current_dir().ok().as_deref());
    match args.command {
        LivelockCommand::Check {
            tool,
            args: raw_args,
            session,
            compaction,
            harness,
            state,
            receipt_log,
            json: as_json,
        } => {
            let state_path = state.unwrap_or_else(default_state_path);
            let receipt_path = receipt_log.unwrap_or_else(|| default_receipt_path(&cfg.livelock));
            let mut st = load_state(&state_path);
            let receipt = if compaction {
                st.check_compaction(&session, &harness, &cfg.livelock)
            } else {
                let parsed = serde_json::from_str::<Value>(&raw_args).unwrap_or(Value::Null);
                let est = (raw_args.len() / 4) as u64;
                st.check_tool(&session, &tool, &parsed, &harness, &cfg.livelock, est)
            };
            save_state(&state_path, &st);
            if receipt.decision != Decision::Allow && receipt.decision != Decision::Noop {
                append_receipt(&receipt_path, &receipt);
            }
            if as_json {
                println!("{}", serde_json::to_string_pretty(&receipt)?);
            } else {
                println!(
                    "{:?} ({}): {}",
                    receipt.decision, receipt.rule, receipt.reason
                );
            }
        }
        LivelockCommand::Status {
            session,
            state,
            json: as_json,
        } => {
            let state_path = state.unwrap_or_else(default_state_path);
            let mut st = load_state(&state_path);
            if let Some(s) = session {
                let key = hash_session(&s);
                st.sessions.retain(|k, _| k == &key);
            }
            if as_json {
                println!(
                    "{}",
                    serde_json::to_string_pretty(&json!({
                        "state_path": state_path,
                        "sessions": st.sessions,
                    }))?
                );
            } else if st.sessions.is_empty() {
                println!("No active livelock sessions at {}", state_path.display());
            } else {
                for (hash, s) in &st.sessions {
                    println!(
                        "{hash}: turn={} calls={} compactions={} trips={} suppressed={}",
                        s.turn,
                        s.recent_calls.len(),
                        s.compaction_turns.len(),
                        s.trips,
                        s.suppressed_calls
                    );
                }
            }
        }
        LivelockCommand::Reset { session, state } => {
            let state_path = state.unwrap_or_else(default_state_path);
            let mut st = load_state(&state_path);
            if let Some(s) = session {
                st.sessions.remove(&hash_session(&s));
            } else {
                st.sessions.clear();
            }
            save_state(&state_path, &st);
            println!("reset {}", state_path.display());
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn cfg() -> Livelock {
        Livelock {
            enabled: true,
            max_repeated_calls: 3,
            window_turns: 30,
            max_compactions_in_window: 3,
            receipt_log: None,
        }
    }

    #[test]
    fn repeated_tool_thrash_achieves_high_suppression() {
        let mut st = LivelockState::default();
        let c = cfg();
        let args = json!({"query": "SELECT * FROM events LIMIT 100", "offset": 0});
        let total = 25;
        let mut suppressed = 0;
        let mut warned = 0;
        for _ in 0..total {
            let r = st.check_tool("raw-session-uuid-123", "execute_sql", &args, "codex", &c, 800);
            if r.decision == Decision::Warn {
                warned += 1;
            }
            if r.suppressed {
                assert_eq!(r.decision, Decision::Break);
                suppressed += 1;
            }
        }
        let suppression_rate = suppressed as f64 / total as f64;
        assert_eq!(warned, 1);
        assert_eq!(suppressed, 22);
        assert!(
            suppression_rate >= 0.86,
            "expected >=86% suppression, got {:.1}%",
            suppression_rate * 100.0
        );
    }

    #[test]
    fn canonical_arg_hashing_ignores_object_key_order() {
        let a = json!({"b": 1, "a": {"y": 2, "x": 3}});
        let b = json!({"a": {"x": 3, "y": 2}, "b": 1});
        assert_eq!(hash_args("execute_sql", &a), hash_args("execute_sql", &b));
        assert_ne!(hash_args("execute_sql", &a), hash_args("other_tool", &b));
    }

    #[test]
    fn compaction_thrash_trips_circuit_breaker() {
        let mut st = LivelockState::default();
        let c = cfg();
        let total = 25;
        let mut suppressed = 0;
        for _ in 0..total {
            let r = st.check_compaction("sess-compact", "pi", &c);
            if r.suppressed {
                assert_eq!(r.op, "hook.compaction_thrash");
                assert_eq!(r.decision, Decision::Break);
                suppressed += 1;
            }
        }
        assert!(suppressed as f64 / total as f64 >= 0.86);
    }

    #[test]
    fn varied_calls_never_trip() {
        let mut st = LivelockState::default();
        let c = cfg();
        for i in 0..20 {
            let r = st.check_tool("sess-ok", "read", &json!({"line": i}), "claude", &c, 200);
            assert!(!r.suppressed);
            assert_eq!(r.decision, Decision::Allow);
        }
    }

    #[test]
    fn receipt_matches_artesian_telemetry_v2_and_redacts_raw_inputs() {
        let mut st = LivelockState::default();
        let c = cfg();
        let raw_session = "secret-session-uuid-98765";
        let secret_args = json!({"command": "cat /tmp/super-secret-token"});
        let mut last = None;
        for _ in 0..4 {
            last = Some(st.check_tool(raw_session, "Bash", &secret_args, "claude", &c, 600));
        }
        let v = serde_json::to_value(last.unwrap()).unwrap();
        for field in [
            "ts",
            "op",
            "kind",
            "collection",
            "harness",
            "session_hash",
            "returned_tokens",
            "corpus_baseline_tokens",
            "saved_tokens",
        ] {
            assert!(v.get(field).is_some(), "missing telemetry_v2 field {field}");
        }
        let serialized = v.to_string();
        assert!(!serialized.contains(raw_session));
        assert!(!serialized.contains("super-secret-token"));
        assert_eq!(v["op"], "hook.livelock_break");
        assert_eq!(v["source"], "weir");
        assert_eq!(v["suppressed"], true);
    }

    #[test]
    fn sliding_window_prunes_stale_entries() {
        let mut st = LivelockState::default();
        let c = Livelock {
            enabled: true,
            max_repeated_calls: 3,
            window_turns: 4,
            max_compactions_in_window: 3,
            receipt_log: None,
        };
        let target = json!({"path": "a.rs"});
        for _ in 0..2 {
            assert!(!st.check_tool("s", "read", &target, "weir", &c, 100).suppressed);
        }
        for i in 0..4 {
            st.check_tool("s", "read", &json!({"other": i}), "weir", &c, 100);
        }
        let r = st.check_tool("s", "read", &target, "weir", &c, 100);
        assert_eq!(r.decision, Decision::Allow);
        assert_eq!(r.repeat_count, 1);
    }

    #[test]
    fn rfc3339_epoch_and_known_date_format_correctly() {
        assert_eq!(format_unix_rfc3339(0), "1970-01-01T00:00:00Z");
        assert_eq!(format_unix_rfc3339(1_767_225_600), "2026-01-01T00:00:00Z");
    }
}
