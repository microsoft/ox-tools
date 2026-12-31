// Copyright (c) Microsoft Corporation.
// Licensed under the MIT License.

//! Assigning a mutant to one shard of a split run, stably across runs and shard counts.

use core::fmt;
use core::num::NonZeroU32;
use std::borrow::Cow;

use crate::elements::ShardInfo;
use crate::error::{Error, error};

#[derive(Debug, PartialEq, Eq)]
enum WeightFailure {
    Count { expected: u32, supplied: usize },
    Zero { index: usize },
    Overflow { index: usize },
}

impl fmt::Display for WeightFailure {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Count { expected, supplied } => write!(
                f,
                "the number of shard weights must equal the shard count: expected {expected}, got {supplied}"
            ),
            Self::Zero { index } => write!(f, "shard weights must all be positive: weight at index {index} is zero"),
            Self::Overflow { index } => write!(f, "the sum of shard weights exceeds u32::MAX at index {index}"),
        }
    }
}

#[ohno::error]
#[display("{reason}")]
pub(crate) struct InvalidWeights {
    reason: WeightFailure,
}

impl From<InvalidWeights> for Error {
    fn from(cause: InvalidWeights) -> Self {
        Self::from_diagnostic(cause.to_string(), cause).usage()
    }
}

/// Returns the number of virtual slots, one per shard when no weights were specified.
pub(crate) fn validate_weights(count: u32, weights: &[u32]) -> Result<u32, InvalidWeights> {
    if weights.is_empty() {
        return Ok(count);
    }
    if usize::try_from(count).ok() != Some(weights.len()) {
        return Err(InvalidWeights::new(WeightFailure::Count {
            expected: count,
            supplied: weights.len(),
        }));
    }
    if let Some(index) = weights.iter().position(|weight| *weight == 0) {
        return Err(InvalidWeights::new(WeightFailure::Zero { index }));
    }
    weights.iter().enumerate().try_fold(0_u32, |sum, (index, weight)| {
        sum.checked_add(*weight)
            .ok_or_else(|| InvalidWeights::new(WeightFailure::Overflow { index }))
    })
}

/// A validated physical shard and its raw weights, in zero-based shard-index order.
#[derive(Debug)]
pub(crate) struct Partition<'a> {
    count: u32,
    index: u32,
    weights: Cow<'a, [u32]>,
    slots: ShardSlots,
}

impl<'a> Partition<'a> {
    pub(crate) fn resolve(count: Option<u32>, index: Option<u32>, weights: Cow<'a, [u32]>) -> crate::Result<Option<Self>> {
        let count = if count.is_none() && !weights.is_empty() {
            // #[gamma::skip(try.propagate_to_unwrap, tag = "native-boundary", reason = "Conversion failure requires more than u32::MAX weights, occupying at least 16GiB. A boundary test must not allocate this vector.")]
            Some(u32::try_from(weights.len()).map_err(|cause| error!("too many shard weights").caused_by(cause).usage())?)
        } else {
            count
        };
        let Some(count) = count else {
            return match index {
                None => Ok(None),
                Some(index) => Err(error!(
                    "a shard index of {index} was set without a shard count; a shard is both, so pass `--shard-count` or set `count` in the `[shard]` table"
                )
                .usage()),
            };
        };
        let total = validate_weights(count, &weights)?;
        let Some(index) = index else {
            return Err(error!(
                "a shard count of {count} was set without a shard index; a shard is both, so pass `--shard-index` or set `index` in the `[shard]` table"
            )
            .usage());
        };
        if count == 0 {
            return Err(error!("a shard count of 0 divides the population into nothing; it must be at least 1").usage());
        }
        if count > crate::merge::MAX_SHARDS {
            return Err(error!(
                "a shard count of {count} is more than the {} a merge will account for; a rotation that large cannot be merged back together",
                crate::merge::MAX_SHARDS
            )
            .usage());
        }
        if index >= count {
            return Err(error!(
                "shard index {index} is out of range for a shard count of {count}; valid indices are 0..{}",
                count - 1
            )
            .usage());
        }

        // Empty weights preserve the count-only partition. Raw weights define contiguous
        // ranges: scaling them changes the hash width and can change assignments.
        let (start, width) = if weights.is_empty() {
            (index, 1)
        } else {
            let index = usize::try_from(index).expect("the index is below the validated weight list length");
            (weights[..index].iter().sum(), weights[index])
        };
        let slots = ShardSlots {
            total: NonZeroU32::new(total).expect("a positive shard count and positive weights guarantee at least one slot"),
            start,
            end: start + width,
        };
        Ok(Some(Self {
            count,
            index,
            weights,
            slots,
        }))
    }

