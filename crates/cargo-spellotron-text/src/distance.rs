// Copyright (c) Microsoft Corporation.
// Licensed under the MIT License.

//! How far one word is from another.
//!
//! This bounded spelling metric counts the slips people make while typing and stops once two words
//! are too far apart to be useful suggestions.

use core::mem;

/// Returns the bounded edit distance between two words.
///
/// Edit distance with adjacent transpositions counted as one edit rather than two, because swapping
/// two letters is the mistake people actually make: `alpah` for `alpha` is one slip of the fingers,
/// and a metric that scores it as two puts it out of reach of a tolerance that has to stay tight.
/// The bound is not an optimization so much as the definition of the answer: a name twenty edits
/// away is not a suggestion, and computing how far away it is exactly would be work spent on a
/// number nobody sees.
///
/// # Examples
///
/// ```
/// use cargo_spellotron_text::edits;
///
/// assert_eq!(edits("alpah", "alpha", 1), Some(1));
/// assert_eq!(edits("spell", "dictionary", 2), None);
/// ```
#[must_use]
pub fn edits(left: &str, right: &str, allowed: usize) -> Option<usize> {
    if
    // #[gamma::skip(cond.always_false, tag = "equivalent", reason = "Disabling the ASCII path computes the same distance over chars: each ASCII byte is exactly one Unicode scalar. Only allocation/dispatch changes.")]
    left.is_ascii() && right.is_ascii() {
        return bounded(left.as_bytes(), right.as_bytes(), allowed);
    }

    let left: Vec<char> = left.chars().collect();
    let right: Vec<char> = right.chars().collect();

    bounded(&left, &right, allowed)
}

/// Computes optimal-string-alignment distance inside the only diagonals that can meet the bound.
fn bounded<T: Eq>(left: &[T], right: &[T], allowed: usize) -> Option<usize> {
    let (mut left, mut right) = trim_equal_ends(left, right);

    if
    // #[gamma::skip(cond.always_false, tag = "equivalent", reason = "The length-difference guard is only an early rejection: every insertion/deletion changes length by one and substitution/transposition do not. If it is bypassed with difference>allowed, the row band becomes empty/outside and the unchanged bounded recurrence/final threshold still returns None.")]
    left.len().abs_diff(right.len()) > allowed {
        return None;
    }

    if
    // #[gamma::skip(cond.always_false, cond.always_true, cond.negate, relational.gt_to_ge, relational.gt_to_lt, tag = "equivalent", reason = "Swapping the inputs (always, never, reversing the comparison, or on equality) only chooses the shorter row-storage dimension. Optimal-string-alignment edit distance is symmetric; the same diagonal-band recurrence with unit insertion/deletion/transposition costs gives the same answer in either orientation. Capacity allocation is not observable in this contract.")]
    left.len() > right.len() {
        // #[gamma::skip(stmt.delete_call, tag = "equivalent", reason = "Swapping the inputs (always, never, reversing the comparison, or on equality) only chooses the shorter row-storage dimension. Optimal-string-alignment edit distance is symmetric; the same diagonal-band recurrence with unit insertion/deletion/transposition costs gives the same answer in either orientation. Capacity allocation is not observable in this contract.")]
        mem::swap(&mut left, &mut right);
    }

    if
    // #[gamma::skip(cond.always_false, tag = "equivalent", reason = "Without the empty-left fast return, the initialized zero column computes row=right.len() with no inner nonzero columns. The length-difference guard already rejected an excessive bound; the exact same Some(right.len()) follows. If both are empty, initialized previous[0]=0 is returned.")]
    left.is_empty() {
        return (right.len() <= allowed).then_some(right.len());
    }

    let outside = allowed.saturating_add(
        // #[gamma::skip(literal.int_increment, tag = "equivalent", reason = "Changing the outside sentinel from allowed+1 to allowed+2 keeps it strictly above allowed (except saturating MAX, where both are MAX). Costs saturate and only values <=allowed are observable; the extra sentinel value cannot improve an accepted path.")]
        1,
    );
    let capacity = allowed
        .saturating_mul(
            // #[gamma::skip(literal.int_decrement, literal.int_increment, literal.int_to_zero, tag = "equivalent", reason = "This expression controls only Vec::with_capacity. All row elements are subsequently pushed/extended and Vec grows as needed; capacity is never used as a logical row bound. Distance and return threshold are unchanged.")]
            2,
        )
        .saturating_add(
            // #[gamma::skip(literal.int_decrement, literal.int_increment, tag = "equivalent", reason = "This expression controls only Vec::with_capacity. All row elements are subsequently pushed/extended and Vec grows as needed; capacity is never used as a logical row bound. Distance and return threshold are unchanged.")]
            1,
        )
        .min(left.len().saturating_add(
            // #[gamma::skip(literal.int_decrement, literal.int_increment, tag = "equivalent", reason = "This expression controls only Vec::with_capacity. All row elements are subsequently pushed/extended and Vec grows as needed; capacity is never used as a logical row bound. Distance and return threshold are unchanged.")]
            1,
        ));

    let mut two_back = Row::with_capacity(capacity);
    let mut previous = Row::with_capacity(capacity);
    let mut current = Row::with_capacity(capacity);

    // #[gamma::skip(stmt.delete_call, tag = "equivalent", reason = "previous was just created with start=0 and empty values. reset(0) only reassigns that same start and clears an already-empty Vec; deleting it leaves exactly the initialized state.")]
    previous.reset(0);
    previous.values.extend(0..=left.len().min(allowed));

    for row in 1..=right.len() {
        let start = row.saturating_sub(allowed);
        let end = row.saturating_add(allowed).min(left.len());
        current.reset(start);

        for column in start..=end {
            if column == 0 {
                current.values.push(row);
                continue;
            }

            let substitution = previous
                .get(column.saturating_sub(1), outside)
                .saturating_add(usize::from(right[row - 1] != left[column - 1]));
            let deletion = previous.get(column, outside).saturating_add(1);
            let insertion = current.get(column.saturating_sub(1), outside).saturating_add(1);
            let mut best = substitution.min(deletion).min(insertion);

            if row > 1 && column > 1 && right[row - 1] == left[column - 2] && right[row - 2] == left[column - 1] {
                best = best.min(two_back.get(column - 2, outside).saturating_add(1));
            }

            current.values.push(best.min(outside));
        }

        if
        // #[gamma::skip(cond.always_false, tag = "equivalent", reason = "This is an early-abandonment optimization. Disabling it evaluates additional rows of the unchanged bounded recurrence; when every entry of a row already exceeds the allowance no accepted alignment can pass through that row, so the unchanged final bound still returns None.")]
        current.values.iter().all(|&distance| distance > allowed) {
            return None;
        }

        mem::swap(&mut two_back, &mut previous);
        mem::swap(&mut previous, &mut current);
    }

    let distance = previous.get(left.len(), outside);

    (distance <= allowed).then_some(distance)
}

