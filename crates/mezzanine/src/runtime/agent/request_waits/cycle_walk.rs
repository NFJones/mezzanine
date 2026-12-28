//! Bounded traversal of a live functional graph. The adapter supplies a
//! revision-consistent edge lookup and an ordered cursor over possible roots.
//! Neither this walker nor its results grant authority to schedule a turn.

use std::collections::{BTreeMap, BTreeSet};

/// Maximum graph operations per slice, including path unwinding.
pub(super) const SLICE: usize = 256;

/// Continuation over one graph revision. Each vertex is entered and left at
/// most once. Only the current path and its exact membership are retained.
#[derive(Debug, Default)]
pub(super) struct Walk {
    root: Option<String>,
    next: Option<String>,
    path: Vec<String>,
    positions: BTreeMap<String, usize>,
    done: BTreeSet<String>,
    cycle_start: Option<usize>,
    unwinding: bool,
}

/// One bounded operation, or completion of the current revision.
#[derive(Debug, PartialEq, Eq)]
pub(super) enum Visit {
    More,
    /// A member of the current ring with its directed successor. `last`
    /// finishes that ring; nonmembers are never reported.
    Member {
        from: String,
        to: String,
        last: bool,
    },
    Finished,
}

impl Walk {
    /// Advances at most one root, edge, or member. The caller owns the slice
    /// limit and must discard the continuation when its revision changes.
    pub(super) fn advance(
        &mut self,
        root_after: impl FnOnce(Option<&str>) -> Option<String>,
        successor: impl FnOnce(&str) -> Option<String>,
    ) -> Visit {
        if self.unwinding {
            let Some(from) = self.path.pop() else {
                self.unwinding = false;
                self.next = None;
                return Visit::More;
            };
            self.positions.remove(&from);
            self.done.insert(from.clone());
            if let Some(start) = self.cycle_start {
                // `next` is the closing vertex for the first pop and the
                // immediately prior pop for every subsequent member.
                let to = self.next.replace(from.clone()).unwrap_or_default();
                let last = self.path.len() == start;
                if last {
                    self.cycle_start = None;
                }
                return Visit::Member { from, to, last };
            }
            return Visit::More;
        }
        let Some(id) = self.next.take() else {
            let Some(root) = root_after(self.root.as_deref()) else {
                return Visit::Finished;
            };
            self.root = Some(root.clone());
            self.next = Some(root);
            return Visit::More;
        };
        if let Some(&start) = self.positions.get(&id) {
            if self.path.len() - start >= 2 {
                self.cycle_start = Some(start);
                self.next = Some(id);
            }
            self.unwinding = true;
        } else if self.done.contains(&id) {
            self.unwinding = true;
        } else {
            self.next = successor(&id);
            self.positions.insert(id.clone(), self.path.len());
            self.path.push(id);
            self.unwinding = self.next.is_none();
        }
        Visit::More
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A long acyclic path into a ring, a disjoint ring and a self edge
    /// terminate using bounded slices. Only exact ring edges are reported.
    #[test]
    fn request_cycle_walk_is_bounded_and_reports_disjoint_rings_only() {
        let id = |index: usize| format!("{index:04}");
        let mut graph = (0..4091)
            .map(|index| (id(index), id(index + 1)))
            .collect::<BTreeMap<_, _>>();
        graph.insert(id(4091), id(4090));
        graph.insert(id(4092), id(4093));
        graph.insert(id(4093), id(4094));
        graph.insert(id(4094), id(4092));
        graph.insert(id(4095), id(4095));
        let mut walk = Walk::default();
        let mut members = BTreeMap::new();
        let mut rings = 0;
        let mut lookups = 0;
        for slice in 0..100 {
            let before = lookups;
            for _ in 0..SLICE {
                match walk.advance(
                    |after| {
                        match after {
                            Some(after) => graph
                                .range::<str, _>((
                                    std::ops::Bound::Excluded(after),
                                    std::ops::Bound::Unbounded,
                                ))
                                .next(),
                            None => graph.first_key_value(),
                        }
                        .map(|(id, _)| id.clone())
                    },
                    |id| {
                        lookups += 1;
                        graph.get(id).cloned()
                    },
                ) {
                    Visit::Member { from, to, last } => {
                        assert!(members.insert(from, to).is_none());
                        rings += usize::from(last);
                    }
                    Visit::More => {}
                    Visit::Finished => {
                        assert!(slice > 1);
                        assert_eq!(lookups, 4096);
                        assert_eq!(rings, 2);
                        assert_eq!(
                            members,
                            graph
                                .range(id(4090)..id(4095))
                                .map(|(k, v)| (k.clone(), v.clone()))
                                .collect()
                        );
                        return;
                    }
                }
            }
            assert!(lookups - before <= SLICE);
        }
        panic!("walk did not terminate in a linear number of slices");
    }
}
