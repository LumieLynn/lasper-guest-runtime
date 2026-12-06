use core::mem::{align_of, size_of};
use core::ops::{Deref, DerefMut};
use core::ptr::{self, NonNull};
use core::slice;

use crate::linux::uapi::errno::ENOMEM;
use crate::memory::Mapping;

// Only the first `len` elements are initialized. Callers reserve capacity
// before inserting records needed for process supervision.
pub(super) struct MappedVec<T> {
    mapping: Option<Mapping>,
    data: NonNull<T>,
    len: usize,
    capacity: usize,
    // Track the former live prefix at removal so poll entries can be pushed
    // without updating a peak on every write.
    peak_len: usize,
}

impl<T> MappedVec<T> {
    pub(super) const fn new() -> Self {
        Self {
            mapping: None,
            data: NonNull::dangling(),
            len: 0,
            capacity: 0,
            peak_len: 0,
        }
    }

    pub(super) fn reserve_capacity(&mut self, required: usize) -> Result<(), i32> {
        const { assert!(size_of::<T>() > 0 && align_of::<T>() <= 4096) };
        if required <= self.capacity {
            return Ok(());
        }
        let capacity = required
            .max(self.capacity.saturating_mul(2))
            .max(4096 / size_of::<T>());
        let bytes = capacity.checked_mul(size_of::<T>()).ok_or(ENOMEM)?;
        let mut mapping = Mapping::new(bytes)?;
        mapping.dont_fork()?;
        let data = mapping.as_mut_ptr().cast::<T>();
        // SAFETY: The new mapping is page-aligned and large enough. Move the
        // initialized elements, then unmap the old storage without dropping them.
        unsafe {
            ptr::copy_nonoverlapping(self.data.as_ptr(), data, self.len);
            self.data = NonNull::new_unchecked(data);
        }
        self.mapping = Some(mapping);
        self.capacity = capacity;
        self.peak_len = self.len;
        Ok(())
    }

    pub(super) fn push(&mut self, value: T) {
        self.insert(self.len, value);
    }

    pub(super) fn insert(&mut self, index: usize, value: T) {
        assert!(index <= self.len && self.len < self.capacity);
        // SAFETY: Move the initialized tail into the reserved space and fill
        // the gap. The old tail is no longer owned at its previous positions.
        unsafe {
            let slot = self.data.as_ptr().add(index);
            ptr::copy(slot, slot.add(1), self.len - index);
            slot.write(value);
        }
        self.len += 1;
    }

    pub(super) fn remove(&mut self, index: usize) -> T {
        assert!(index < self.len);
        self.peak_len = self.peak_len.max(self.len);
        self.len -= 1;
        // SAFETY: Take the initialized element and move the tail over its slot.
        // The last slot is outside len and will not be dropped.
        unsafe {
            let slot = self.data.as_ptr().add(index);
            let value = slot.read();
            ptr::copy(slot.add(1), slot, self.len - index);
            value
        }
    }

    pub(super) fn clear(&mut self) {
        let len = core::mem::take(&mut self.len);
        self.peak_len = self.peak_len.max(len);
        // SAFETY: These were the initialized elements. Resetting len first
        // excludes them from a subsequent drop.
        unsafe { ptr::drop_in_place(ptr::slice_from_raw_parts_mut(self.data.as_ptr(), len)) };
    }

    pub(super) fn reclaim_unused(&mut self, page_size: usize) {
        // Keep the first page warm and wait for a substantial drop in use so
        // ordinary churn does not discard pages that will immediately fault in.
        if self.len > self.peak_len / 2 {
            return;
        }
        let Some(mapping) = &mut self.mapping else {
            return;
        };
        let live_bytes = self.len * size_of::<T>();
        let start = live_bytes.next_multiple_of(page_size).max(page_size);
        let end = self.peak_len * size_of::<T>();
        if start < end && mapping.discard_pages(start, end).is_ok() {
            self.peak_len = self.len;
        }
    }
}

impl<T> Deref for MappedVec<T> {
    type Target = [T];

    fn deref(&self) -> &[T] {
        // SAFETY: The initialized prefix stays mapped for the lifetime of self.
        unsafe { slice::from_raw_parts(self.data.as_ptr(), self.len) }
    }
}

impl<T> DerefMut for MappedVec<T> {
    fn deref_mut(&mut self) -> &mut [T] {
        // SAFETY: The mapping is owned exclusively by this buffer.
        unsafe { slice::from_raw_parts_mut(self.data.as_ptr(), self.len) }
    }
}

impl<T> Drop for MappedVec<T> {
    fn drop(&mut self) {
        self.clear();
    }
}

#[cfg(test)]
#[path = "../../tests/broker/storage.rs"]
mod tests;