/// Removes characters that cannot contribute to an edit.
fn trim_equal_ends<'a, T: Eq>(left: &'a [T], right: &'a [T]) -> (&'a [T], &'a [T]) {
    let prefix = left.iter().zip(right).take_while(|(left, right)| left == right).count();
    let left = &left[prefix..];
    let right = &right[prefix..];

    let suffix = left
        .iter()
        .rev()
        .zip(right.iter().rev())
        .take_while(|(left, right)| left == right)
        .count();

    (
        &left[..left.len().saturating_sub(suffix)],
        &right[..right.len().saturating_sub(suffix)],
    )
}

/// One shifted distance row; columns outside `values` are known to exceed the bound.
struct Row {
    start: usize,
    values: Vec<usize>,
}

impl Row {
    // #[gamma::skip(parameter.default_shadow, tag = "equivalent", reason = "This expression controls only Vec::with_capacity. All row elements are subsequently pushed/extended and Vec grows as needed; capacity is never used as a logical row bound. Distance and return threshold are unchanged.")]
    fn with_capacity(capacity: usize) -> Self {
        Self {
            start:
            // #[gamma::skip(literal.int_increment, tag = "equivalent", reason = "The constructor start is overwritten by previous.reset(0) and current.reset(start) before populated rows are read. The only initially unreset row, two_back, has an empty values vector, so any start value returns the same outside sentinel until a populated row is swapped into it.")]
            0,
            values: Vec::with_capacity(capacity),
        }
    }

    fn reset(&mut self, start: usize) {
        self.start = start;
        self.values.clear();
    }

    fn get(&self, column: usize, outside: usize) -> usize {
        column
            .checked_sub(self.start)
            .and_then(|offset| self.values.get(offset))
            .copied()
            .unwrap_or(
                // #[gamma::skip(expr.decrement, tag = "equivalent", reason = "Returning outside-1 makes a missing cell equal allowed instead of allowed+1. Missing insertion/deletion/transposition predecessors are always incremented by 1, so still cannot give an accepted <=allowed path. A substitution diagonal for an evaluated (row,column) with column>0 is always inside the prior row band: (column-1)-(row-1)=column-row; initial row 0 also contains every required diagonal. Thus a zero-cost substitution never reads a missing cell.")]
                outside,
            )
    }
}
