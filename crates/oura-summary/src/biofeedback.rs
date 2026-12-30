//! Live heart-rate biofeedback: the shared math behind the "Live HR" readout and
//! the guided "Breathe" sessions in every client (web, iOS, Android).
//!
//! The ring streams roughly one beat per second while live HR is on (feature
//! `DAYTIME_HR` in `CONNECTED_LIVE` mode). Each frame carries the most recent
//! inter-beat interval (IBI). This module:
//!
//! * decodes those frames ([`parse_live_hr_frame`]),
//! * cleans the beat stream (physiological range + a local-median ectopic gate),
//! * derives the live metrics shown during a session ([`LiveHrvTracker::push`]):
//!   a 10 s median BPM, a trailing-60 s RMSSD and a 20 s RSA amplitude
//!   (the heart-rate swing that follows slow breathing),
//! * summarises a finished session ([`LiveHrvTracker::summary`]), and
//! * persists completed Breathe sessions to a `breathe_sessions.json` sidecar
//!   next to the database. Live streaming itself never writes to `oura.db`.
//!
//! Caveat shown in the UIs: the RMSSD here is a short-window, ~1 Hz estimate for
//! biofeedback. It is not comparable to the overnight HRV from the ring's history.

use std::path::{Path, PathBuf};

use anyhow::{anyhow, Context, Result};
use serde_json::{json, Value};

/// Physiological IBI bounds (ms): 30–200 bpm.
pub const IBI_MIN_MS: u16 = 300;
pub const IBI_MAX_MS: u16 = 2000;
/// A beat deviating more than this fraction from the local median is ectopic/artefact.
const ECTOPIC_FRACTION: f64 = 0.20;
/// Clean beats in the local median used by the ectopic gate.
const MEDIAN_BEATS: usize = 5;
/// The gate needs at least this many prior clean beats before it rejects anything.
const MEDIAN_MIN_BEATS: usize = 3;
/// Consecutive rejected beats after which the gate re-seeds (a real HR step change).
const RESEED_AFTER_REJECTS: u32 = 4;

const SMOOTH_WINDOW_S: f64 = 10.0;
const RMSSD_WINDOW_S: f64 = 60.0;
const RMSSD_MIN_INTERVALS: usize = 15;
const RSA_WINDOW_S: f64 = 20.0;
const RSA_MIN_BEATS: usize = 8;
/// Pre/post comparison windows for the session summary.
const SUMMARY_WINDOW_S: f64 = 60.0;
/// Sessions shorter than this are not saved to history.
pub const MIN_SAVED_SESSION_S: f64 = 60.0;
/// History is capped so the sidecar stays small.
const MAX_SAVED_SESSIONS: usize = 500;

/// One decoded live-HR frame.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct LiveHrSample {
    pub bpm: u16,
    pub ibi_ms: u16,
}

/// Decode a live heart-rate notification (`2f <len> 28 <feature=02> …`).
///
/// Bytes 8–9 hold the IBI as 12 bits (low byte, then the high nibble) with a
/// 4-bit validity code in the top nibble of byte 9. Only validity 1 is a real
/// beat. Returns `None` for any other frame.
pub fn parse_live_hr_frame(frame: &[u8]) -> Option<LiveHrSample> {
    const DAYTIME_HR: u8 = 0x02;
    if frame.len() < 10 || frame[0] != 0x2f || frame[2] != 0x28 || frame[3] != DAYTIME_HR {
        return None;
    }
    let lo = frame[8];
    let hi = frame[9];
    let validity = (hi >> 4) & 0x0f;
    if validity != 1 {
        return None;
    }
    let ibi_ms = (((hi & 0x0f) as u16) << 8) | lo as u16;
    if !(IBI_MIN_MS..=IBI_MAX_MS).contains(&ibi_ms) {
        return None;
    }
    Some(LiveHrSample {
        bpm: (60_000u32 / ibi_ms as u32) as u16,
        ibi_ms,
    })
}

