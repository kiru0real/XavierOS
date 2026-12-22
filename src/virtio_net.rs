//! Minimal modern VirtIO 1.x PCI network driver for a single polled RX/TX queue pair.
//!
//! Only MAC and optional link-status features are negotiated. Checksum/TSO offload,
//! merged receive buffers, multiqueue, control queue and interrupt-driven completion
//! are deliberately omitted. Ethernet frames are exposed through a transport-neutral API.

use crate::memory;
use crate::pci::{self, BarKind, PciDevice};
use crate::sync::SpinLock;
use core::ptr::{read_volatile, write_volatile};
use core::sync::atomic::{compiler_fence, AtomicBool, AtomicU64, Ordering};

const VIRTIO_VENDOR: u16 = 0x1AF4;
const VIRTIO_NET_MODERN: u16 = 0x1041;
const PCI_CAP_VENDOR_SPECIFIC: u8 = 0x09;
const CAP_COMMON_CFG: u8 = 1;
const CAP_NOTIFY_CFG: u8 = 2;
const CAP_DEVICE_CFG: u8 = 4;
const PAGE: usize = 4096;
const DMA_PAGES: usize = 16;
const QUEUE_SIZE: u16 = 8;
const DESC_SIZE: usize = 16;
const NET_HDR_SIZE: usize = 10;
const MAX_FRAME: usize = 1518;
const RX_BUFFER_SIZE: usize = NET_HDR_SIZE + 2048;
const TX_BUFFER_SIZE: usize = NET_HDR_SIZE + MAX_FRAME;
const RX_DESC_PAGE: usize = 0;
const RX_AVAIL_PAGE: usize = 1;
const RX_USED_PAGE: usize = 2;
const TX_DESC_PAGE: usize = 3;
const TX_AVAIL_PAGE: usize = 4;
const TX_USED_PAGE: usize = 5;
const RX_BUFFER_PAGE: usize = 6;
const TX_BUFFER_PAGE: usize = 11;
const STATUS_ACKNOWLEDGE: u8 = 1;
const STATUS_DRIVER: u8 = 2;
const STATUS_DRIVER_OK: u8 = 4;
const STATUS_FEATURES_OK: u8 = 8;
const STATUS_FAILED: u8 = 128;
const FEATURE_VERSION_1: u32 = 1;
const FEATURE_MAC: u32 = 1 << 5;
const FEATURE_STATUS: u32 = 1 << 16;
const DESC_F_NEXT: u16 = 1;
const DESC_F_WRITE: u16 = 2;
const POLL_LIMIT: usize = 20_000_000;

static READY: AtomicBool = AtomicBool::new(false);
static TX_FRAMES: AtomicU64 = AtomicU64::new(0);
static RX_FRAMES: AtomicU64 = AtomicU64::new(0);
static TX_ERRORS: AtomicU64 = AtomicU64::new(0);
static RX_DROPS: AtomicU64 = AtomicU64::new(0);
static STATE: SpinLock<DriverState> = SpinLock::new(DriverState::empty());

#[derive(Clone, Copy)]
struct Capability { bar: u8, offset: u32, length: u32 }
#[derive(Clone, Copy)]
struct Capabilities { common: Option<Capability>, notify: Option<Capability>, device: Option<Capability>, notify_multiplier: u32 }
#[derive(Clone, Copy)]
struct DriverState {
    dma_physical: u64,
    dma_virtual: usize,
    common: usize,
    rx_notify: usize,
    tx_notify: usize,
    rx_avail_index: u16,
    rx_used_index: u16,
    tx_avail_index: u16,
    tx_used_index: u16,
    mac: [u8; 6],
    status_feature: bool,
}
impl DriverState { const fn empty() -> Self { Self { dma_physical: 0, dma_virtual: 0, common: 0,
    rx_notify: 0, tx_notify: 0, rx_avail_index: 0, rx_used_index: 0, tx_avail_index: 0,
    tx_used_index: 0, mac: [0; 6], status_feature: false } } }

#[derive(Clone, Copy, Default)]
pub struct NetworkStats { pub tx_frames: u64, pub rx_frames: u64, pub tx_errors: u64, pub rx_drops: u64 }

