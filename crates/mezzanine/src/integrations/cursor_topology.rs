//! Bounded classification of documented Cursor persistent command topologies.
//!
//! Only local process arguments observed by the native process owner enter this
//! pure classifier. Callers never retain, log, transport or persist argv. A
//! positive classification selects the server-pairing helper path; it grants no
//! enrollment, accounting or client authority by itself.

/// Documented long-lived Cursor command family.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum CursorTopology {
    /// `agent persist` and `agent persist --resume`, not management clients.
    Persist,
    /// Same-machine `agent worker` / `agent worker controller` daemons.
    Worker,
    /// Agent Client Protocol (`agent acp` / `--acp`) server sessions.
    Acp,
}

/// Matches the documented command position rather than scanning prompt or
/// option values for a mode word. This hint is not executable or peer proof.
#[cfg(any(target_os = "linux", test))]
fn classify(arguments: &[Vec<u8>]) -> Option<CursorTopology> {
    let [program, mode, rest @ ..] = arguments else {
        return None;
    };
    if !matches!(
        program.rsplit(|byte| *byte == b'/').next(),
        Some(b"agent" | b"cursor-agent")
    ) {
        return None;
    }
    let next = rest.first().map(Vec::as_slice);
    match mode.as_slice() {
        b"persist"
            if !matches!(
                next,
                Some(b"attach" | b"list" | b"stop" | b"worker" | b"acp" | b"--acp")
            ) =>
        {
            Some(CursorTopology::Persist)
        }
        b"worker" if !matches!(next, Some(b"debug" | b"persist" | b"acp" | b"--acp")) => {
            Some(CursorTopology::Worker)
        }
        b"acp" | b"--acp" if !matches!(next, Some(b"persist" | b"worker")) => {
            Some(CursorTopology::Acp)
        }
        _ => None,
    }
}

/// Returns only an inert topology from Linux's complete argument record.
/// Darwin can conservatively refuse a topology, not positively select one.
pub(crate) fn observed(pid: u32) -> Option<CursorTopology> {
    observe(pid).flatten()
}

/// Distinguishes unavailable arguments from observed, unsupported arguments.
pub(crate) fn observe(pid: u32) -> Option<Option<CursorTopology>> {
    #[cfg(target_os = "linux")]
    {
        mez_mux::process::classify_linux_process_arguments(pid, classify)
    }
    #[cfg(not(target_os = "linux"))]
    {
        let _ = pid;
        Some(None)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn args(values: &[&str]) -> Vec<Vec<u8>> {
        values
            .iter()
            .map(|value| value.as_bytes().to_vec())
            .collect()
    }

    #[test]
    fn cursor_topology_classifies_only_documented_persistent_forms() {
        for (values, expected) in [
            (vec!["agent", "persist"], Some(CursorTopology::Persist)),
            (
                vec!["/bin/cursor-agent", "persist", "--resume"],
                Some(CursorTopology::Persist),
            ),
            (vec!["agent", "persist", "attach"], None),
            (vec!["agent", "persist", "list"], None),
            (vec!["agent", "persist", "stop"], None),
            (vec!["agent", "--prompt", "worker"], None),
            (vec!["agent", "--", "acp"], None),
            (vec!["other", "worker"], None),
            (vec!["agent", "worker"], Some(CursorTopology::Worker)),
            (
                vec!["agent", "worker", "controller"],
                Some(CursorTopology::Worker),
            ),
            (vec!["agent", "acp"], Some(CursorTopology::Acp)),
            (vec!["agent", "--acp"], Some(CursorTopology::Acp)),
            (vec!["agent"], None),
            (vec!["agent", "chat"], None),
            (vec!["agent", "persist", "worker"], None),
            (vec!["persist"], None),
        ] {
            assert_eq!(classify(&args(&values)), expected, "{values:?}");
        }
    }
}