/// What the UI shows after each beat.
#[derive(Clone, Debug, PartialEq)]
pub struct LiveBeatSnapshot {
    /// Seconds since the stream started.
    pub t_s: f64,
    /// Instantaneous BPM from this beat's IBI.
    pub bpm: u16,
    pub ibi_ms: u16,
    /// False when the ectopic/artefact gate rejected this beat.
    pub is_clean: bool,
    /// Median BPM of clean beats over the last 10 s.
    pub smoothed_bpm: Option<f64>,
    /// RMSSD (ms) of clean IBIs over the last 60 s; `None` until ≥15 intervals.
    pub rolling_rmssd_ms: Option<f64>,
    /// p90 − p10 of clean BPM over the last 20 s; `None` until ≥8 beats.
    pub rsa_amplitude_bpm: Option<f64>,
    pub total_beats: u32,
    pub clean_beats: u32,
}

impl LiveBeatSnapshot {
    pub fn to_json(&self) -> Value {
        json!({
            "t_s": round2(self.t_s),
            "bpm": self.bpm,
            "ibi_ms": self.ibi_ms,
            "is_clean": self.is_clean,
            "smoothed_bpm": self.smoothed_bpm.map(round1),
            "rolling_rmssd_ms": self.rolling_rmssd_ms.map(round1),
            "rsa_amplitude_bpm": self.rsa_amplitude_bpm.map(round1),
            "total_beats": self.total_beats,
            "clean_beats": self.clean_beats,
        })
    }
}

/// End-of-session numbers. Pre/post RMSSD need ≥2 min so the windows don't overlap.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct LiveSessionSummary {
    pub duration_s: f64,
    pub total_beats: u32,
    pub clean_beats: u32,
    pub min_bpm: Option<u16>,
    pub max_bpm: Option<u16>,
    pub avg_bpm: Option<f64>,
    /// RMSSD over the first minute.
    pub pre_rmssd_ms: Option<f64>,
    /// RMSSD over the last minute.
    pub post_rmssd_ms: Option<f64>,
    pub delta_rmssd_ms: Option<f64>,
    /// Mean of the live RSA amplitude over the session.
    pub mean_rsa_bpm: Option<f64>,
}

impl LiveSessionSummary {
    pub fn to_json(&self) -> Value {
        json!({
            "duration_s": round1(self.duration_s),
            "total_beats": self.total_beats,
            "clean_beats": self.clean_beats,
            "min_bpm": self.min_bpm,
            "max_bpm": self.max_bpm,
            "avg_bpm": self.avg_bpm.map(round1),
            "pre_rmssd_ms": self.pre_rmssd_ms.map(round1),
            "post_rmssd_ms": self.post_rmssd_ms.map(round1),
            "delta_rmssd_ms": self.delta_rmssd_ms.map(round1),
            "mean_rsa_bpm": self.mean_rsa_bpm.map(round1),
        })
    }

    /// Lenient inverse of [`Self::to_json`] (missing fields become `None`/0).
    pub fn from_json(v: &Value) -> Self {
        let f = |k: &str| v[k].as_f64().filter(|x| x.is_finite());
        let u16f = |k: &str| v[k].as_u64().map(|x| x.min(u16::MAX as u64) as u16);
        Self {
            duration_s: f("duration_s").unwrap_or(0.0).max(0.0),
            total_beats: v["total_beats"].as_u64().unwrap_or(0) as u32,
            clean_beats: v["clean_beats"].as_u64().unwrap_or(0) as u32,
            min_bpm: u16f("min_bpm"),
            max_bpm: u16f("max_bpm"),
            avg_bpm: f("avg_bpm"),
            pre_rmssd_ms: f("pre_rmssd_ms"),
            post_rmssd_ms: f("post_rmssd_ms"),
            delta_rmssd_ms: f("delta_rmssd_ms"),
            mean_rsa_bpm: f("mean_rsa_bpm"),
        }
    }
}

#[derive(Clone, Copy, Debug)]
struct Beat {
    t_s: f64,
    ibi_ms: u16,
    clean: bool,
}

/// Incremental beat cleaner + live metrics for one streaming session.
#[derive(Debug, Default)]
pub struct LiveHrvTracker {
    beats: Vec<Beat>,
    consecutive_rejects: u32,
    rsa_sum: f64,
    rsa_n: u32,
}

impl LiveHrvTracker {
    pub fn new() -> Self {
        Self::default()
    }