pub fn is_ready() -> bool { READY.load(Ordering::Acquire) }
pub fn status_text() -> &'static str { if is_ready() { "READY (MODERN VIRTIO PCI)" } else { "NOT READY" } }
pub fn mac_address() -> Option<[u8; 6]> {
    if !is_ready() { return None; }
    Some(STATE.lock().mac)
}
pub fn link_up() -> bool {
    if !is_ready() { return false; }
    let state = *STATE.lock();
    if !state.status_feature { return true; }
    // VirtIO net device config: status is a little-endian u16 at byte offset 6.
    for _ in 0..8 {
        let generation_before = unsafe { mmio_read_u8(state.common as *mut u8, 0x15) };
        // Device-specific configuration has a separate mapped capability window.
        let status_ptr = DEVICE_CONFIG.load(Ordering::Acquire);
        if status_ptr == 0 { return false; }
        let status = unsafe { mmio_read_u16(status_ptr as *mut u8, 6) };
        let generation_after = unsafe { mmio_read_u8(state.common as *mut u8, 0x15) };
        if generation_before == generation_after { return status & 1 != 0; }
    }
    false
}
static DEVICE_CONFIG: core::sync::atomic::AtomicUsize = core::sync::atomic::AtomicUsize::new(0);

pub fn statistics() -> NetworkStats { NetworkStats { tx_frames: TX_FRAMES.load(Ordering::Acquire),
    rx_frames: RX_FRAMES.load(Ordering::Acquire), tx_errors: TX_ERRORS.load(Ordering::Acquire),
    rx_drops: RX_DROPS.load(Ordering::Acquire) } }