    pub(crate) const fn pair(&self) -> (u32, u32) {
        (self.count, self.index)
    }

    pub(crate) const fn slots(&self) -> ShardSlots {
        self.slots
    }

    pub(crate) fn into_info(self) -> ShardInfo {
        ShardInfo {
            count: self.count,
            index: self.index,
            weights: self.weights.into_owned(),
        }
    }
}

/// Only the selected range is needed while scanning, regardless of the number of weights.
#[derive(Debug, Clone, Copy)]
pub(crate) struct ShardSlots {
    total: NonZeroU32,
    start: u32,
    end: u32,
}

impl ShardSlots {
    pub(super) fn contains(self, id: &str) -> bool {
        (self.start..self.end).contains(&shard_of(id, self.total))
    }
}

/// Assigns a mutant to a shard.
///
/// This uses jump consistent hashing rather than `hash % count`, because the two behave very
/// differently when the shard count changes. With a modulus, bumping a nightly job from 8 shards
/// to 9 reshuffles roughly 8/9 of all mutants into different shards; with jump consistent hashing
/// only the fraction that must move does. Shard membership is therefore something a team can
/// reason about across a config change instead of a fresh random assignment each time.
#[must_use]
pub fn shard_of(id: &str, count: NonZeroU32) -> u32 {
    let count = count.get();
    if
    // #[gamma::skip(cond.always_false, reason = "Removing count==1 fast return executes jump hash normally. First iteration sets candidate=0 and next>=1, so count1 still returns0.", tag = "equivalent")]
    count ==
    // #[gamma::skip(literal.int_decrement, reason = "Removing count==1 fast return executes jump hash normally. First iteration sets candidate=0 and next>=1, so count1 still returns0.", tag = "equivalent")]
    1
    {
        return 0;
    }

    let mut key = fnv1a(id.as_bytes());
    let mut candidate: i64 =
    // #[gamma::skip(unary.remove_neg, reason = "count is nonzero and next starts0, so the loop always executes once and overwrites candidate with next before reading candidate. Initial candidate=-1,0,1,2 are unobserved.", tag = "equivalent")]
    -
    // #[gamma::skip(literal.int_decrement, literal.int_increment, reason = "count is nonzero and next starts0, so the loop always executes once and overwrites candidate with next before reading candidate. Initial candidate=-1,0,1,2 are unobserved.", tag = "equivalent")]
    1;
    let mut next: i64 = 0;

    while next < i64::from(count) {
        let previous = next;
        candidate = next;
        key = key.wrapping_mul(2_862_933_555_777_941_757).wrapping_add(1);

        #[expect(clippy::cast_precision_loss, reason = "only the leading bits steer the choice")]
        let divisor = ((key >> 33).wrapping_add(1)) as f64;

        #[expect(clippy::cast_precision_loss, reason = "the operand is a small shard ordinal")]
        let scaled = ((candidate + 1) as f64) * (f64::from(1_u32 << 31) / divisor);

        #[expect(clippy::cast_possible_truncation, reason = "the value is bounded by the shard count")]
        {
            next = scaled as i64;
        }
        assert!(
            next > previous,
            "jump hashing must advance beyond the previous candidate on each iteration"
        );
    }

    u32::try_from(candidate.max(0)).unwrap_or(
        // #[gamma::skip(literal.int_increment, reason = "candidate is selected from nonnegative next<count<=u32::MAX; candidate.max(0) fits u32. unwrap_or fallback0/1 cannot execute.", tag = "equivalent")]
        0,
    )
}