    /// Feed one beat at `t_s` seconds since the stream started. Returns `None`
    /// (and records nothing) when the IBI is outside 300–2000 ms.
    pub fn push(&mut self, t_s: f64, ibi_ms: u16) -> Option<LiveBeatSnapshot> {
        if !(IBI_MIN_MS..=IBI_MAX_MS).contains(&ibi_ms) || !t_s.is_finite() {
            return None;
        }
        let reseed = self.consecutive_rejects >= RESEED_AFTER_REJECTS;
        let clean = reseed || self.passes_gate(ibi_ms);
        if reseed {
            // The "rejected" run was a genuine HR change: it becomes the new baseline.
            let n = self.beats.len();
            let run = self.consecutive_rejects as usize;
            for b in &mut self.beats[n - run..] {
                b.clean = true;
            }
        }
        if clean {
            self.consecutive_rejects = 0;
        } else {
            self.consecutive_rejects += 1;
        }
        self.beats.push(Beat { t_s, ibi_ms, clean });

        let rsa = self.rsa_at(t_s);
        if let Some(r) = rsa {
            self.rsa_sum += r;
            self.rsa_n += 1;
        }
        Some(LiveBeatSnapshot {
            t_s,
            bpm: (60_000u32 / ibi_ms as u32) as u16,
            ibi_ms,
            is_clean: clean,
            smoothed_bpm: self.smoothed_at(t_s),
            rolling_rmssd_ms: self.rmssd_between(t_s - RMSSD_WINDOW_S, t_s),
            rsa_amplitude_bpm: rsa,
            total_beats: self.beats.len() as u32,
            clean_beats: self.clean_count(),
        })
    }

    /// Ectopic gate against the median of the last few clean beats. After a run of
    /// rejections the gate re-seeds so a genuine step change in HR is accepted.
    fn passes_gate(&self, ibi_ms: u16) -> bool {
        let recent: Vec<f64> = self
            .beats
            .iter()
            .rev()
            .filter(|b| b.clean)
            .take(MEDIAN_BEATS)
            .map(|b| b.ibi_ms as f64)
            .collect();
        if recent.len() < MEDIAN_MIN_BEATS {
            return true;
        }
        let med = median(recent);
        ((ibi_ms as f64 - med).abs() / med) <= ECTOPIC_FRACTION
    }

    fn clean_count(&self) -> u32 {
        self.beats.iter().filter(|b| b.clean).count() as u32
    }

    fn clean_in(&self, from_s: f64, to_s: f64) -> impl Iterator<Item = &Beat> {
        self.beats
            .iter()
            .filter(move |b| b.clean && b.t_s > from_s && b.t_s <= to_s)
    }

    fn smoothed_at(&self, t_s: f64) -> Option<f64> {
        let bpm: Vec<f64> = self
            .clean_in(t_s - SMOOTH_WINDOW_S, t_s)
            .map(|b| 60_000.0 / b.ibi_ms as f64)
            .collect();
        if bpm.is_empty() {
            None
        } else {
            Some(median(bpm))
        }
    }

    /// RMSSD over clean IBIs with `from_s < t <= to_s`, if ≥15 successive intervals.
    fn rmssd_between(&self, from_s: f64, to_s: f64) -> Option<f64> {
        let ibis: Vec<u16> = self.clean_in(from_s, to_s).map(|b| b.ibi_ms).collect();
        if ibis.len() < RMSSD_MIN_INTERVALS + 1 {
            return None;
        }
        oura_analysis::ported::hrv::rmssd(&ibis)
    }

    fn rsa_at(&self, t_s: f64) -> Option<f64> {
        let mut bpm: Vec<f64> = self
            .clean_in(t_s - RSA_WINDOW_S, t_s)
            .map(|b| 60_000.0 / b.ibi_ms as f64)
            .collect();
        if bpm.len() < RSA_MIN_BEATS {
            return None;
        }
        bpm.sort_by(|a, b| a.total_cmp(b));
        Some(percentile_sorted(&bpm, 0.9) - percentile_sorted(&bpm, 0.1))
    }