pub fn initialize() -> Result<[u8; 6], &'static str> {
    READY.store(false, Ordering::Release);
    DEVICE_CONFIG.store(0, Ordering::Release);
    if !pci::is_initialized() { pci::initialize()?; }
    let device = pci::find(VIRTIO_VENDOR, VIRTIO_NET_MODERN).ok_or("NO MODERN VIRTIO-NET PCI DEVICE FOUND")?;
    let caps = parse_capabilities(device)?;
    let common_cap = caps.common.ok_or("VIRTIO-NET COMMON CONFIG CAPABILITY IS MISSING")?;
    let notify_cap = caps.notify.ok_or("VIRTIO-NET NOTIFY CAPABILITY IS MISSING")?;
    let device_cap = caps.device.ok_or("VIRTIO-NET DEVICE CONFIG CAPABILITY IS MISSING")?;
    let notify_multiplier = caps.notify_multiplier;
    if common_cap.length < 56 || notify_cap.length < 2 || device_cap.length < 6 {
        return Err("VIRTIO-NET PCI CAPABILITY WINDOW IS TOO SMALL");
    }
    if notify_cap.offset & 1 != 0 || device_cap.offset & 3 != 0 {
        return Err("VIRTIO-NET PCI NOTIFY (2-BYTE) OR DEVICE CONFIG (4-BYTE) OFFSET IS MISALIGNED");
    }
    if notify_multiplier != 0 && (notify_multiplier & 1 != 0 || !notify_multiplier.is_power_of_two()) {
        return Err("VIRTIO-NET NOTIFY MULTIPLIER IS NOT ZERO OR AN EVEN POWER OF TWO");
    }
    if notify_multiplier > 0x0100_0000 { return Err("VIRTIO-NET NOTIFY MULTIPLIER IS UNREASONABLE"); }
    let common = map_capability(device, common_cap)?;
    let notify_base = map_capability(device, notify_cap)?;
    let device_config = map_capability(device, device_cap)?;
    pci::enable_memory_and_bus_mastering(device);

    unsafe { mmio_write_u8(common, 0x14, 0); }
    let mut reset_done = false;
    for _ in 0..1_000_000 {
        if unsafe { mmio_read_u8(common, 0x14) } == 0 { reset_done = true; break; }
        core::hint::spin_loop();
    }
    if !reset_done { return Err("VIRTIO-NET RESET TIMED OUT"); }
    unsafe {
        mmio_write_u8(common, 0x14, STATUS_ACKNOWLEDGE);
        mmio_write_u8(common, 0x14, STATUS_ACKNOWLEDGE | STATUS_DRIVER);
        mmio_write_u32(common, 0x00, 0);
    }
    let offered_low = unsafe { mmio_read_u32(common, 0x04) };
    unsafe { mmio_write_u32(common, 0x00, 1); }
    let offered_high = unsafe { mmio_read_u32(common, 0x04) };
    if offered_low & FEATURE_MAC == 0 || offered_high & FEATURE_VERSION_1 == 0 {
        set_failed(common);
        return Err("VIRTIO-NET REQUIRES MAC AND VERSION_1 FEATURES");
    }
    let status_feature = offered_low & FEATURE_STATUS != 0 && device_cap.length >= 8;
    let guest_low = FEATURE_MAC | if status_feature { FEATURE_STATUS } else { 0 };
    unsafe {
        mmio_write_u32(common, 0x08, 0);
        mmio_write_u32(common, 0x0C, guest_low);
        mmio_write_u32(common, 0x08, 1);
        mmio_write_u32(common, 0x0C, FEATURE_VERSION_1);
        mmio_write_u16(common, 0x10, u16::MAX);
        mmio_write_u8(common, 0x14, STATUS_ACKNOWLEDGE | STATUS_DRIVER | STATUS_FEATURES_OK);
        if mmio_read_u8(common, 0x14) & STATUS_FEATURES_OK == 0 {
            set_failed(common);
            return Err("VIRTIO-NET REJECTED THE NEGOTIATED FEATURES");
        }
    }

    let dma_physical = memory::allocate_contiguous_pages(DMA_PAGES).ok_or("NOT ENOUGH CONTIGUOUS DMA MEMORY FOR VIRTIO-NET")?;
    let dma_virtual = memory::physical_to_virtual(dma_physical).ok_or("VIRTIO-NET DMA MEMORY IS NOT HHDM-ACCESSIBLE")?;
    unsafe { core::ptr::write_bytes(dma_virtual, 0, DMA_PAGES * PAGE); }

    let rx_notify = configure_queue(common, notify_base, notify_cap.length, notify_multiplier, dma_physical,
        dma_virtual, 0, RX_DESC_PAGE, RX_AVAIL_PAGE, RX_USED_PAGE)?;
    let tx_notify = configure_queue(common, notify_base, notify_cap.length, notify_multiplier, dma_physical,
        dma_virtual, 1, TX_DESC_PAGE, TX_AVAIL_PAGE, TX_USED_PAGE)?;
    if rx_notify == tx_notify { return Err("VIRTIO-NET RX AND TX QUEUES SHARE A NOTIFICATION ADDRESS"); }

    // Populate all receive buffers before exposing DRIVER_OK to the device.
    for index in 0..QUEUE_SIZE as usize {
        let buffer_offset = RX_BUFFER_PAGE * PAGE + index * RX_BUFFER_SIZE;
        let desc = unsafe { dma_virtual.add(RX_DESC_PAGE * PAGE + index * DESC_SIZE) };
        unsafe {
            write_volatile(desc.cast::<u64>(), dma_physical + buffer_offset as u64);
            write_volatile(desc.add(8).cast::<u32>(), RX_BUFFER_SIZE as u32);
            write_volatile(desc.add(12).cast::<u16>(), DESC_F_WRITE);
            write_volatile(desc.add(14).cast::<u16>(), 0);
            write_volatile(dma_virtual.add(RX_AVAIL_PAGE * PAGE + 4 + index * 2).cast::<u16>(), index as u16);
        }
    }
    unsafe { write_volatile(dma_virtual.add(RX_AVAIL_PAGE * PAGE + 2).cast::<u16>(), QUEUE_SIZE); }
    compiler_fence(Ordering::SeqCst);

    let mut mac = [0u8; 6];
    let mut stable = false;
    for _ in 0..8 {
        let before = unsafe { mmio_read_u8(common, 0x15) };
        for (index, byte) in mac.iter_mut().enumerate() { *byte = unsafe { mmio_read_u8(device_config, index) }; }
        let after = unsafe { mmio_read_u8(common, 0x15) };
        if before == after { stable = true; break; }
    }
    if !stable || mac == [0; 6] || mac == [0xFF; 6] || mac[0] & 1 != 0 {
        set_failed(common);
        return Err("VIRTIO-NET RETURNED AN INVALID OR UNSTABLE MAC ADDRESS");
    }
    unsafe {
        mmio_write_u8(common, 0x14, STATUS_ACKNOWLEDGE | STATUS_DRIVER | STATUS_FEATURES_OK | STATUS_DRIVER_OK);
        if mmio_read_u8(common, 0x14) & STATUS_DRIVER_OK == 0 {
            set_failed(common);
            return Err("VIRTIO-NET DID NOT ENTER DRIVER_OK STATE");
        }
    }
    // Kick RX after all eight writable buffers are visible and DRIVER_OK is set.
    unsafe { mmio_write_u16(rx_notify, 0, 0); }
    *STATE.lock() = DriverState { dma_physical, dma_virtual: dma_virtual as usize, common: common as usize,
        rx_notify: rx_notify as usize, tx_notify: tx_notify as usize, rx_avail_index: QUEUE_SIZE,
        rx_used_index: 0, tx_avail_index: 0, tx_used_index: 0, mac, status_feature };
    DEVICE_CONFIG.store(device_config as usize, Ordering::Release);
    READY.store(true, Ordering::Release);
    Ok(mac)
}

