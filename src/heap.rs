//! A small first-fit kernel heap backed by a contiguous PMM allocation.
//! Allocator metadata is protected by the shared IRQ-safe SpinLock primitive. IRQ handlers
//! should still avoid allocation because allocation can be lengthy and is not reentrant.

use core::alloc::{GlobalAlloc, Layout};
use core::cell::UnsafeCell;
use crate::sync::SpinLock;
use core::mem::{align_of, size_of};
use core::ptr::{null_mut, write_bytes};
use core::sync::atomic::{AtomicBool, AtomicUsize, Ordering};

const HEAP_BYTES: usize = 1024 * 1024;
const HEAP_PAGES: usize = HEAP_BYTES / 4096;
const ALLOCATION_COOKIE: usize = 0x5841_5649_4552_4845usize;

#[repr(C)]
struct FreeBlock {
    size: usize,
    next: *mut FreeBlock,
}

const MAX_FREE_BLOCKS: usize = HEAP_BYTES / size_of::<FreeBlock>();

#[repr(C)]
#[derive(Clone, Copy)]
struct AllocationHeader {
    start: usize,
    size: usize,
    payload: usize,
    cookie: usize,
}

struct KernelHeap {
    lock: SpinLock<()>,
    initialized: AtomicBool,
    base: AtomicUsize,
    end: AtomicUsize,
    head: UnsafeCell<*mut FreeBlock>,
}

unsafe impl Sync for KernelHeap {}

impl KernelHeap {
    const fn new() -> Self {
        Self {
            lock: SpinLock::new(()),
            initialized: AtomicBool::new(false),
            base: AtomicUsize::new(0),
            end: AtomicUsize::new(0),
            head: UnsafeCell::new(null_mut()),
        }
    }

    unsafe fn allocate(&self, layout: Layout) -> *mut u8 {
        if !self.initialized.load(Ordering::Acquire) {
            return null_mut();
        }
        if layout.size() == 0 {
            return layout.align() as *mut u8;
        }
        let _guard = self.lock.lock();
        unsafe { self.allocate_locked(layout) }
    }

    unsafe fn allocate_locked(&self, layout: Layout) -> *mut u8 {
        let header_size = size_of::<AllocationHeader>();
        let required_align = layout.align().max(align_of::<AllocationHeader>());
        let heap_base = self.base.load(Ordering::Acquire);
        let heap_end = self.end.load(Ordering::Acquire);
        let mut link = self.head.get();
        let mut previous_end = heap_base;

        let mut visited = 0usize;
        unsafe {
            while !(*link).is_null() {
                if visited >= MAX_FREE_BLOCKS { return null_mut(); }
                visited += 1;
                let block = *link;
                let start = block as usize;
                let block_header_end = match start.checked_add(size_of::<FreeBlock>()) {
                    Some(value) => value,
                    None => return null_mut(),
                };
                if start < heap_base
                    || start < previous_end
                    || start % align_of::<FreeBlock>() != 0
                    || block_header_end > heap_end
                {
                    return null_mut();
                }
                let block_size = (*block).size;
                let end = match start.checked_add(block_size) {
                    Some(value) if block_size >= size_of::<FreeBlock>() && value <= heap_end => value,
                    _ => return null_mut(),
                };
                let payload = match start.checked_add(header_size).and_then(|v| align_up(v, required_align)) {
                    Some(value) => value,
                    None => return null_mut(),
                };
                let payload_end = match payload.checked_add(layout.size()) {
                    Some(value) => value,
                    None => return null_mut(),
                };
                if payload_end > end {
                    previous_end = end;
                    link = &mut (*block).next;
                    continue;
                }

                let Some(aligned_end) = align_up(payload_end, align_of::<FreeBlock>()) else {
                    return null_mut();
                };
                let can_split = aligned_end <= end && end - aligned_end >= size_of::<FreeBlock>();
                let used_size = if can_split { aligned_end - start } else { end - start };
                if can_split {
                    let remainder = aligned_end as *mut FreeBlock;
                    (*remainder).size = end - aligned_end;
                    (*remainder).next = (*block).next;
                    *link = remainder;
                } else {
                    *link = (*block).next;
                }

                let header_ptr = (payload - header_size) as *mut AllocationHeader;
                header_ptr.write(AllocationHeader {
                    start,
                    size: used_size,
                    payload,
                    cookie: allocation_cookie(start, used_size, payload, header_ptr as usize),
                });
                return payload as *mut u8;
            }
        }
        null_mut()
    }