    /// Summarise the session. `duration_s` is the wall-clock length (the stream may
    /// have had gaps with no beats); pass `None` to use the last beat's time.
    pub fn summary(&self, duration_s: Option<f64>) -> LiveSessionSummary {
        let last_t = self.beats.last().map(|b| b.t_s).unwrap_or(0.0);
        let duration = duration_s.unwrap_or(last_t).max(last_t);
        let clean: Vec<&Beat> = self.beats.iter().filter(|b| b.clean).collect();
        let bpm: Vec<u16> = clean
            .iter()
            .map(|b| (60_000u32 / b.ibi_ms as u32) as u16)
            .collect();
        let (pre, post) = if duration >= 2.0 * SUMMARY_WINDOW_S {
            (
                self.rmssd_between(f64::NEG_INFINITY, SUMMARY_WINDOW_S),
                self.rmssd_between(duration - SUMMARY_WINDOW_S, f64::INFINITY),
            )
        } else {
            (None, None)
        };
        LiveSessionSummary {
            duration_s: duration,
            total_beats: self.beats.len() as u32,
            clean_beats: clean.len() as u32,
            min_bpm: bpm.iter().copied().min(),
            max_bpm: bpm.iter().copied().max(),
            avg_bpm: if clean.is_empty() {
                None
            } else {
                Some(
                    clean
                        .iter()
                        .map(|b| 60_000.0 / b.ibi_ms as f64)
                        .sum::<f64>()
                        / clean.len() as f64,
                )
            },
            pre_rmssd_ms: pre,
            post_rmssd_ms: post,
            delta_rmssd_ms: pre.zip(post).map(|(a, b)| b - a),
            mean_rsa_bpm: (self.rsa_n > 0).then(|| self.rsa_sum / self.rsa_n as f64),
        }
    }
}

// ── breathing protocols ───────────────────────────────────────────────────────

/// A paced-breathing pattern. One cycle is
/// inhale → (top-up inhale) → hold → exhale → hold, all in seconds.
#[derive(Clone, Debug, PartialEq)]
pub struct BreathProtocol {
    pub id: &'static str,
    pub name: &'static str,
    pub inhale_s: f64,
    /// A short second inhale (the physiological sigh); 0 for most patterns.
    pub top_up_s: f64,
    pub hold_in_s: f64,
    pub exhale_s: f64,
    pub hold_out_s: f64,
    pub default_minutes: u32,
    pub blurb: &'static str,
}

impl BreathProtocol {
    pub fn cycle_s(&self) -> f64 {
        self.inhale_s + self.top_up_s + self.hold_in_s + self.exhale_s + self.hold_out_s
    }
    pub fn breaths_per_min(&self) -> f64 {
        60.0 / self.cycle_s()
    }
    pub fn to_json(&self) -> Value {
        json!({
            "id": self.id,
            "name": self.name,
            "inhale_s": self.inhale_s,
            "top_up_s": self.top_up_s,
            "hold_in_s": self.hold_in_s,
            "exhale_s": self.exhale_s,
            "hold_out_s": self.hold_out_s,
            "cycle_s": self.cycle_s(),
            "breaths_per_min": round1(self.breaths_per_min()),
            "default_minutes": self.default_minutes,
            "blurb": self.blurb,
        })
    }
}

pub fn breath_protocols() -> Vec<BreathProtocol> {
    vec![
        BreathProtocol {
            id: "coherence",
            name: "Resonance 5.5",
            inhale_s: 5.5,
            top_up_s: 0.0,
            hold_in_s: 0.0,
            exhale_s: 5.5,
            hold_out_s: 0.0,
            default_minutes: 5,
            blurb: "About 5.5 breaths a minute. Near most people's resonance rate, where the heart-rate swing (RSA) is largest.",
        },
        BreathProtocol {
            id: "relax_4_6",
            name: "Relax 4–6",
            inhale_s: 4.0,
            top_up_s: 0.0,
            hold_in_s: 0.0,
            exhale_s: 6.0,
            hold_out_s: 0.0,
            default_minutes: 5,
            blurb: "A longer exhale than inhale, for winding down.",
        },
        BreathProtocol {
            id: "box_4",
            name: "Box 4-4-4-4",
            inhale_s: 4.0,
            top_up_s: 0.0,
            hold_in_s: 4.0,
            exhale_s: 4.0,
            hold_out_s: 4.0,
            default_minutes: 5,
            blurb: "Equal inhale, hold, exhale and hold. Steadying and easy to follow.",
        },
        BreathProtocol {
            id: "unwind_4_7_8",
            name: "Unwind 4-7-8",
            inhale_s: 4.0,
            top_up_s: 0.0,
            hold_in_s: 7.0,
            exhale_s: 8.0,
            hold_out_s: 0.0,
            default_minutes: 3,
            blurb: "Long hold and slow exhale. Often used before sleep. Keep sessions short.",
        },
        BreathProtocol {
            id: "phys_sigh",
            name: "Physiological sigh",
            inhale_s: 2.0,
            top_up_s: 1.0,
            hold_in_s: 0.0,
            exhale_s: 6.0,
            hold_out_s: 0.0,
            default_minutes: 3,
            blurb: "Two inhales through the nose (the second a short top-up), then a long exhale.",
        },
    ]
}

