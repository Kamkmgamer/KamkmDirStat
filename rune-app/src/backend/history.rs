//! Monitoring history store (up to 72 hours per machine) and system event log
//! (high CPU/memory/GPU alerts and process events).

use crate::backend::monitor::MonitorSample;
use serde::{Deserialize, Serialize};
use std::collections::{HashMap, VecDeque};

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct HistoryPoint {
    pub timestamp_ms: i64,
    pub cpu_pct: f32,
    pub mem_pct: f32,
    pub gpu_pct: f32,
    pub net_rx_bps: f64,
    pub net_tx_bps: f64,
    pub top_procs: Vec<(String, f32, u64)>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum EventSeverity {
    Info,
    Notice,
    Warning,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum EventKind {
    ResourceCpu,
    ResourceMemory,
    ResourceGpu,
    ProcessEvent,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SystemEvent {
    pub timestamp_ms: i64,
    pub machine: String,
    pub kind: EventKind,
    pub severity: EventSeverity,
    pub title: String,
    pub detail: String,
}

const MAX_POINTS_PER_MACHINE: usize = 3600;
const MAX_EVENTS: usize = 500;

#[derive(Debug, Default)]
pub struct HistoryStore {
    pub series: HashMap<String, VecDeque<HistoryPoint>>,
    pub events: VecDeque<SystemEvent>,
    last_alert_ms: HashMap<(String, u8), i64>,
}

impl HistoryStore {
    pub fn record(&mut self, machine: &str, sample: &MonitorSample) {
        let mem_pct = if sample.mem_total > 0 {
            (sample.mem_used as f32 / sample.mem_total as f32) * 100.0
        } else {
            0.0
        };
        let gpu_pct = sample
            .gpus
            .iter()
            .map(|g| g.util_pct)
            .fold(0.0f32, f32::max);
        let top_procs = sample
            .processes
            .iter()
            .take(5)
            .map(|p| (p.name.clone(), p.cpu_pct, p.mem_bytes))
            .collect();

        let q = self.series.entry(machine.to_string()).or_default();
        if q.len() >= MAX_POINTS_PER_MACHINE {
            q.pop_front();
        }
        q.push_back(HistoryPoint {
            timestamp_ms: sample.timestamp_ms,
            cpu_pct: sample.cpu_pct,
            mem_pct,
            gpu_pct,
            net_rx_bps: sample.net_rx_bps,
            net_tx_bps: sample.net_tx_bps,
            top_procs,
        });

        // Resource threshold events (debounced 60s per kind per machine).
        let now = sample.timestamp_ms;
        if sample.cpu_pct >= 90.0 {
            self.maybe_alert(
                machine,
                1,
                now,
                EventKind::ResourceCpu,
                EventSeverity::Warning,
                format!("High CPU usage ({:.0}%)", sample.cpu_pct),
                sample
                    .processes
                    .first()
                    .map(|p| format!("Top process: {} ({:.1}%)", p.name, p.cpu_pct))
                    .unwrap_or_default(),
            );
        }
        if mem_pct >= 90.0 {
            self.maybe_alert(
                machine,
                2,
                now,
                EventKind::ResourceMemory,
                EventSeverity::Warning,
                format!("High memory usage ({mem_pct:.0}%)"),
                format!("{} used", crate::format::format_bytes(sample.mem_used)),
            );
        }
        if gpu_pct >= 95.0 {
            self.maybe_alert(
                machine,
                3,
                now,
                EventKind::ResourceGpu,
                EventSeverity::Notice,
                format!("High GPU usage ({gpu_pct:.0}%)"),
                sample
                    .gpus
                    .first()
                    .map(|g| g.name.clone())
                    .unwrap_or_default(),
            );
        }
    }

    #[allow(clippy::too_many_arguments)]
    fn maybe_alert(
        &mut self,
        machine: &str,
        key_id: u8,
        now_ms: i64,
        kind: EventKind,
        severity: EventSeverity,
        title: String,
        detail: String,
    ) {
        let key = (machine.to_string(), key_id);
        if let Some(&prev) = self.last_alert_ms.get(&key) {
            if now_ms - prev < 60_000 {
                return;
            }
        }
        self.last_alert_ms.insert(key, now_ms);
        if self.events.len() >= MAX_EVENTS {
            self.events.pop_front();
        }
        self.events.push_back(SystemEvent {
            timestamp_ms: now_ms,
            machine: machine.to_string(),
            kind,
            severity,
            title,
            detail,
        });
    }

    pub fn points_for(&self, machine: &str, range_secs: i64) -> Vec<HistoryPoint> {
        let Some(q) = self.series.get(machine) else {
            return Vec::new();
        };
        let cutoff = chrono::Utc::now().timestamp_millis() - range_secs * 1000;
        q.iter().filter(|p| p.timestamp_ms >= cutoff).cloned().collect()
    }

    /// Machines with recorded history: "local" first, then SSH machines by name.
    pub fn machines(&self) -> Vec<String> {
        let mut out: Vec<String> = self.series.keys().filter(|k| *k != "local").cloned().collect();
        out.sort();
        out.insert(0, "local".to_string());
        out
    }

    pub fn clear_machine(&mut self, machine: &str) {
        self.series.remove(machine);
        self.events.retain(|e| e.machine != machine);
    }
}