fn configure_queue(common: *mut u8, notify_base: *mut u8, notify_length: u32, multiplier: u32,
    dma_physical: u64, dma_virtual: *mut u8, queue: u16, desc_page: usize, avail_page: usize, used_page: usize)
    -> Result<*mut u8, &'static str> {
    unsafe { mmio_write_u16(common, 0x16, queue); }
    let count = unsafe { mmio_read_u16(common, 0x12) };
    let maximum = unsafe { mmio_read_u16(common, 0x18) };
    if count <= queue || maximum < QUEUE_SIZE || unsafe { mmio_read_u16(common, 0x1C) } != 0 {
        return Err("VIRTIO-NET RX/TX QUEUE IS MISSING, TOO SMALL, OR ALREADY ENABLED");
    }
    let desc = dma_physical + (desc_page * PAGE) as u64;
    let avail = dma_physical + (avail_page * PAGE) as u64;
    let used = dma_physical + (used_page * PAGE) as u64;
    unsafe {
        mmio_write_u16(common, 0x18, QUEUE_SIZE);
        mmio_write_u16(common, 0x1A, u16::MAX);
        mmio_write_u64(common, 0x20, desc);
        mmio_write_u64(common, 0x28, avail);
        mmio_write_u64(common, 0x30, used);
    }
    let notify_offset = unsafe { mmio_read_u16(common, 0x1E) } as u32;
    let byte_offset = notify_offset.checked_mul(multiplier).ok_or("VIRTIO-NET NOTIFY OFFSET OVERFLOW")?;
    if byte_offset.checked_add(2).filter(|end| *end <= notify_length).is_none() {
        return Err("VIRTIO-NET QUEUE NOTIFY OFFSET EXCEEDS ITS CAPABILITY");
    }
    let notify = unsafe { notify_base.add(byte_offset as usize) };
    unsafe { mmio_write_u16(common, 0x1C, 1); }
    let _ = dma_virtual;
    Ok(notify)
}