pub fn breath_protocol(id: &str) -> Option<BreathProtocol> {
    breath_protocols().into_iter().find(|p| p.id == id)
}

/// The protocol catalog plus the selectable durations (minutes; 0 = open-ended).
pub fn breath_protocols_json() -> Value {
    json!({
        "protocols": breath_protocols().iter().map(BreathProtocol::to_json).collect::<Vec<_>>(),
        "durations_min": [3, 5, 10, 15, 0],
    })
}

/// Where the pacer is at `t_s` into the session. The reference implementation for
/// the clients' animation loops (and their unit tests).
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct PacerState {
    /// "inhale" | "top_up" | "hold_in" | "exhale" | "hold_out"
    pub phase: &'static str,
    /// 0..1 progress through the current phase.
    pub progress: f64,
    /// Lung "fullness" 0..1 driving the visual size (inhale fills to 0.8, top-up to 1).
    pub fullness: f64,
    /// Completed cycles.
    pub cycles: u32,
}

pub fn pacer_state(p: &BreathProtocol, t_s: f64) -> PacerState {
    let cycle = p.cycle_s().max(0.1);
    let t = t_s.max(0.0);
    let cycles = (t / cycle).floor() as u32;
    let mut x = t - cycles as f64 * cycle;
    let full_after_inhale = if p.top_up_s > 0.0 { 0.8 } else { 1.0 };
    let phases: [(&'static str, f64, f64, f64); 5] = [
        ("inhale", p.inhale_s, 0.0, full_after_inhale),
        ("top_up", p.top_up_s, full_after_inhale, 1.0),
        ("hold_in", p.hold_in_s, 1.0, 1.0),
        ("exhale", p.exhale_s, 1.0, 0.0),
        ("hold_out", p.hold_out_s, 0.0, 0.0),
    ];
    for (name, len, from, to) in phases {
        if len <= 0.0 {
            continue;
        }
        if x < len {
            let progress = x / len;
            let eased = 0.5 - 0.5 * (std::f64::consts::PI * progress).cos();
            return PacerState {
                phase: name,
                progress,
                fullness: from + (to - from) * eased,
                cycles,
            };
        }
        x -= len;
    }
    PacerState {
        phase: "inhale",
        progress: 0.0,
        fullness: 0.0,
        cycles: cycles + 1,
    }
}

// ── session history (sidecar next to the DB) ──────────────────────────────────

pub fn breathe_sessions_path(db: &Path) -> PathBuf {
    db.parent()
        .unwrap_or(Path::new("."))
        .join("breathe_sessions.json")
}

/// Saved sessions, newest first (empty if absent or malformed).
pub fn read_breathe_sessions(db: &Path) -> Vec<Value> {
    let mut list: Vec<Value> = std::fs::read_to_string(breathe_sessions_path(db))
        .ok()
        .and_then(|s| serde_json::from_str::<Value>(&s).ok())
        .and_then(|v| v["sessions"].as_array().cloned())
        .unwrap_or_default()
        .into_iter()
        .filter(|s| s["id"].is_string())
        .collect();
    list.sort_by(|a, b| {
        b["started_unix"]
            .as_f64()
            .unwrap_or(0.0)
            .total_cmp(&a["started_unix"].as_f64().unwrap_or(0.0))
    });
    list
}

pub fn breathe_sessions_json(db: &Path) -> Value {
    json!({ "sessions": read_breathe_sessions(db) })
}

fn write_breathe_sessions(db: &Path, sessions: &[Value]) -> Result<()> {
    let path = breathe_sessions_path(db);
    let tmp = path.with_extension("json.tmp");
    std::fs::write(
        &tmp,
        serde_json::to_vec_pretty(&json!({ "version": 1, "sessions": sessions }))?,
    )
    .with_context(|| format!("writing {}", tmp.display()))?;
    std::fs::rename(&tmp, &path).with_context(|| format!("replacing {}", path.display()))?;
    Ok(())
}

/// Validate and normalise one client-supplied session record.
///
/// Input: `{ started_unix, protocol_id, duration_s, breaths_completed?, visual_only?,
/// summary?: LiveSessionSummary-json }`. Unknown fields are dropped.
pub fn normalize_breathe_session(v: &Value) -> Result<Value> {
    let started = v["started_unix"]
        .as_f64()
        .filter(|t| t.is_finite() && *t > 0.0)
        .ok_or_else(|| anyhow!("started_unix is required"))?;
    let duration = v["duration_s"]
        .as_f64()
        .filter(|d| d.is_finite())
        .ok_or_else(|| anyhow!("duration_s is required"))?;
    if duration < MIN_SAVED_SESSION_S {
        return Err(anyhow!(
            "sessions under {MIN_SAVED_SESSION_S:.0} s are not saved"
        ));
    }
    let protocol_id = v["protocol_id"].as_str().unwrap_or("custom");
    let protocol_name = breath_protocol(protocol_id)
        .map(|p| p.name.to_string())
        .or_else(|| {
            v["protocol_name"]
                .as_str()
                .map(|s| s.chars().take(60).collect())
        })
        .unwrap_or_else(|| "Custom".into());
    let visual_only = v["visual_only"].as_bool().unwrap_or(false);
    let summary = if visual_only || v["summary"].is_null() {
        Value::Null
    } else {
        LiveSessionSummary::from_json(&v["summary"]).to_json()
    };
    let id = v["id"]
        .as_str()
        .filter(|s| !s.is_empty() && s.len() <= 64)
        .map(str::to_string)
        .unwrap_or_else(|| format!("{}-{}", started.round() as i64, protocol_id));
    Ok(json!({
        "id": id,
        "started_unix": started.round() as i64,
        "protocol_id": protocol_id,
        "protocol_name": protocol_name,
        "duration_s": round1(duration),
        "breaths_completed": v["breaths_completed"].as_u64().unwrap_or(0),
        "visual_only": visual_only,
        "summary": summary,
    }))
}

/// Append (or replace by id) a completed session; returns the stored record.
pub fn append_breathe_session(db: &Path, session: &Value) -> Result<Value> {
    let record = normalize_breathe_session(session)?;
    let mut list = read_breathe_sessions(db);
    list.retain(|s| s["id"] != record["id"]);
    list.insert(0, record.clone());
    list.truncate(MAX_SAVED_SESSIONS);
    write_breathe_sessions(db, &list)?;
    Ok(record)
}

/// Remove a session by id; returns whether one was removed.
pub fn delete_breathe_session(db: &Path, id: &str) -> Result<bool> {
    let mut list = read_breathe_sessions(db);
    let before = list.len();
    list.retain(|s| s["id"].as_str() != Some(id));
    if list.len() == before {
        return Ok(false);
    }
    write_breathe_sessions(db, &list)?;
    Ok(true)
}

// ── helpers ───────────────────────────────────────────────────────────────────

fn median(mut v: Vec<f64>) -> f64 {
    v.sort_by(|a, b| a.total_cmp(b));
    let n = v.len();
    if n % 2 == 1 {
        v[n / 2]
    } else {
        (v[n / 2 - 1] + v[n / 2]) / 2.0
    }
}

/// Linear-interpolated percentile of an ascending slice (`q` in 0..1).
fn percentile_sorted(v: &[f64], q: f64) -> f64 {
    let pos = q * (v.len() - 1) as f64;
    let lo = pos.floor() as usize;
    let hi = pos.ceil() as usize;
    v[lo] + (v[hi] - v[lo]) * (pos - lo as f64)
}

fn round1(x: f64) -> f64 {
    (x * 10.0).round() / 10.0
}
fn round2(x: f64) -> f64 {
    (x * 100.0).round() / 100.0
}

#[cfg(test)]
mod tests {
    use super::*;

    fn hex(s: &str) -> Vec<u8> {
        (0..s.len())
            .step_by(2)
            .map(|i| u8::from_str_radix(&s[i..i + 2], 16).unwrap())
            .collect()
    }

    #[test]
    fn parses_live_hr_frames() {
        let s = parse_live_hr_frame(&hex("2f0f280201020000dd1200000000420c7f")).unwrap();
        assert_eq!(
            s,
            LiveHrSample {
                bpm: 81,
                ibi_ms: 733
            }
        );
        // Validity nibble 2: not a beat.
        assert_eq!(
            parse_live_hr_frame(&hex("2f0f280201020000b62300000000420c7f")),
            None
        );
        // Other feature / other tag / short.
        assert_eq!(
            parse_live_hr_frame(&hex("2f0f280301020000dd1200000000420c7f")),
            None
        );
        assert_eq!(parse_live_hr_frame(&hex("2f0f290201020000dd12")), None);
        assert_eq!(parse_live_hr_frame(&hex("2f0f2802")), None);
    }

    /// Feed `ibis` one per IBI-duration (like a real stream).
    fn feed(tr: &mut LiveHrvTracker, ibis: &[u16]) -> Vec<LiveBeatSnapshot> {
        let mut t = tr.beats.last().map(|b| b.t_s).unwrap_or(0.0);
        ibis.iter()
            .filter_map(|&i| {
                t += i as f64 / 1000.0;
                tr.push(t, i)
            })
            .collect()
    }

    #[test]
    fn rejects_out_of_range_and_ectopic_beats() {
        let mut tr = LiveHrvTracker::new();
        assert!(tr.push(0.5, 250).is_none());
        assert!(tr.push(0.5, 2100).is_none());
        let snaps = feed(&mut tr, &[1000, 1010, 990, 1000, 600, 1005]);
        assert!(snaps[..4].iter().all(|s| s.is_clean));
        assert!(!snaps[4].is_clean, "a 40% short beat is ectopic");
        assert!(snaps[5].is_clean);
        assert_eq!(snaps[5].clean_beats, 5);
        assert_eq!(snaps[5].total_beats, 6);
    }

    #[test]
    fn gate_reseeds_after_a_real_step_change() {
        let mut tr = LiveHrvTracker::new();
        feed(&mut tr, &[1000; 6]);
        let snaps = feed(&mut tr, &[700; 6]);
        assert!(snaps[..4].iter().all(|s| !s.is_clean));
        assert!(snaps[4].is_clean && snaps[5].is_clean);
    }

    #[test]
    fn rmssd_warms_up_and_matches_reference() {
        let mut tr = LiveHrvTracker::new();
        let ibis: Vec<u16> = (0..40)
            .map(|i| if i % 2 == 0 { 950 } else { 1000 })
            .collect();
        let snaps = feed(&mut tr, &ibis);
        assert!(
            snaps[14].rolling_rmssd_ms.is_none(),
            "15 beats = 14 intervals"
        );
        assert!(snaps[15].rolling_rmssd_ms.is_some());
        let last = snaps.last().unwrap();
        // Window: clean beats within the trailing 60 s.
        let in_window: Vec<u16> = tr
            .beats
            .iter()
            .filter(|b| b.t_s > last.t_s - 60.0)
            .map(|b| b.ibi_ms)
            .collect();
        let want = oura_analysis::ported::hrv::rmssd(&in_window).unwrap();
        assert!((last.rolling_rmssd_ms.unwrap() - want).abs() < 1e-9);
        assert!((want - 50.0).abs() < 1e-9);
    }

    #[test]
    fn rsa_tracks_the_breathing_swing() {
        let mut tr = LiveHrvTracker::new();
        // HR oscillating 60↔70 bpm on a ~10 s breath; within the 20% gate.
        let ibis: Vec<u16> = (0..60)
            .map(|i| {
                let bpm = 65.0 + 5.0 * (i as f64 * std::f64::consts::TAU / 10.0).sin();
                (60_000.0 / bpm).round() as u16
            })
            .collect();
        let snaps = feed(&mut tr, &ibis);
        assert!(snaps[6].rsa_amplitude_bpm.is_none());
        let rsa = snaps.last().unwrap().rsa_amplitude_bpm.unwrap();
        assert!((7.0..=10.5).contains(&rsa), "rsa {rsa}");
        let smooth = snaps.last().unwrap().smoothed_bpm.unwrap();
        assert!((60.0..=70.0).contains(&smooth));
    }

    #[test]
    fn summary_compares_first_and_last_minute() {
        let mut tr = LiveHrvTracker::new();
        // Minute 1: low variability (±10 ms); minutes 2–3: higher (±40 ms).
        let calm: Vec<u16> = (0..60)
            .map(|i| if i % 2 == 0 { 990 } else { 1010 })
            .collect();
        let deep: Vec<u16> = (0..120)
            .map(|i| if i % 2 == 0 { 960 } else { 1040 })
            .collect();
        feed(&mut tr, &calm);
        feed(&mut tr, &deep);
        let s = tr.summary(None);
        assert!(s.duration_s >= 179.0);
        assert!((s.pre_rmssd_ms.unwrap() - 20.0).abs() < 1.0);
        assert!((s.post_rmssd_ms.unwrap() - 80.0).abs() < 1.0);
        assert!(s.delta_rmssd_ms.unwrap() > 55.0);
        assert_eq!(s.total_beats, 180);
        assert!(s.min_bpm.unwrap() <= s.max_bpm.unwrap());

        let short = {
            let mut t = LiveHrvTracker::new();
            feed(&mut t, &calm);
            t.summary(Some(90.0))
        };
        assert_eq!(
            short.pre_rmssd_ms, None,
            "windows would overlap under 2 min"
        );
        let rt = LiveSessionSummary::from_json(&s.to_json());
        assert_eq!(rt.total_beats, s.total_beats);
    }

    #[test]
    fn pacer_walks_through_phases() {
        let box4 = breath_protocol("box_4").unwrap();
        assert_eq!(box4.cycle_s(), 16.0);
        assert_eq!(pacer_state(&box4, 0.0).phase, "inhale");
        assert!((pacer_state(&box4, 2.0).fullness - 0.5).abs() < 1e-12);
        assert_eq!(pacer_state(&box4, 5.0).phase, "hold_in");
        assert_eq!(pacer_state(&box4, 9.0).phase, "exhale");
        assert_eq!(pacer_state(&box4, 13.0).phase, "hold_out");
        assert_eq!(pacer_state(&box4, 17.0).cycles, 1);
        let sigh = breath_protocol("phys_sigh").unwrap();
        assert_eq!(pacer_state(&sigh, 2.5).phase, "top_up");
        assert!((pacer_state(&sigh, 2.0).fullness - 0.8).abs() < 1e-9);
        let cat = breath_protocols_json();
        assert_eq!(cat["protocols"].as_array().unwrap().len(), 5);
    }

    #[test]
    fn session_history_round_trips() {
        let dir = std::env::temp_dir().join(format!("oh-breathe-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let db = dir.join("oura.db");
        let _ = std::fs::remove_file(breathe_sessions_path(&db));
        assert!(read_breathe_sessions(&db).is_empty());

        let too_short =
            json!({"started_unix": 1_700_000_000, "protocol_id": "box_4", "duration_s": 30});
        assert!(append_breathe_session(&db, &too_short).is_err());

        let a = append_breathe_session(
            &db,
            &json!({"started_unix": 1_700_000_000, "protocol_id": "coherence", "duration_s": 300,
                    "breaths_completed": 27, "summary": {"pre_rmssd_ms": 30.0, "post_rmssd_ms": 42.5,
                    "delta_rmssd_ms": 12.5, "total_beats": 300, "clean_beats": 290}}),
        )
        .unwrap();
        assert_eq!(a["protocol_name"], "Resonance 5.5");
        let b = append_breathe_session(
            &db,
            &json!({"started_unix": 1_700_100_000, "protocol_id": "box_4", "duration_s": 180, "visual_only": true}),
        )
        .unwrap();
        let list = read_breathe_sessions(&db);
        assert_eq!(list.len(), 2);
        assert_eq!(list[0]["id"], b["id"], "newest first");
        assert_eq!(list[1]["summary"]["delta_rmssd_ms"], 12.5);
        assert!(list[0]["summary"].is_null());

        assert!(delete_breathe_session(&db, a["id"].as_str().unwrap()).unwrap());
        assert!(!delete_breathe_session(&db, "nope").unwrap());
        assert_eq!(read_breathe_sessions(&db).len(), 1);
        let _ = std::fs::remove_dir_all(&dir);
    }
}
