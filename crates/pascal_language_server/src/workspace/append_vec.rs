use std::sync::{
    OnceLock,
    atomic::{AtomicU32, Ordering},
};

const FIRST_BUCKET_BITS: u32 = 6;
const BUCKETS: usize = 26;

/// A list that grows while other threads read it without taking a lock. Units, contexts and parse
/// results are looked up by index all the time, from all threads.
pub(super) struct AppendVec<T> {
    buckets: [OnceLock<Box<[OnceLock<T>]>>; BUCKETS],
    length: AtomicU32,
}

impl<T> Default for AppendVec<T> {
    fn default() -> Self {
        Self {
            buckets: [const { OnceLock::new() }; BUCKETS],
            length: AtomicU32::new(0),
        }
    }
}

/// The bucket and the position inside of it. Each bucket is twice as long as the one before.
fn position(index: u32) -> (usize, usize) {
    let shifted = u64::from(index) + (1 << FIRST_BUCKET_BITS);
    let highest_bit = shifted.ilog2();
    (
        (highest_bit - FIRST_BUCKET_BITS) as usize,
        (shifted - (1 << highest_bit)) as usize,
    )
}

impl<T> AppendVec<T> {
    pub fn push(&self, value: T) -> u32 {
        let index = self.length.fetch_add(1, Ordering::AcqRel);
        let (bucket, offset) = position(index);
        if let Some(cell) = self.buckets.get(bucket).and_then(|cells| {
            cells
                .get_or_init(|| {
                    let length = 1 << (bucket + FIRST_BUCKET_BITS as usize);
                    std::iter::repeat_with(OnceLock::new).take(length).collect()
                })
                .get(offset)
        }) {
            // The index is new, so nobody else writes to the cell.
            cell.get_or_init(|| value);
        }
        index
    }

    pub fn get(&self, index: u32) -> Option<&T> {
        let (bucket, offset) = position(index);
        self.buckets.get(bucket)?.get()?.get(offset)?.get()
    }

    pub fn iter(&self) -> impl Iterator<Item = &T> {
        (0..self.length.load(Ordering::Acquire)).filter_map(|index| self.get(index))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn keeps_values_at_their_index() {
        let list = AppendVec::default();
        std::thread::scope(|scope| {
            for thread in 0..4 {
                let list = &list;
                scope.spawn(move || {
                    for number in 0..5_000 {
                        let value = thread * 10_000 + number;
                        let index = list.push(value);
                        assert_eq!(list.get(index), Some(&value));
                    }
                });
            }
        });
        assert_eq!(list.iter().count(), 20_000);
        assert_eq!(list.get(20_000), None);
        assert_eq!(list.get(u32::MAX), None);
    }
}