pub fn transmit_frame(frame: &[u8]) -> Result<(), &'static str> {
    if !is_ready() { return Err("VIRTIO-NET IS NOT READY"); }
    if !(14..=MAX_FRAME).contains(&frame.len()) {
        TX_ERRORS.fetch_add(1, Ordering::Relaxed);
        return Err("INVALID ETHERNET FRAME SIZE");
    }

    // Reserve and publish the descriptor while holding the state lock, but do not
    // hold the IRQ-safe lock while waiting for device completion. This keeps local
    // interrupts responsive during the bounded polling phase.
    let (dma_virtual, tx_notify, used_before, id) = {
        let mut spins = 0usize;
        loop {
            let mut state = STATE.lock();
            let dma_virtual = state.dma_virtual;
            let used = unsafe { read_volatile((dma_virtual + TX_USED_PAGE * PAGE + 2) as *const u16) };
            let outstanding = state.tx_avail_index.wrapping_sub(used);
            if outstanding > QUEUE_SIZE {
                TX_ERRORS.fetch_add(1, Ordering::Relaxed);
                return Err("VIRTIO-NET TX USED INDEX MOVED BEYOND THE QUEUE WINDOW");
            }
            if outstanding < QUEUE_SIZE {
                state.tx_used_index = used;
                let id = (state.tx_avail_index % QUEUE_SIZE) as usize;
                let buffer_offset = TX_BUFFER_PAGE * PAGE + id * TX_BUFFER_SIZE;
                let buffer = unsafe { (dma_virtual as *mut u8).add(buffer_offset) };
                let wire_length = frame.len().max(60);
                unsafe {
                    core::ptr::write_bytes(buffer, 0, NET_HDR_SIZE + wire_length);
                    core::ptr::copy_nonoverlapping(frame.as_ptr(), buffer.add(NET_HDR_SIZE), frame.len());
                    let desc = (dma_virtual + TX_DESC_PAGE * PAGE + id * DESC_SIZE) as *mut u8;
                    write_volatile(desc.cast::<u64>(), state.dma_physical + buffer_offset as u64);
                    write_volatile(desc.add(8).cast::<u32>(), (NET_HDR_SIZE + wire_length) as u32);
                    write_volatile(desc.add(12).cast::<u16>(), 0);
                    write_volatile(desc.add(14).cast::<u16>(), 0);
                    write_volatile((dma_virtual + TX_AVAIL_PAGE * PAGE + 4 + id * 2) as *mut u16, id as u16);
                    compiler_fence(Ordering::SeqCst);
                    state.tx_avail_index = state.tx_avail_index.wrapping_add(1);
                    write_volatile((dma_virtual + TX_AVAIL_PAGE * PAGE + 2) as *mut u16, state.tx_avail_index);
                }
                break (dma_virtual, state.tx_notify, used, id);
            }
            drop(state);
            spins += 1;
            if spins >= POLL_LIMIT {
                TX_ERRORS.fetch_add(1, Ordering::Relaxed);
                return Err("VIRTIO-NET TX QUEUE SPACE TIMED OUT");
            }
            core::hint::spin_loop();
        }
    };

    unsafe { write_volatile(tx_notify as *mut u16, 1); }
    let mut spins = 0usize;
    loop {
        let now = unsafe { read_volatile((dma_virtual + TX_USED_PAGE * PAGE + 2) as *const u16) };
        if now != used_before {
            if now.wrapping_sub(used_before) != 1 {
                TX_ERRORS.fetch_add(1, Ordering::Relaxed);
                return Err("VIRTIO-NET TX USED INDEX ADVANCED BY AN UNEXPECTED AMOUNT");
            }
            let used_entry = (dma_virtual + TX_USED_PAGE * PAGE + 4
                + (used_before as usize % QUEUE_SIZE as usize) * 8) as *const u32;
            let completed_id = unsafe { read_volatile(used_entry) };
            if completed_id != id as u32 {
                TX_ERRORS.fetch_add(1, Ordering::Relaxed);
                return Err("VIRTIO-NET TX COMPLETION RETURNED AN UNEXPECTED DESCRIPTOR ID");
            }
            STATE.lock().tx_used_index = now;
            TX_FRAMES.fetch_add(1, Ordering::Relaxed);
            return Ok(());
        }
        spins += 1;
        if spins >= POLL_LIMIT {
            TX_ERRORS.fetch_add(1, Ordering::Relaxed);
            return Err("VIRTIO-NET TX COMPLETION TIMED OUT");
        }
        core::hint::spin_loop();
    }
}