    unsafe fn deallocate(&self, ptr: *mut u8) {
        if ptr.is_null() || !self.initialized.load(Ordering::Acquire) {
            return;
        }
        let base = self.base.load(Ordering::Acquire);
        let end = self.end.load(Ordering::Acquire);
        let user = ptr as usize;
        let header_size = size_of::<AllocationHeader>();
        if base == 0 || end <= base
            || user < base.saturating_add(header_size)
            || user >= end
            || user % align_of::<AllocationHeader>() != 0
        {
            return;
        }

        let _guard = self.lock.lock();
        let header_address = user - header_size;
        let header_ptr = header_address as *const AllocationHeader;
        // The range/alignment checks above keep this read inside the heap and correctly aligned.
        let header = unsafe { header_ptr.read() };
        let Some(allocation_end) = header.start.checked_add(header.size) else { return; };
        let Some(payload_floor) = header.start.checked_add(header_size) else { return; };
        if header.start < base
            || header.start % align_of::<FreeBlock>() != 0
            || header.size < header_size
            || allocation_end > end
            || payload_floor > user
            || user >= allocation_end
            || header.payload != user
            || header.cookie != allocation_cookie(header.start, header.size, user, header_address)
        {
            return;
        }

        // Do not insert a range already present in the free list. Besides preventing
        // list corruption, this catches common double-free cases without following a
        // forged pointer supplied by a damaged allocation header.
        unsafe {
            let mut scan = *self.head.get();
            let mut scan_steps = 0usize;
            while !scan.is_null() {
                if scan_steps >= MAX_FREE_BLOCKS { return; }
                scan_steps += 1;
                let free_start = scan as usize;
                if free_start < base
                    || free_start % align_of::<FreeBlock>() != 0
                    || free_start.checked_add(size_of::<FreeBlock>()).map_or(true, |v| v > end)
                {
                    return;
                }
                let free_size = (*scan).size;
                let Some(free_end) = free_start.checked_add(free_size) else { return; };
                if free_size < size_of::<FreeBlock>() || free_end > end {
                    return;
                }
                if free_start < allocation_end && header.start < free_end {
                    return;
                }
                scan = (*scan).next;
            }

            let start_ptr = header.start as *mut FreeBlock;
            (*start_ptr).size = header.size;
            (*start_ptr).next = null_mut();

            let mut previous: *mut FreeBlock = null_mut();
            let mut current = *self.head.get();
            let mut insert_steps = 0usize;
            while !current.is_null() && (current as usize) < header.start {
                if insert_steps >= MAX_FREE_BLOCKS { return; }
                insert_steps += 1;
                previous = current;
                current = (*current).next;
            }
            (*start_ptr).next = current;
            if previous.is_null() {
                *self.head.get() = start_ptr;
            } else {
                (*previous).next = start_ptr;
            }

            // Merge with the following free block, then with the previous one.
            if !current.is_null() && allocation_end == current as usize {
                (*start_ptr).size = (*start_ptr).size.saturating_add((*current).size);
                (*start_ptr).next = (*current).next;
            }
            if !previous.is_null()
                && (previous as usize).checked_add((*previous).size) == Some(start_ptr as usize)
            {
                (*previous).size = (*previous).size.saturating_add((*start_ptr).size);
                (*previous).next = (*start_ptr).next;
            }
        }
    }

    fn stats(&self) -> Option<HeapStats> {
        if !self.initialized.load(Ordering::Acquire) {
            return None;
        }
        let _guard = self.lock.lock();
        let mut free_bytes = 0usize;
        let base = self.base.load(Ordering::Acquire);
        let end = self.end.load(Ordering::Acquire);
        let mut previous_end = base;
        let mut visited = 0usize;
        unsafe {
            let mut block = *self.head.get();
            while !block.is_null() {
                if visited >= MAX_FREE_BLOCKS { return None; }
                visited += 1;
                let start = block as usize;
                if start < base
                    || start < previous_end
                    || start % align_of::<FreeBlock>() != 0
                    || start.checked_add(size_of::<FreeBlock>()).map_or(true, |v| v > end)
                {
                    return None;
                }
                let size = (*block).size;
                let block_end = start.checked_add(size)?;
                if size < size_of::<FreeBlock>() || block_end > end {
                    return None;
                }
                free_bytes = free_bytes.checked_add(size)?;
                previous_end = block_end;
                block = (*block).next;
            }
        }
        Some(HeapStats { capacity_bytes: HEAP_BYTES, free_bytes })
    }
}

#[global_allocator]
static HEAP: KernelHeap = KernelHeap::new();

#[derive(Clone, Copy)]
pub struct HeapStats {
    pub capacity_bytes: usize,
    pub free_bytes: usize,
}

unsafe impl GlobalAlloc for KernelHeap {
    unsafe fn alloc(&self, layout: Layout) -> *mut u8 {
        unsafe { self.allocate(layout) }
    }

    unsafe fn dealloc(&self, ptr: *mut u8, _layout: Layout) {
        unsafe { self.deallocate(ptr) }
    }
}

