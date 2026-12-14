//! Swarm weighting shared by the scenario-style targets.

use arbitrary::Unstructured;

/// Fixed per-scenario operation weights. A target selects one named workload
/// profile with a single byte, then uses this table for the whole scenario.
/// Profiles make prerequisites common, isolate coherent subsystems, and leave
/// almost all input entropy for operations and payloads.
pub struct SwarmWeights {
    weights: Vec<u32>,
    total: u32,
}

impl SwarmWeights {
    /// Weights over `kinds`: `enabled` kinds get a normal share, `boosted`
    /// ones four times that, every other kind none. Kinds are identities,
    /// such as op names, so a profile keeps its meaning when the table grows.
    pub fn profile<K: PartialEq + std::fmt::Debug>(
        kinds: &[K],
        enabled: &[K],
        boosted: &[K],
    ) -> Self {
        assert!(
            !kinds.is_empty(),
            "swarm profiles need at least one variant"
        );
        let index = |kind: &K| {
            kinds
                .iter()
                .position(|candidate| candidate == kind)
                .unwrap_or_else(|| panic!("swarm profile names unknown kind {kind:?}"))
        };
        let mut weights = vec![0u32; kinds.len()];
        for kind in enabled {
            weights[index(kind)] = 4;
        }
        for kind in boosted {
            weights[index(kind)] = 16;
        }
        assert!(
            weights.iter().any(|weight| *weight > 0),
            "swarm profile enables no kind"
        );
        let total = weights.iter().copied().sum();
        Self { weights, total }
    }

    pub fn uniform(n: usize) -> Self {
        assert!(n > 0, "uniform swarms need at least one variant");
        Self {
            weights: vec![1; n],
            total: n as u32,
        }
    }

    /// Sample a variant index, weighted by the selected profile.
    pub fn pick(&self, u: &mut Unstructured<'_>) -> arbitrary::Result<usize> {
        let pick = u.int_in_range(0u32..=self.total.saturating_sub(1))?;
        let mut acc = 0u32;
        for (i, &weight) in self.weights.iter().enumerate() {
            acc = acc.saturating_add(weight);
            if pick < acc {
                return Ok(i);
            }
        }
        Ok(self.weights.len() - 1)
    }
}