/// FNV-1a, used only to turn an id into a shard key.
const fn fnv1a(bytes: &[u8]) -> u64 {
    let mut hash = 0xcbf2_9ce4_8422_2325_u64;
    let mut index = 0;

    while index < bytes.len() {
        hash ^= bytes[index] as u64;
        hash = hash.wrapping_mul(0x0000_0100_0000_01b3);
        index += 1;
    }

    hash
}

#[cfg(test)]
#[cfg_attr(coverage_nightly, coverage(off))]
mod tests {
    use super::*;

    #[test]
    fn absent_and_all_one_weights_preserve_unweighted_assignments() {
        let count = NonZeroU32::new(2).unwrap();
        for weights in [&[1, 1][..], &[]] {
            for index in 0..count.get() {
                let shard = Partition::resolve(Some(count.get()), Some(index), weights.into()).unwrap().unwrap();
                for value in 0..10_000 {
                    let id = format!("{value:012x}");
                    assert_eq!(shard.slots().contains(&id), shard_of(&id, count) == index);
                }
            }
        }
    }

    #[test]
    fn weighted_ranges_partition_every_virtual_slot() {
        for (weights, owners) in [(&[3, 1][..], &[0, 0, 0, 1][..]), (&[2, 3, 2][..], &[0, 0, 1, 1, 1, 2, 2][..])] {
            let slots = NonZeroU32::new(u32::try_from(owners.len()).unwrap()).unwrap();
            let shards: Vec<_> = (0..u32::try_from(weights.len()).unwrap())
                .map(|index| Partition::resolve(None, Some(index), weights.into()).unwrap().unwrap().slots())
                .collect();
            let mut totals = vec![0_usize; weights.len()];
            let mut seen = vec![false; owners.len()];
            for value in 0..10_000 {
                let id = format!("{value:012x}");
                let slot = usize::try_from(shard_of(&id, slots)).unwrap();
                seen[slot] = true;
                for (index, shard) in shards.iter().enumerate() {
                    let selected = shard.contains(&id);
                    assert_eq!(selected, index == owners[slot], "{id} in slot {slot}");
                    totals[index] += usize::from(selected);
                }
            }
            assert!(seen.iter().all(|seen| *seen));
            if weights == [3, 1] {
                assert!((7_200..7_800).contains(&totals[0]), "{totals:?}");
            }
            assert_eq!(totals.iter().sum::<usize>(), 10_000);
        }
    }

    #[test]
    fn validates_shard_weight_count_values_and_sum() {
        use core::error::Error as _;

        validate_weights(2, &[u32::MAX - 1, 1]).unwrap();
        for (weights, error, detail) in [
            (&[0, 1][..], WeightFailure::Zero { index: 0 }, "index 0"),
            (&[1][..], WeightFailure::Count { expected: 2, supplied: 1 }, "expected 2, got 1"),
            (&[u32::MAX, 1][..], WeightFailure::Overflow { index: 1 }, "index 1"),
        ] {
            assert_eq!(validate_weights(2, weights).unwrap_err().reason, error);
            let failure = Partition::resolve(Some(2), Some(0), weights.into()).unwrap_err();
            assert!(failure.is_usage());
            assert!(failure.message().contains(detail), "{failure}");
            assert_eq!(failure.source().unwrap().downcast_ref::<InvalidWeights>().unwrap().reason, error);
        }
    }

    #[test]
    fn oct25_jump_assignments_match_an_integer_quotient_oracle_with_bounded_progress() {
        for value in 0..512 {
            let id = format!("{value:012x}");
            for count in [2, 3, 5, 7, 257, 65_535] {
                let mut key = id.bytes().fold(0xcbf2_9ce4_8422_2325_u64, |hash, byte| {
                    (hash ^ u64::from(byte)).wrapping_mul(0x0000_0100_0000_01b3)
                });
                let mut expected = 0_u64;
                let mut jump = 0_u64;
                while jump < u64::from(count) {
                    expected = jump;
                    key = key.wrapping_mul(2_862_933_555_777_941_757).wrapping_add(1);
                    jump = ((expected + 1) << 31) / ((key >> 33) + 1);
                }
                assert_eq!(u64::from(shard_of(&id, NonZeroU32::new(count).unwrap())), expected, "{id}/{count}");
            }
        }
    }

