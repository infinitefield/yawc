//! Per-thread socket buffers lent to connections while they hold data.
//!
//! A connection that has drained its buffer returns it, so the next connection polled
//! on the thread uses memory that is still in the CPU cache.

use std::cell::RefCell;

use bytes::BytesMut;

/// Buffers kept per thread. Connections waiting on a partial frame keep theirs.
const MAX_FREE: usize = 8;

/// A free buffer and the capacity it was requested with.
struct Free {
    capacity: usize,
    buffer: BytesMut,
}

thread_local! {
    static FREE: RefCell<Vec<Free>> = const { RefCell::new(Vec::new()) };
}

/// A buffer with room for `capacity` bytes, reused from this thread if one is free.
#[inline]
pub(super) fn borrow(capacity: usize) -> BytesMut {
    FREE.try_with(|free| {
        let mut free = free.borrow_mut();
        // The last one returned is the most likely to be cached.
        if free.last()?.capacity == capacity {
            return free.pop().map(|free| free.buffer);
        }
        let index = free.iter().rposition(|free| free.capacity == capacity)?;
        Some(free.remove(index).buffer)
    })
    .ok()
    .flatten()
    .unwrap_or_else(|| BytesMut::with_capacity(capacity))
}

/// Takes back an empty `buffer`, unless a payload still shares its allocation.
///
/// When the pool is full the buffer returned longest ago is freed, so connections
/// using one capacity cannot fill the pool for good with buffers no one else can use.
#[inline]
pub(super) fn give_back(buffer: &mut BytesMut, capacity: usize) {
    if !buffer.is_empty() || buffer.capacity() == 0 || !buffer.try_reclaim(capacity) {
        return;
    }
    let buffer = std::mem::take(buffer);
    // The pool is gone while the thread exits; the buffer is then freed instead.
    let _ = FREE.try_with(|free| {
        let mut free = free.borrow_mut();
        if free.len() == MAX_FREE {
            free.remove(0);
        }
        free.push(Free { capacity, buffer });
    });
}
