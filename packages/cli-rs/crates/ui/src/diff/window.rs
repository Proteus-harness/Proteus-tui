//! Only mounted diff chunks own a render handle. Neighbouring viewports keep their common widgets.
use std::collections::VecDeque;
use std::ops::Range;

/// The old one-chunk overscan on either side, clipped to real slots. Normalise empty windows.
pub(super) fn window(top: i64, height: i64, size: i64, chunks: usize) -> Range<usize> {
    let clip = |value: i64| (value.max(0) as u64).min(chunks as u64) as usize;
    let first = clip(top.div_euclid(size) - 1);
    let end = clip(top.saturating_add(height).div_euclid(size) + 2);
    if first < end { first..end } else { 0..0 }
}

pub(super) struct Mounted<T> {
    first: usize,
    items: VecDeque<T>,
}

impl<T> Default for Mounted<T> {
    fn default() -> Self {
        Self { first: 0, items: VecDeque::new() }
    }
}

impl<T> Mounted<T> {
    pub(super) fn items(&self) -> impl Iterator<Item = &T> {
        self.items.iter()
    }

    pub(super) fn show(
        &mut self,
        next: Range<usize>,
        mut mount: impl FnMut(usize) -> T,
        mut unmount: impl FnMut(usize),
    ) -> bool {
        let old = self.first..self.first + self.items.len();
        if old == next {
            return false;
        }
        // Drop both outgoing fringes before allocating any incoming highlight/code widgets.
        for i in old.start..old.end.min(next.start) {
            unmount(i);
            self.items.pop_front();
        }
        for i in (old.start.max(next.end)..old.end).rev() {
            unmount(i);
            self.items.pop_back();
        }
        for i in (next.start..next.end.min(old.start)).rev() {
            self.items.push_front(mount(i));
        }
        for i in next.start.max(old.end)..next.end {
            self.items.push_back(mount(i));
        }
        self.first = next.start;
        true
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::cell::RefCell;
    use std::collections::BTreeSet;

    #[test]
    fn mount_windows_match_all_slots_and_keep_overlapping_widgets() {
        for n in [0, 1, 4, 40] {
            let inputs = [
                (0, 0),
                (0, 24),
                (127, 24),
                (128, 24),
                (511, 1),
                (384, 0),
                (0, i32::MAX as i64),
                (512, 0),
                (-256, 1),
                (i64::MAX, 1),
                (i64::MIN, 1),
                (0, -512),
                (128, 20),
            ];
            let expected = |top: i64, height: i64| -> Vec<usize> {
                let range = (top.div_euclid(128) - 1)..=(top.saturating_add(height).div_euclid(128) + 1);
                (0..n).filter(|i| range.contains(&(*i as i64))).collect()
            };
            for &(left, h) in &inputs {
                for &(right, k) in &inputs {
                    let mut visible = Mounted::default();
                    visible.show(window(left, h, 128, n), |i| (i, 1), |_| panic!("unexpected old mount"));
                    let before = expected(left, h);
                    let after = expected(right, k);
                    let mounted: RefCell<BTreeSet<usize>> = RefCell::new(before.iter().copied().collect());
                    let changed = visible.show(
                        window(right, k, 128, n),
                        |i| {
                            assert!(mounted.borrow_mut().insert(i), "remounted retained widget");
                            (i, 2)
                        },
                        |i| {
                            assert!(mounted.borrow_mut().remove(&i), "unmounted absent widget");
                        },
                    );
                    assert_eq!(changed, before != after);
                    assert_eq!(
                        visible.items().copied().collect::<Vec<_>>(),
                        after.iter().map(|i| (*i, if before.contains(i) { 1 } else { 2 })).collect::<Vec<_>>()
                    );
                    assert_eq!(mounted.into_inner().into_iter().collect::<Vec<_>>(), after);
                }
            }
        }
    }
}