    #[test]
    fn survivor_jump_hash_assignments_match_fixed_vectors_across_small_and_wide_rotations() {
        // Golden outputs from the unchanged implementation pin compatibility for empty and hex IDs
        // across small counts, powers of two, wide counts and the maximum representable count.
        let counts = [1, 2, 3, 7, 16, 257, 65_537, u32::MAX];
        for (id, expected) in [
            ("", [0, 1, 1, 1, 13, 90, 14_284, 2_595_306_538]),
            ("000000000000", [0, 0, 0, 5, 5, 5, 11_221, 3_683_456_029]),
            ("abcdefabcdef", [0, 0, 0, 6, 7, 25, 31_037, 451_876_351]),
            ("0123456789ab", [0, 1, 1, 6, 10, 86, 45_879, 360_330_067]),
            ("deadbeef1234", [0, 0, 0, 5, 8, 19, 59_604, 906_081_268]),
        ] {
            for (count, expected) in counts.into_iter().zip(expected) {
                assert_eq!(shard_of(id, NonZeroU32::new(count).unwrap()), expected, "{id} of {count}");
            }
        }
    }

    #[test]
    fn one_count_selects_shard_zero() {
        for id in ["a", "b", "deadbeef1234"] {
            assert_eq!(shard_of(id, NonZeroU32::MIN), 0);
        }
    }

    #[test]
    fn shards_are_always_in_range() {
        for count in 1_u32..=16 {
            let nonzero = NonZeroU32::new(count).expect("the range starts at one");
            for index in 0..500_u32 {
                let id = format!("mutant{index:04}");
                let shard = shard_of(&id, nonzero);

                assert!(shard < count, "{id} landed in shard {shard} of {count}");
            }
        }
    }

    #[test]
    fn sharding_is_deterministic() {
        let count = NonZeroU32::new(7).expect("seven is nonzero");
        assert_eq!(shard_of("abc123def456", count), shard_of("abc123def456", count));
    }

    #[test]
    fn every_mutant_lands_in_exactly_one_shard() {
        let ids: Vec<String> = (0..300).map(|index| format!("mutant{index:04}")).collect();

        for count in [2_u32, 5, 7, 16] {
            let nonzero = NonZeroU32::new(count).expect("the fixture counts are nonzero");
            let total: usize = (0..count)
                .map(|shard| ids.iter().filter(|id| shard_of(id, nonzero) == shard).count())
                .sum();

            assert_eq!(total, ids.len(), "shard count {count} lost or duplicated mutants");
        }
    }

    #[test]
    fn shards_are_reasonably_balanced() {
        let ids: Vec<String> = (0..2000).map(|index| format!("mutant{index:05}")).collect();
        let count = 8_u32;
        let nonzero = NonZeroU32::new(count).expect("eight is nonzero");
        let expected = ids.len() / count as usize;

        for shard in 0..count {
            let size = ids.iter().filter(|id| shard_of(id, nonzero) == shard).count();

            assert!(
                size > expected / 2 && size < expected * 2,
                "shard {shard} holds {size}, expected around {expected}"
            );
        }
    }

    #[test]
    fn growing_the_shard_count_moves_few_mutants() {
        // The whole reason for jump consistent hashing: a team that raises its nightly shard count
        // should keep most of its coverage history, not reshuffle everything.
        let ids: Vec<String> = (0..2000).map(|index| format!("mutant{index:05}")).collect();
        let eight = NonZeroU32::new(8).expect("eight is nonzero");
        let nine = NonZeroU32::new(9).expect("nine is nonzero");
        let moved = ids.iter().filter(|id| shard_of(id, eight) != shard_of(id, nine)).count();
        let total = ids.len();

        // A modulus would move about 8/9 of them.
        assert!(moved < total / 4, "{moved} of {total} mutants moved when growing 8 -> 9");
    }

    #[test]
    fn different_ids_can_land_in_different_shards() {
        let ids: Vec<String> = (0..100).map(|index| format!("mutant{index:04}")).collect();
        let count = NonZeroU32::new(4).expect("four is nonzero");
        let distinct: crate::HashSet<u32> = ids.iter().map(|id| shard_of(id, count)).collect();

        assert!(distinct.len() > 1, "sharding put everything in one shard");
    }
}
