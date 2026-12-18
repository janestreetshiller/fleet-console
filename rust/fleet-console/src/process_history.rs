//! Rolling per-process history built from successive sampler snapshots.
//!
//! The sampler publishes one `Vec<ProcRow>` per interval. History keeps the
//! most recent snapshots in a bounded ring and answers three questions for
//! the charts: a single process over time (matched first by PID, then by
//! name so a new PID for the same binary keeps its series), an aggregate
//! over all snapshots for capacity accounting, and per-group aggregates.

use std::collections::VecDeque;
use std::sync::Arc;

use crate::sampler::ProcRow;
use crate::{config, groups};

/// One stored snapshot: the process rows plus the seconds at capture.
pub struct Frame {
    pub at: f64,
    pub rows: Arc<Vec<ProcRow>>,
}

const DEFAULT_FRAMES: usize = 180;

pub struct History {
    frames: VecDeque<Frame>,
    capacity: usize,
}

impl Default for History {
    fn default() -> Self {
        Self::with_capacity(DEFAULT_FRAMES)
    }
}

impl History {
    pub fn with_capacity(capacity: usize) -> Self {
        Self {
            frames: VecDeque::with_capacity(capacity.min(1024)),
            capacity: capacity.max(2),
        }
    }

    pub fn push(&mut self, rows: Arc<Vec<ProcRow>>, at: f64) {
        if self
            .frames
            .back()
            .is_some_and(|previous| Arc::ptr_eq(&previous.rows, &rows))
        {
            return;
        }
        if self.frames.len() >= self.capacity {
            self.frames.pop_front();
        }
        self.frames.push_back(Frame { at, rows });
    }

    pub fn len(&self) -> usize {
        self.frames.len()
    }

    pub fn is_empty(&self) -> bool {
        self.frames.is_empty()
    }

    fn rows(&self, index: usize) -> &[ProcRow] {
        &self.frames[index].rows
    }

    /// Series for one process. Matching prefers the PID and falls back to
    /// the process name, so a restarted process keeps one readable series.
    pub fn series(&self, pid: u32, name: &str) -> (Vec<f64>, Vec<f64>) {
        let name = name.to_lowercase();
        let mut cpu = Vec::with_capacity(self.frames.len());
        let mut mem = Vec::with_capacity(self.frames.len());
        for frame in &self.frames {
            let row = frame
                .rows
                .iter()
                .find(|row| row.pid == pid)
                .or_else(|| frame.rows.iter().find(|row| row.name.to_lowercase() == name));
            let Some(row) = row else {
                continue;
            };
            cpu.push(row.cpu_pct.max(0.0) as f64);
            mem.push(row.mem_bytes as f64);
        }
        (cpu, mem)
    }

    /// Series for many processes with one pass over the frames: each frame
    /// builds pid and lowercase-name indexes once.
    pub fn series_many(
        &self,
        wanted: &[(u32, String)],
    ) -> std::collections::HashMap<(u32, String), (Vec<f64>, Vec<f64>)> {
        let wanted: Vec<(u32, String)> = wanted
            .iter()
            .map(|(pid, name)| (*pid, name.to_lowercase()))
            .collect();
        let mut result: std::collections::HashMap<(u32, String), (Vec<f64>, Vec<f64>)> =
            wanted.iter().map(|key| (key.clone(), (Vec::new(), Vec::new()))).collect();
        for frame in &self.frames {
            let mut by_pid: std::collections::HashMap<u32, &ProcRow> =
                std::collections::HashMap::with_capacity(frame.rows.len());
            let mut by_name: std::collections::HashMap<&str, &ProcRow> =
                std::collections::HashMap::with_capacity(frame.rows.len());
            let names: Vec<String> = frame.rows.iter().map(|row| row.name.to_lowercase()).collect();
            for (row, name) in frame.rows.iter().zip(&names) {
                by_pid.insert(row.pid, row);
                by_name.entry(name.as_str()).or_insert(row);
            }
            for key in &wanted {
                let Some(entry) = result.get_mut(key) else { continue };
                let row = by_pid
                    .get(&key.0)
                    .copied()
                    .or_else(|| by_name.get(key.1.as_str()).copied());
                if let Some(row) = row {
                    entry.0.push(row.cpu_pct.max(0.0) as f64);
                    entry.1.push(row.mem_bytes as f64);
                }
            }
        }
        result
    }