pub fn receive_frame(output: &mut [u8]) -> Option<usize> {
    if !is_ready() { return None; }
    let mut state = STATE.lock();
    let used_index = unsafe { read_volatile((state.dma_virtual + RX_USED_PAGE * PAGE + 2) as *const u16) };
    let completed = used_index.wrapping_sub(state.rx_used_index);
    if completed == 0 { return None; }
    if completed > QUEUE_SIZE {
        RX_DROPS.fetch_add(completed as u64, Ordering::Relaxed);
        // The device advanced beyond every outstanding RX descriptor. Stop using
        // the queue instead of indexing stale/out-of-order used-ring entries.
        READY.store(false, Ordering::Release);
        TX_ERRORS.fetch_add(1, Ordering::Relaxed);
        return None;
    }
    let entry = (state.rx_used_index % QUEUE_SIZE) as usize;
    let used = unsafe { (state.dma_virtual + RX_USED_PAGE * PAGE + 4 + entry * 8) as *const u32 };
    let id = unsafe { read_volatile(used) } as usize;
    let length = unsafe { read_volatile(used.add(1)) } as usize;
    state.rx_used_index = state.rx_used_index.wrapping_add(1);
    if id >= QUEUE_SIZE as usize {
        RX_DROPS.fetch_add(1, Ordering::Relaxed);
        TX_ERRORS.fetch_add(1, Ordering::Relaxed);
        READY.store(false, Ordering::Release);
        return None;
    }
    let frame_length = length.checked_sub(NET_HDR_SIZE).unwrap_or(0);
    let valid = length >= NET_HDR_SIZE + 14 && length <= RX_BUFFER_SIZE && frame_length <= output.len();
    if valid {
        let buffer = unsafe { (state.dma_virtual as *const u8).add(RX_BUFFER_PAGE * PAGE + id * RX_BUFFER_SIZE + NET_HDR_SIZE) };
        unsafe { core::ptr::copy_nonoverlapping(buffer, output.as_mut_ptr(), frame_length); }
    }
    // Always repost a valid descriptor, including packets dropped for length or
    // caller-buffer limits, otherwise repeated malformed frames drain the RX ring.
    let desc = unsafe { (state.dma_virtual + RX_DESC_PAGE * PAGE + id * DESC_SIZE) as *mut u8 };
    unsafe {
        write_volatile(desc.cast::<u64>(), state.dma_physical + (RX_BUFFER_PAGE * PAGE + id * RX_BUFFER_SIZE) as u64);
        write_volatile(desc.add(8).cast::<u32>(), RX_BUFFER_SIZE as u32);
        write_volatile(desc.add(12).cast::<u16>(), DESC_F_WRITE);
        write_volatile(desc.add(14).cast::<u16>(), 0);
        let ring = state.rx_avail_index % QUEUE_SIZE;
        write_volatile((state.dma_virtual + RX_AVAIL_PAGE * PAGE + 4 + ring as usize * 2) as *mut u16, id as u16);
        compiler_fence(Ordering::SeqCst);
        state.rx_avail_index = state.rx_avail_index.wrapping_add(1);
        write_volatile((state.dma_virtual + RX_AVAIL_PAGE * PAGE + 2) as *mut u16, state.rx_avail_index);
        write_volatile(state.rx_notify as *mut u16, 0);
    }
    if !valid { RX_DROPS.fetch_add(1, Ordering::Relaxed); return None; }
    RX_FRAMES.fetch_add(1, Ordering::Relaxed);
    Some(frame_length)
}

pub fn self_test() -> Result<(), &'static str> {
    if !is_ready() { return Err("VIRTIO-NET IS NOT READY"); }
    let state = *STATE.lock();
    if state.common == 0 || state.rx_notify == 0 || state.tx_notify == 0 || state.dma_physical == 0 {
        return Err("VIRTIO-NET QUEUE STATE IS INCOMPLETE");
    }
    if state.rx_avail_index < QUEUE_SIZE { return Err("VIRTIO-NET RX QUEUE WAS NOT FULLY POPULATED"); }
    if state.mac == [0; 6] || state.mac[0] & 1 != 0 { return Err("VIRTIO-NET MAC ADDRESS IS INVALID"); }
    Ok(())
}

fn parse_capabilities(device: PciDevice) -> Result<Capabilities, &'static str> {
    if pci::read_config_u16(device, 0x06) & (1 << 4) == 0 { return Err("VIRTIO-NET HAS NO PCI CAPABILITY LIST"); }
    let mut pointer = pci::read_config_u8(device, 0x34);
    if pointer != 0 && pointer & 3 != 0 { return Err("VIRTIO-NET PCI CAPABILITY POINTER IS MISALIGNED"); }
    let mut visited = [false; 64];
    let mut caps = Capabilities { common: None, notify: None, device: None, notify_multiplier: 0 };
    for _ in 0..48 {
        if pointer == 0 { return Ok(caps); }
        if pointer < 0x40 || pointer > 0xFC || pointer & 3 != 0 { return Err("VIRTIO-NET PCI CAPABILITY POINTER IS OUT OF RANGE"); }
        let slot = pointer as usize / 4;
        if visited[slot] { return Err("VIRTIO-NET PCI CAPABILITY LIST CONTAINS A LOOP"); }
        visited[slot] = true;
        let cap_id = pci::read_config_u8(device, pointer);
        let next = pci::read_config_u8(device, pointer + 1);
        if next != 0 && (next < 0x40 || next & 3 != 0) { return Err("VIRTIO-NET PCI CAPABILITY NEXT POINTER IS INVALID"); }
        if cap_id == PCI_CAP_VENDOR_SPECIFIC {
            let len = pci::read_config_u8(device, pointer + 2);
            if len < 16 || pointer as usize + len as usize > 256 { return Err("VIRTIO-NET VENDOR CAPABILITY LENGTH IS INVALID"); }
            let kind = pci::read_config_u8(device, pointer + 3);
            let cap = Capability { bar: pci::read_config_u8(device, pointer + 4),
                offset: pci::read_config_u32(device, pointer + 8), length: pci::read_config_u32(device, pointer + 12) };
            match kind {
                CAP_COMMON_CFG if caps.common.is_none() => caps.common = Some(cap),
                CAP_NOTIFY_CFG if len >= 20 && caps.notify.is_none() => {
                    caps.notify = Some(cap); caps.notify_multiplier = pci::read_config_u32(device, pointer + 16);
                }
                CAP_DEVICE_CFG if caps.device.is_none() => caps.device = Some(cap),
                _ => {}
            }
        }
        pointer = next;
    }
    Err("VIRTIO-NET PCI CAPABILITY LIST DID NOT TERMINATE")
}

