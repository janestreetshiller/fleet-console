//! Process groupings: the user's ontology of what this machine runs.
//!
//! Groups are named buckets with substring patterns over process names.
//! Every process belongs to exactly one group — the first matching group in
//! configuration order, else "Other" — and the palette keeps group colors
//! stable across the Processes list, the sparklines and the group charts.

use crate::config::GroupDef;
use crate::charts::series_color;

pub const OTHER_GROUP: &str = "Other";

/// Deterministic palette index for a group name so colors do not shuffle
/// when groups are reordered or edited.
pub fn group_color(name: &str) -> u32 {
    let mut hash: u64 = 0xcbf2_9ce4_8422_2325;
    for byte in name.bytes() {
        hash ^= u64::from(byte);
        hash = hash.wrapping_mul(0x1000_0000_01b3);
    }
    series_color((hash % 16) as usize)
}

pub fn matches_group(group: &GroupDef, process_name: &str) -> bool {
    let name = process_name.to_lowercase();
    group
        .patterns
        .iter()
        .any(|pattern| name.contains(pattern.as_str()))
}

/// First group whose patterns match, else the implicit Other group.
pub fn group_of<'a>(groups: &'a [GroupDef], process_name: &str) -> &'a GroupDef {
    groups
        .iter()
        .find(|group| matches_group(group, process_name))
        .unwrap_or(&OTHER)
}

static OTHER: GroupDef = GroupDef {
    name: String::new(),
    patterns: Vec::new(),
};

pub fn group_name<'a>(groups: &'a [GroupDef], process_name: &str) -> &'a str {
    match groups
        .iter()
        .find(|group| matches_group(group, process_name))
    {
        Some(group) => &group.name,
        None => OTHER_GROUP,
    }
}

pub fn other_group() -> &'static GroupDef {
    &OTHER
}

/// Sensible starter groups used the first time the user opens the Groups
/// editor with none configured; they are only persisted when the user
/// applies an edit.
pub fn default_groups() -> Vec<GroupDef> {
    vec![
        GroupDef {
            name: "Agents".into(),
            patterns: vec!["claude".into(), "codex".into(), "ouro".into(), "agent".into(), "gemini".into()],
        },
        GroupDef {
            name: "Build tools".into(),
            patterns: vec!["cargo".into(), "rustc".into(), "gcc".into(), "clang".into(), "cc1".into(), "ld".into(), "make".into(), "swift".into()],
        },
        GroupDef {
            name: "Browsers".into(),
            patterns: vec!["chromium".into(), "chrome".into(), "firefox".into(), "webkit".into(), "safari".into()],
        },
        GroupDef {
            name: "Servers".into(),
            patterns: vec!["fleetd".into(), "sshd".into(), "tailscale".into(), "nginx".into(), "httpd".into(), "postgres".into()],
        },
        GroupDef {
            name: "Editors".into(),
            patterns: vec!["opencode".into(), "vim".into(), "nvim".into(), "emacs".into(), "helix".into(), "zeditor".into()],
        },
    ]
}

/// Per-group totals over the current process list.
pub struct GroupTotals {
    pub cpu: f64,
    pub mem: u64,
    pub processes: usize,
}

pub fn totals(groups: &[GroupDef], processes: &[crate::sampler::ProcRow]) -> Vec<(String, GroupTotals)> {
    let mut named: Vec<(String, GroupTotals)> = groups
        .iter()
        .map(|group| {
            (
                group.name.clone(),
                GroupTotals {
                    cpu: 0.0,
                    mem: 0,
                    processes: 0,
                },
            )
        })
        .collect();
    let mut other = GroupTotals {
        cpu: 0.0,
        mem: 0,
        processes: 0,
    };
    for row in processes {
        let totals = match groups
            .iter()
            .position(|group| matches_group(group, &row.name))
        {
            Some(index) => &mut named[index].1,
            None => &mut other,
        };
        totals.cpu += row.cpu_pct.max(0.0) as f64;
        totals.mem += row.mem_bytes;
        totals.processes += 1;
    }
    if other.processes > 0 {
        named.push((OTHER_GROUP.to_string(), other));
    }
    named
}

#[cfg(test)]
mod tests {
    use super::*;

    fn groups() -> Vec<GroupDef> {
        vec![
            GroupDef {
                name: "Agents".into(),
                patterns: vec!["claude".into()],
            },
            GroupDef {
                name: "Servers".into(),
                patterns: vec!["fleetd".into()],
            },
        ]
    }

    #[test]
    fn matching_is_case_insensitive_and_ordered() {
        let groups = groups();
        assert_eq!(group_name(&groups, "Claude Code"), "Agents");
        assert_eq!(group_name(&groups, "fleetd"), "Servers");
        assert_eq!(group_name(&groups, "systemd-journald"), "Other");
        assert_eq!(group_name(&[], "claude"), "Other");
    }

    #[test]
    fn colors_are_stable_per_name() {
        assert_eq!(group_color("Agents"), group_color("Agents"));
        assert_ne!(group_color("Agents"), group_color("Servers"));
    }

    #[test]
    fn totals_split_processes_and_add_other() {
        let groups = groups();
        let rows = [
            crate::sampler::ProcRow {
                pid: 1,
                parent: None,
                started: 0,
                #[cfg(target_os = "linux")]
                scope: None,
                uid: None,
                age: None,
                name: "claude".into(),
                cpu_pct: 10.0,
                mem_bytes: 100,
            },
            crate::sampler::ProcRow {
                pid: 2,
                parent: None,
                started: 0,
                #[cfg(target_os = "linux")]
                scope: None,
                uid: None,
                age: None,
                name: "init".into(),
                cpu_pct: 1.0,
                mem_bytes: 40,
            },
        ];
        let totals = totals(&groups, &rows);
        assert_eq!(totals.len(), 3);
        assert_eq!(totals[0].0, "Agents");
        assert_eq!(totals[0].1.processes, 1);
        assert_eq!(totals[0].1.cpu, 10.0);
        assert_eq!(totals[2].0, "Other");
        assert_eq!(totals[2].1.processes, 1);
        assert_eq!(totals[2].1.mem, 40);
    }

    #[test]
    fn empty_processes_produce_only_configured_groups() {
        let totals = totals(&groups(), &[]);
        assert_eq!(totals.len(), 2);
    }
}
