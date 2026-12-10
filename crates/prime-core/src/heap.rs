//! The guest heap behind `lmalloc`/`lrealloc`/`_lfree`.
//!
//! First-fit by address with coalescing, bookkeeping held outside guest memory
//! so a guest overrun cannot corrupt it. Deterministic: the same call sequence
//! always hands out the same addresses.

use std::collections::BTreeMap;

#[derive(Debug, Default)]
pub struct Heap {
    /// Allocated blocks: address → rounded size.
    used: BTreeMap<u32, u32>,
    /// Holes below `top`, never adjacent to each other or to `top`.
    free: BTreeMap<u32, u32>,
    /// Everything from here to `end` has never been handed out, or was returned.
    top: u32,
    end: u32,
}

/// Sizes are rounded up to 8, and a zero-byte request still gets a block.
fn round(size: u32) -> Option<u32> {
    Some(size.max(8).checked_add(7)? & !7)
}

impl Heap {
    pub fn new(start: u32, end: u32) -> Self {
        Self { top: start, end, ..Self::default() }
    }

    /// Allocate `size` bytes; returns the address and the rounded size.
    pub fn alloc(&mut self, size: u32) -> Option<(u32, u32)> {
        let size = round(size)?;
        let hole = self.free.iter().find(|(_, len)| **len >= size).map(|(a, l)| (*a, *l));
        let addr = match hole {
            Some((addr, len)) => {
                self.free.remove(&addr);
                if len > size {
                    self.free.insert(addr + size, len - size);
                }
                addr
            }
            None => {
                let addr = self.top;
                let next = addr.checked_add(size)?;
                if next > self.end {
                    return None;
                }
                self.top = next;
                addr
            }
        };
        self.used.insert(addr, size);
        Some((addr, size))
    }

    /// Rounded size of a live block.
    pub fn size(&self, addr: u32) -> Option<u32> {
        self.used.get(&addr).copied()
    }

    /// Release a block. Unknown pointers (NULL, double frees) are ignored.
    pub fn free(&mut self, addr: u32) {
        let Some(size) = self.used.remove(&addr) else {
            return;
        };
        let (mut start, mut len) = (addr, size);
        if let Some((&below, &below_len)) = self.free.range(..addr).next_back() {
            if below + below_len == addr {
                self.free.remove(&below);
                start = below;
                len += below_len;
            }
        }
        if let Some(above_len) = self.free.remove(&(addr + size)) {
            len += above_len;
        }
        if start + len == self.top {
            self.top = start;
        } else {
            self.free.insert(start, len);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn freed_neighbours_coalesce_and_are_reused() {
        let mut h = Heap::new(0x1000, 0x2000);
        let a = h.alloc(16).unwrap().0;
        let b = h.alloc(10).unwrap().0;
        let c = h.alloc(16).unwrap().0;
        let guard = h.alloc(8).unwrap().0;
        assert_eq!((a, b, c, guard), (0x1000, 0x1010, 0x1020, 0x1030));
        h.free(a);
        h.free(c);
        h.free(b);
        assert_eq!(h.alloc(48).unwrap().0, 0x1000, "three holes became one");
        h.free(0x1000);
        h.free(guard);
        assert_eq!(h.alloc(0x1000), Some((0x1000, 0x1000)), "everything returned to the top");
        assert_eq!(h.alloc(1), None);
    }

    #[test]
    fn bad_frees_and_absurd_sizes_are_harmless() {
        let mut h = Heap::new(0x1000, 0x2000);
        let a = h.alloc(0).unwrap().0;
        h.free(0);
        h.free(a);
        h.free(a);
        assert_eq!(h.alloc(u32::MAX), None);
        assert_eq!(h.alloc(8).unwrap().0, a);
    }
}