/// Reserve and initialize a 1 MiB heap from a contiguous run of PMM pages.
pub fn initialize() -> Result<HeapStats, &'static str> {
    if HEAP.initialized.load(Ordering::Acquire) {
        return Err("kernel heap is already initialized");
    }
    let physical = crate::memory::allocate_contiguous_pages(HEAP_PAGES)
        .ok_or("PMM could not provide 1 MiB of contiguous pages for the heap")?;
    let virtual_base = match crate::memory::physical_to_virtual(physical) {
        Some(ptr) => ptr,
        None => {
            for offset in 0..HEAP_PAGES {
                let _ = crate::memory::free_page(physical + (offset as u64) * 4096);
            }
            return Err("HHDM could not map the heap allocation");
        }
    };
    if (virtual_base as usize) % align_of::<FreeBlock>() != 0 {
        for offset in 0..HEAP_PAGES {
            let _ = crate::memory::free_page(physical + (offset as u64) * 4096);
        }
        return Err("heap base alignment is invalid");
    }

    let base = virtual_base as usize;
    let end = match base.checked_add(HEAP_BYTES) {
        Some(value) => value,
        None => {
            for offset in 0..HEAP_PAGES {
                let _ = crate::memory::free_page(physical + (offset as u64) * 4096);
            }
            return Err("heap virtual address range overflowed");
        }
    };
    unsafe {
        write_bytes(virtual_base, 0, HEAP_BYTES);
        let initial = virtual_base.cast::<FreeBlock>();
        (*initial).size = HEAP_BYTES;
        (*initial).next = null_mut();
        *HEAP.head.get() = initial;
    }
    HEAP.base.store(base, Ordering::Release);
    HEAP.end.store(end, Ordering::Release);
    HEAP.initialized.store(true, Ordering::Release);
    crate::serial_write("Kernel heap initialized: 1024 KiB from 256 contiguous PMM pages.\r\n");
    HEAP.stats().ok_or("kernel heap did not publish initialization")
}

pub fn is_initialized() -> bool {
    HEAP.initialized.load(Ordering::Acquire)
}

pub fn stats() -> Option<HeapStats> {
    HEAP.stats()
}

pub fn self_test() -> Result<(), &'static str> {
    if !is_initialized() {
        return Err("kernel heap is not initialized");
    }
    let before = stats().ok_or("kernel heap statistics are unavailable")?.free_bytes;
    let layout_a = Layout::from_size_align(37, 16).map_err(|_| "invalid test layout A")?;
    let layout_b = Layout::from_size_align(333, 64).map_err(|_| "invalid test layout B")?;
    let a = unsafe { HEAP.alloc(layout_a) };
    if a.is_null() {
        return Err("heap failed to allocate test block A");
    }
    let b = unsafe { HEAP.alloc(layout_b) };
    if b.is_null() {
        unsafe { HEAP.dealloc(a, layout_a); }
        return Err("heap failed to allocate test block B");
    }

    let valid_alignment = (a as usize) % layout_a.align() == 0 && (b as usize) % layout_b.align() == 0;
    unsafe {
        write_bytes(a, 0xA5, layout_a.size());
        write_bytes(b, 0x5A, layout_b.size());
    }
    let data_valid = unsafe { *a == 0xA5 && *a.add(layout_a.size() - 1) == 0xA5
        && *b == 0x5A && *b.add(layout_b.size() - 1) == 0x5A };
    let used_before_invalid_free = stats().ok_or("heap statistics are unavailable before invalid-free probe")?.free_bytes;
    unsafe { HEAP.deallocate(a.add(1)); }
    let used_after_invalid_free = stats().ok_or("heap statistics are unavailable after invalid-free probe")?.free_bytes;
    unsafe {
        HEAP.dealloc(b, layout_b);
        HEAP.dealloc(a, layout_a);
        // A duplicate free must be rejected without inserting an overlapping free block.
        HEAP.dealloc(a, layout_a);
    }
    let after = stats().ok_or("kernel heap statistics are unavailable after test")?.free_bytes;
    if !valid_alignment {
        return Err("heap returned a misaligned allocation");
    }
    if !data_valid {
        return Err("heap allocation data verification failed");
    }
    if used_before_invalid_free != used_after_invalid_free {
        return Err("heap accepted a misaligned deallocation pointer");
    }
    if before != after {
        return Err("heap free-list size did not recover after allocate/free test");
    }
    Ok(())
}

fn allocation_cookie(start: usize, size: usize, payload: usize, header: usize) -> usize {
    ALLOCATION_COOKIE
        ^ start.rotate_left(11)
        ^ size.rotate_right(7)
        ^ payload.rotate_left(17)
        ^ header.rotate_right(3)
}

fn align_up(value: usize, align: usize) -> Option<usize> {
    if align == 0 || !align.is_power_of_two() {
        return None;
    }
    value.checked_add(align - 1).map(|value| value & !(align - 1))
}
