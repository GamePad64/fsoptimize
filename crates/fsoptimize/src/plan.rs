//! The phase plan: which phases run, in the canonical order, and the
//! plan text a dry run prints. The selection is the user's; the order is
//! not (spec §2.2: fixed in v1 — sparse, then compress, then dedup).

use std::path::PathBuf;

/// A phase of the optimizer. The declaration order IS the run order: the
/// derived `Ord` is what reorders a `--phases` subset into the canonical
/// sequence, so reordering these variants changes behavior (pinned by a
/// test).
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum Phase {
    /// Zero runs become holes (the fsparse library).
    Sparse,
    /// Files are recompressed under the filesystem's current properties
    /// (the fscompress library).
    Compress,
    /// Identical content shares physical extents (the fsdedup library).
    Dedup,
}

impl Phase {
    /// Every phase in canonical run order.
    pub const ALL: [Phase; 3] = [Phase::Sparse, Phase::Compress, Phase::Dedup];

    /// The name `--phases` accepts.
    pub fn name(self) -> &'static str {
        match self {
            Phase::Sparse => "sparse",
            Phase::Compress => "compress",
            Phase::Dedup => "dedup",
        }
    }

    /// What the phase will do, one plan line per phase.
    fn description(self) -> &'static str {
        match self {
            Phase::Sparse => "punch holes into zero runs of existing files",
            Phase::Compress => "recompress files with filesystem-native compression",
            Phase::Dedup => "share identical blocks between files via reflinks",
        }
    }
}

/// What a run will do: the selected phases in canonical order plus the
/// scope they run over. The dry-run plan renders from this; the engine
/// (a later task of the implementation plan) executes from it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Plan {
    pub phases: Vec<Phase>,
    pub paths: Vec<PathBuf>,
    pub dry_run: bool,
}

/// The plan text: the targets, the selected phases in run order — one line
/// each, with what that phase will do — and, for a dry run, the promise
/// that nothing is changed.
pub fn render(plan: &Plan) -> String {
    let mut out = String::new();
    let targets = plan
        .paths
        .iter()
        .map(|p| p.display().to_string())
        .collect::<Vec<_>>()
        .join(", ");
    out.push_str(&format!("targets: {targets}\n"));
    let names = plan
        .phases
        .iter()
        .map(|p| p.name())
        .collect::<Vec<_>>()
        .join(" -> ");
    out.push_str(&format!(
        "plan: {names} ({} of {} phases, canonical order)\n",
        plan.phases.len(),
        Phase::ALL.len()
    ));
    for (i, phase) in plan.phases.iter().enumerate() {
        out.push_str(&format!(
            "  {}. {}: {}\n",
            i + 1,
            phase.name(),
            phase.description()
        ));
    }
    if plan.dry_run {
        out.push_str("dry run: nothing is changed\n");
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    // --- the declaration order is the canonical order ---

    #[test]
    fn the_declaration_order_is_the_canonical_order() {
        // Whatever reorders the selection sorts by the derived Ord, so a
        // careless enum reorder would silently change the run order.
        assert!(Phase::Sparse < Phase::Compress);
        assert!(Phase::Compress < Phase::Dedup);
        assert_eq!(Phase::ALL, [Phase::Sparse, Phase::Compress, Phase::Dedup]);
    }

    // --- render: the plan text ---

    fn plan(phases: &[Phase], dry_run: bool) -> Plan {
        Plan {
            phases: phases.to_vec(),
            paths: vec![PathBuf::from("/data")],
            dry_run,
        }
    }

    #[test]
    fn the_plan_lists_the_selected_phases_one_line_each_in_order() {
        let text = render(&plan(&[Phase::Sparse, Phase::Dedup], true));
        assert!(
            text.contains("1. sparse: punch holes into zero runs"),
            "{text}"
        );
        assert!(text.contains("2. dedup: share identical blocks"), "{text}");
        assert!(!text.contains("compress"), "{text}");
        let one = text.find("1. sparse").expect("the sparse line");
        let two = text.find("2. dedup").expect("the dedup line");
        assert!(one < two, "{text}");
    }

    #[test]
    fn the_plan_names_the_order_and_the_targets() {
        let text = render(&plan(&Phase::ALL, true));
        assert!(
            text.contains("plan: sparse -> compress -> dedup (3 of 3 phases"),
            "{text}"
        );
        assert!(text.contains("targets: /data"), "{text}");
    }

    #[test]
    fn a_dry_run_promises_nothing_changes_and_a_wet_plan_does_not() {
        let dry = render(&plan(&Phase::ALL, true));
        assert!(dry.contains("dry run: nothing is changed"), "{dry}");
        let wet = render(&plan(&Phase::ALL, false));
        assert!(!wet.contains("dry run"), "{wet}");
    }

    #[test]
    fn several_targets_are_listed_together() {
        let p = Plan {
            phases: vec![Phase::Dedup],
            paths: vec![PathBuf::from("/a"), PathBuf::from("/b")],
            dry_run: false,
        };
        assert!(render(&p).contains("targets: /a, /b"));
    }
}
