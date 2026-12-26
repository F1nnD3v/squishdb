//! Distinct join keys for the cost estimate of the join planner.

use crate::index::splitmix64;

/// Rows read per join column. A table with fewer rows is counted in full.
const SAMPLE_ROWS: usize = 4096;

/// Estimates the number of distinct non-NULL keys among `len` rows, of which `key`
/// returns the hash.
///
/// The positions are pseudo-random but fixed, so a query keeps its plan. A regular step would read
/// one row of each run in a table sorted by the key and take every key for unique.
/// shortcut: the count of skewed keys is too low, read more rows if a plan suffers from it.
pub(crate) fn distinct_keys(len: usize, key: impl Fn(usize) -> Option<u64>) -> f64 {
    let mut positions: Vec<usize> = if len <= SAMPLE_ROWS {
        (0..len).collect()
    } else {
        (0..SAMPLE_ROWS as u64).map(|i| (splitmix64(i) % len as u64) as usize).collect()
    };
    positions.sort_unstable();
    positions.dedup();
    let mut keys: Vec<u64> = positions.iter().filter_map(|&i| key(i)).collect();
    keys.sort_unstable();
    let runs = || keys.chunk_by(|a, b| a == b);
    let seen = runs().count() as f64;
    let sampled = keys.len() as f64;
    let once = runs().filter(|run| run.len() == 1).count() as f64;
    if sampled == 0.0 {
        return 0.0;
    }
    // The first-order jackknife estimator of Haas and Stokes. It returns the count itself for a
    // full read, the count for keys that all repeat, and the row count for keys seen once each.
    let share = positions.len() as f64 / len as f64;
    seen * sampled / (sampled - once + once * share)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::index::hash_value;
    use crate::types::Value;

    fn estimate(count: i64, key: impl Fn(i64) -> Value) -> f64 {
        distinct_keys(count as usize, |i| hash_value(&key(i as i64)))
    }

    #[test]
    fn estimates_distinct_keys() {
        assert_eq!(estimate(0, Value::Integer), 0.0);
        assert_eq!(estimate(9000, |_| Value::Null), 0.0);
        assert_eq!(estimate(4000, |i| Value::Integer(i / 2)), 2000.0);
        assert_eq!(estimate(4000, |i| if i < 10 { Value::Integer(i) } else { Value::Null }), 10.0);
        assert_eq!(estimate(100_000, |i| Value::Integer(i % 25)), 25.0);
        let unique = estimate(100_000, Value::Integer);
        assert!((99_999.0..100_001.0).contains(&unique), "{unique}");
        // Sorted runs of four equal keys, as in a line item table.
        let runs = estimate(60_000, |i| Value::Integer(i / 4));
        assert!((12_000.0..18_000.0).contains(&runs), "{runs}");
    }
}
