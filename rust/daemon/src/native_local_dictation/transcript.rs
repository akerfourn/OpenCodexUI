/// Joins successive Whisper excerpts at the best matching overlap of their tokens.
pub(super) fn merge(excerpts: Vec<Vec<u32>>) -> Vec<u32> {
    let mut excerpts = excerpts.into_iter().filter(|tokens| !tokens.is_empty());
    let Some(mut pending) = excerpts.next() else {
        return Vec::new();
    };
    let mut result = Vec::new();
    for next in excerpts {
        let (left_end, right_start) = overlap(&pending, &next);
        result.extend_from_slice(&pending[..left_end]);
        pending = next[right_start..].to_vec();
    }
    result.extend(pending);
    result
}

/// Chooses the midpoint of the highest scoring alignment between adjoining excerpts.
fn overlap(left: &[u32], right: &[u32]) -> (usize, usize) {
    let mut best = 0.0;
    let mut cut = (left.len(), 0);
    for shift in 1..left.len() + right.len() {
        let left_from = left.len().saturating_sub(shift);
        let left_to = left.len().min(left.len() + right.len() - shift);
        let right_from = shift.saturating_sub(left.len());
        let right_to = shift.min(right.len());
        let matches = left[left_from..left_to]
            .iter()
            .zip(&right[right_from..right_to])
            .filter(|(left, right)| left == right)
            .count();
        let score = matches as f64 / shift as f64 + shift as f64 / 10_000.0;
        if matches > 1 && score > best {
            best = score;
            cut = ((left_from + left_to) / 2, (right_from + right_to) / 2);
        }
    }
    cut
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_merge_should_keep_one_copy_of_overlapping_tokens() {
        assert_eq!(
            merge(vec![vec![1, 2, 3], vec![2, 3, 4], vec![], vec![5]]),
            [1, 2, 3, 4, 5]
        );
    }
}
