//! Geometry of a disk row: how wide each partition box is on screen.

/// One box of a disk row, in disk order.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Slot {
    /// Index into `Disk::partitions`.
    Part(usize),
    /// Unallocated space.
    Gap { start: u64, len: u64 },
}

/// Widths of the boxes of one row, in points, from their sizes.
///
/// Every box gets at least `min`, and the rest of `total` is shared by size.
/// When `n * min` does not fit at all, the boxes share `total` equally and
/// are narrower than `min`; the caller then elides their labels instead of
/// letting the row overflow.
pub fn widths(sizes: &[u64], total: f32, min: f32) -> Vec<f32> {
    let n = sizes.len();
    if n == 0 {
        return Vec::new();
    }
    let n_f = n as f32;
    if n_f * min >= total {
        return vec![total / n_f; n];
    }
    let sum: f64 = sizes.iter().map(|&s| s as f64).sum();
    let free = (total - n_f * min) as f64;
    sizes
        .iter()
        .map(|&s| {
            let share = if sum > 0.0 {
                s as f64 / sum
            } else {
                1.0 / n as f64
            };
            min + (free * share) as f32
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn close(a: f32, b: f32) -> bool {
        (a - b).abs() < 0.01
    }

    #[test]
    fn widths_fill_the_row_and_respect_the_minimum() {
        let w = widths(&[100, 1, 899], 500.0, 40.0);
        assert!(w.iter().all(|&x| x >= 40.0 - 0.01));
        assert!(close(w.iter().sum::<f32>(), 500.0));
        assert!(w[2] > w[0] && w[0] > w[1] - 1.0);
    }

    #[test]
    fn a_tiny_partition_still_gets_the_minimum() {
        let w = widths(&[1, 1_000_000_000_000], 400.0, 60.0);
        assert!(close(
            w[0],
            60.0 + (400.0 - 120.0) * (1.0 / 1_000_000_000_001.0) as f32
        ));
        assert!(w[1] > 300.0);
    }

    #[test]
    fn too_many_boxes_share_the_row_equally() {
        let w = widths(&[1, 2, 3, 4, 5, 6], 300.0, 60.0);
        assert!(w.iter().all(|&x| close(x, 50.0)));
    }

    #[test]
    fn nothing_to_draw_is_nothing() {
        assert!(widths(&[], 300.0, 60.0).is_empty());
    }

    #[test]
    fn all_zero_sizes_split_evenly() {
        let w = widths(&[0, 0], 200.0, 20.0);
        assert!(close(w[0], 100.0) && close(w[1], 100.0));
    }
}
