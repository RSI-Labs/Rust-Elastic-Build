use serde::{Deserialize, Serialize};

/// One live cache artifact evaluated by the cost-aware collector.
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct GcCandidate {
    pub id: String,
    pub size_bytes: u64,
    pub refs: u64,
    /// Historical maximum number of references.  Useful for deciding which
    /// trash entry is least valuable.
    pub peak_refs: u64,
    pub rebuild_cost_ms: u64,
    pub last_used_at: u64,
    pub pinned: bool,
    pub leased: bool,
    /// Number of currently valid reverse-map locations that still exist on
    /// disk (or are reported by an online remote client).
    pub locations: u64,
    /// True when another *live* artifact depends on this one.
    pub has_live_dependents: bool,
}

const REF_WEIGHT: i64 = 100_000;
const PEAK_REF_WEIGHT: i64 = 1_000;
const MAX_REBUILD_WEIGHT: i64 = 20_000;
const RECENT_1H_BONUS: i64 = 4_000;
const RECENT_1D_BONUS: i64 = 1_000;

/// Higher means more valuable / more expensive to lose.  The collector always
/// removes the lowest-scoring eligible artifact first.  References dominate
/// the score; rebuild cost and recency break ties; large artifacts receive a
/// small penalty so that, all else equal, collection frees more space.
pub fn retention_score(candidate: &GcCandidate, now_ms: u64) -> i64 {
    let age_secs = now_ms.saturating_sub(candidate.last_used_at) / 1_000;
    let recency = if age_secs < 3_600 {
        RECENT_1H_BONUS
    } else if age_secs < 86_400 {
        RECENT_1D_BONUS
    } else {
        0
    };
    let rebuild = ((candidate.rebuild_cost_ms / 50).min(MAX_REBUILD_WEIGHT as u64)) as i64;
    let size_penalty = (candidate.size_bytes / (1024 * 1024)) as i64;
    candidate.refs as i64 * REF_WEIGHT
        + candidate.peak_refs as i64 * PEAK_REF_WEIGHT
        + rebuild
        + recency
        - size_penalty
}

/// An artifact can only be removed when nothing pins, leases or uses it.
pub fn eligible_for_removal(candidate: &GcCandidate, pins_enabled: bool) -> bool {
    !candidate.leased
        && !candidate.has_live_dependents
        && (!candidate.pinned || !pins_enabled)
        && candidate.refs == 0
        && candidate.locations == 0
}

/// Select candidates to remove until at least `bytes_to_free` is reclaimed.
pub fn choose_victims(
    candidates: &[GcCandidate],
    bytes_to_free: u64,
    now_ms: u64,
    pins_enabled: bool,
) -> Vec<String> {
    let mut eligible: Vec<(i64, &GcCandidate)> = candidates
        .iter()
        .filter(|candidate| eligible_for_removal(candidate, pins_enabled))
        .map(|candidate| (retention_score(candidate, now_ms), candidate))
        .collect();
    eligible.sort_by(|left, right| {
        left.0
            .cmp(&right.0)
            .then_with(|| right.1.size_bytes.cmp(&left.1.size_bytes))
            .then_with(|| left.1.id.cmp(&right.1.id))
    });
    let mut freed = 0;
    let mut victims = Vec::new();
    for (_, candidate) in eligible {
        if freed >= bytes_to_free && bytes_to_free != 0 {
            break;
        }
        freed = freed.saturating_add(candidate.size_bytes);
        victims.push(candidate.id.clone());
    }
    victims
}

#[cfg(test)]
mod tests {
    use super::*;

    fn candidate(id: &str, size: u64, rebuild: u64, age_ms: u64) -> GcCandidate {
        GcCandidate {
            id: id.into(),
            size_bytes: size,
            refs: 0,
            peak_refs: 0,
            rebuild_cost_ms: rebuild,
            last_used_at: 1_000_000u64.saturating_sub(age_ms),
            pinned: false,
            leased: false,
            locations: 0,
            has_live_dependents: false,
        }
    }

    #[test]
    fn expensive_rebuilds_are_kept_longer() {
        let now = 1_000_000;
        let cheap = candidate("cheap", 100, 1, 48 * 3600 * 1000);
        let expensive = candidate("expensive", 100, 10_000_000, 48 * 3600 * 1000);
        assert!(retention_score(&expensive, now) > retention_score(&cheap, now));
        let victims = choose_victims(&[cheap, expensive], 100, now, true);
        assert_eq!(victims, vec!["cheap"]);
    }

    #[test]
    fn pinned_and_leased_artifacts_are_never_victims() {
        let now = 1_000_000;
        let mut pinned = candidate("pinned", 100, 0, 0);
        pinned.pinned = true;
        let mut leased = candidate("leased", 100, 0, 0);
        leased.leased = true;
        let mut depended_on = candidate("depended", 100, 0, 0);
        depended_on.has_live_dependents = true;
        let victims = choose_victims(&[pinned, leased, depended_on], 1000, now, true);
        assert!(victims.is_empty());
    }

    #[test]
    fn pins_stop_protecting_when_disabled() {
        let now = 1_000_000;
        let mut pinned = candidate("pinned", 100, 0, 0);
        pinned.pinned = true;
        assert!(choose_victims(std::slice::from_ref(&pinned), 100, now, true).is_empty());
        assert_eq!(
            choose_victims(&[pinned], 100, now, false),
            vec!["pinned".to_string()]
        );
    }

    #[test]
    fn live_locations_protect_artifacts() {
        let now = 1_000_000;
        let mut located = candidate("located", 100, 0, 0);
        located.locations = 2;
        assert!(choose_victims(&[located], 100, now, true).is_empty());
    }

    #[test]
    fn referenced_artifacts_are_not_victims() {
        let now = 1_000_000;
        let mut used = candidate("used", 100, 0, 0);
        used.refs = 1;
        assert!(choose_victims(&[used], 100, now, true).is_empty());
    }

    #[test]
    fn larger_artifacts_win_size_ties() {
        let now = 1_000_000;
        let small = candidate("small", 10, 0, 0);
        let large = candidate("large", 10_000, 0, 0);
        let victims = choose_victims(&[small, large], 5000, now, true);
        assert_eq!(victims, vec!["large"]);
    }
}