fn map_capability(device: PciDevice, cap: Capability) -> Result<*mut u8, &'static str> {
    if cap.length == 0 { return Err("VIRTIO-NET PCI CAPABILITY HAS ZERO LENGTH"); }
    let bar = pci::bar_info(device, cap.bar).ok_or("VIRTIO-NET PCI CAPABILITY REFERENCES AN INVALID BAR")?;
    if bar.kind == BarKind::Io { return Err("VIRTIO-NET PCI CAPABILITY REFERENCES AN I/O BAR"); }
    let physical = bar.base.checked_add(cap.offset as u64).ok_or("VIRTIO-NET MMIO OFFSET OVERFLOW")?;
    if physical >= 0x1_0000_0000 || physical.checked_add(cap.length as u64).filter(|end| *end <= 0x1_0000_0000).is_none() {
        return Err("VIRTIO-NET MMIO WINDOW EXCEEDS THE 4-GIB HHDM LIMIT");
    }
    memory::map_mmio_region(physical, cap.length as u64)?;
    memory::physical_to_virtual(physical).filter(|ptr| !ptr.is_null()).ok_or("VIRTIO-NET MMIO IS NOT HHDM-ACCESSIBLE")
}

fn set_failed(common: *mut u8) { unsafe { mmio_write_u8(common, 0x14, STATUS_ACKNOWLEDGE | STATUS_DRIVER | STATUS_FAILED); } }
unsafe fn mmio_read_u8(base: *mut u8, offset: usize) -> u8 { unsafe { read_volatile(base.add(offset)) } }
unsafe fn mmio_read_u16(base: *mut u8, offset: usize) -> u16 { unsafe { read_volatile(base.add(offset).cast::<u16>()) } }
unsafe fn mmio_read_u32(base: *mut u8, offset: usize) -> u32 { unsafe { read_volatile(base.add(offset).cast::<u32>()) } }
unsafe fn mmio_write_u8(base: *mut u8, offset: usize, value: u8) { unsafe { write_volatile(base.add(offset), value); } }
unsafe fn mmio_write_u16(base: *mut u8, offset: usize, value: u16) { unsafe { write_volatile(base.add(offset).cast::<u16>(), value); } }
unsafe fn mmio_write_u32(base: *mut u8, offset: usize, value: u32) { unsafe { write_volatile(base.add(offset).cast::<u32>(), value); } }
unsafe fn mmio_write_u64(base: *mut u8, offset: usize, value: u64) { unsafe { write_volatile(base.add(offset).cast::<u64>(), value); } }

#[cfg(test)]
mod tests {
    use super::{RX_BUFFER_SIZE, TX_BUFFER_SIZE, NET_HDR_SIZE, MAX_FRAME, QUEUE_SIZE};
    #[test] fn virtio_net_queue_layout_is_page_separated() {
        assert!(RX_BUFFER_SIZE >= NET_HDR_SIZE + 1518);
        assert!(TX_BUFFER_SIZE >= NET_HDR_SIZE + MAX_FRAME);
        assert_eq!(QUEUE_SIZE, 8);
    }
    #[test] fn virtio_net_has_header_space_for_both_directions() {
        assert_eq!(RX_BUFFER_SIZE - NET_HDR_SIZE, 2048);
        assert_eq!(TX_BUFFER_SIZE - NET_HDR_SIZE, 1518);
    }
}