    /// Aggregate series (sum of CPU percent and summed memory bytes) over
    /// every snapshot for the given match predicate.
    fn aggregate(&self, matches: impl Fn(&ProcRow) -> bool) -> (Vec<f64>, Vec<f64>) {
        let mut cpu = Vec::with_capacity(self.frames.len());
        let mut mem = Vec::with_capacity(self.frames.len());
        for frame in &self.frames {
            let mut cpu_total = 0.0_f64;
            let mut mem_total = 0.0_f64;
            let mut any = false;
            for row in frame.rows.iter().filter(|row| matches(row)) {
                cpu_total += row.cpu_pct.max(0.0) as f64;
                mem_total += row.mem_bytes as f64;
                any = true;
            }
            if any {
                cpu.push(cpu_total);
                mem.push(mem_total);
            }
        }
        (cpu, mem)
    }

    /// Series for one named group.
    pub fn group_series(&self, group: &config::GroupDef) -> (Vec<f64>, Vec<f64>) {
        self.aggregate(|row| groups::matches_group(group, &row.name))
    }

    /// Oldest-to-newest capture seconds for chart axis labels.
    pub fn span_seconds(&self) -> f64 {
        match (self.frames.front(), self.frames.back()) {
            (Some(first), Some(last)) => (last.at - first.at).max(0.0),
            _ => 0.0,
        }
    }

    /// Peak memory of a single process across the stored frames.
    pub fn peak_mem(&self, pid: u32, name: &str) -> f64 {
        self.series(pid, name).1.iter().copied().fold(0.0, f64::max)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn row(pid: u32, name: &str, cpu: f32, mem: u64) -> ProcRow {
        ProcRow {
            pid,
            parent: None,
            started: 0,
            #[cfg(target_os = "linux")]
            scope: None,
            uid: Some(1000),
            age: Some(60),
            name: name.into(),
            cpu_pct: cpu,
            mem_bytes: mem,
        }
    }

    fn push(history: &mut History, rows: Vec<ProcRow>, at: f64) {
        history.push(Arc::new(rows), at);
    }

    #[test]
    fn series_follows_pid_then_name_across_restarts() {
        let mut history = History::with_capacity(8);
        push(&mut history, vec![row(10, "ouro", 10.0, 100)], 1.0);
        push(&mut history, vec![row(10, "ouro", 20.0, 200)], 2.0);
        push(&mut history, vec![row(11, "ouro", 30.0, 300)], 3.0);
        let (cpu, mem) = history.series(10, "ouro");
        assert_eq!(cpu, vec![10.0, 20.0, 30.0]);
        assert_eq!(mem, vec![100.0, 200.0, 300.0]);
        let missing = history.series(99, "other");
        assert!(missing.0.is_empty() && missing.1.is_empty());
    }

    #[test]
    fn aggregate_and_group_series_sum_matching_rows() {
        let mut history = History::with_capacity(8);
        push(
            &mut history,
            vec![row(1, "claude", 10.0, 500), row(2, "codex", 30.0, 700)],
            1.0,
        );
        push(
            &mut history,
            vec![row(1, "claude", 40.0, 800), row(3, "systemd", 5.0, 900)],
            2.0,
        );
        let group = config::GroupDef {
            name: "Agents".into(),
            patterns: vec!["claude".into(), "codex".into()],
        };
        let (cpu, mem) = history.group_series(&group);
        assert_eq!(cpu, vec![40.0, 40.0]);
        assert_eq!(mem, vec![1200.0, 800.0]);
    }

    #[test]
    fn ring_capacity_keeps_only_recent_frames() {
        let mut history = History::with_capacity(3);
        for index in 0..6 {
            push(&mut history, vec![row(index, "p", index as f32, index as u64)], index as f64);
        }
        assert_eq!(history.len(), 3);
        let (cpu, _) = history.series(5, "p");
        assert_eq!(cpu, vec![3.0, 4.0, 5.0]);
        assert_eq!(history.span_seconds(), 2.0);
    }

    #[test]
    fn series_many_matches_single_series() {
        let mut history = History::with_capacity(8);
        push(&mut history, vec![row(10, "ouro", 10.0, 100)], 1.0);
        push(&mut history, vec![row(10, "ouro", 20.0, 200)], 2.0);
        let mut map = history.series_many(&[(10, "ouro".into())]);
        let (cpu, mem) = map.remove(&(10, "ouro".to_string())).unwrap();
        assert_eq!(cpu, vec![10.0, 20.0]);
        assert_eq!(mem, vec![100.0, 200.0]);
        let empty = history.series_many(&[]);
        assert!(empty.is_empty());
    }

    #[test]
    fn duplicate_pushes_are_deduplicated() {
        let mut history = History::default();
        let rows = Arc::new(vec![row(1, "p", 1.0, 10)]);
        history.push(Arc::clone(&rows), 1.0);
        history.push(Arc::clone(&rows), 2.0);
        assert_eq!(history.len(), 1);
    }
}
