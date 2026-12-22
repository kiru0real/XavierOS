//! ACPI MADT discovery and single-core xAPIC + I/O APIC routing.
//!
//! The current kernel routes the existing PIT IRQ0 and PS/2 keyboard IRQ1 through
//! the I/O APIC, using the same IDT vectors as the legacy PIC path. The local APIC
//! timer, x2APIC, MSI/MSI-X, NMI routing and SMP are intentionally not enabled.

use core::arch::x86_64::__cpuid;
use core::ptr::{read_volatile, write_volatile};
use core::sync::atomic::{AtomicBool, AtomicU32, AtomicU64, AtomicUsize, Ordering};

use crate::memory;

const COMMON_MAGIC: [u64; 2] = [0xC7B1_DD30_DF4C_8B88, 0x0A82_E883_A194_F07B];
const RSDP_REQUEST_ID: [u64; 2] = [0xC5E7_7B6B_397E_7B43, 0x2763_7845_ACCD_CF3C];
const IA32_APIC_BASE: u32 = 0x1B;
const APIC_BASE_MASK: u64 = 0x0000_000F_FFFF_F000;
const APIC_GLOBAL_ENABLE: u64 = 1 << 11;
const APIC_X2_ENABLE: u64 = 1 << 10;
const APIC_ID: usize = 0x020;
const APIC_VERSION: usize = 0x030;
const APIC_TPR: usize = 0x080;
const APIC_EOI: usize = 0x0B0;
const APIC_SVR: usize = 0x0F0;
const APIC_LVT_TIMER: usize = 0x320;
const APIC_LVT_ERROR: usize = 0x370;
const APIC_TIMER_DIVIDE: usize = 0x3E0;
const APIC_SPURIOUS_VECTOR: u32 = 0xFF;
const APIC_ERROR_VECTOR: u32 = 0xFD;
const IOAPIC_MAX: usize = 4;
const IOAPIC_SELECT: usize = 0x00;
const IOAPIC_WINDOW: usize = 0x10;
const IOAPIC_REG_VERSION: u8 = 0x01;
const IOAPIC_REG_REDIR_BASE: u8 = 0x10;
const VECTOR_TIMER: u8 = 32;
const VECTOR_KEYBOARD: u8 = 33;

#[repr(C)]
struct RsdpResponse { revision: u64, address: *mut u8 }
#[repr(C)]
struct RsdpRequest { id: [u64; 4], revision: u64, response: *mut RsdpResponse }
#[used]
#[unsafe(link_section = ".limine_requests")]
static mut RSDP_REQUEST: RsdpRequest = RsdpRequest {
    id: [COMMON_MAGIC[0], COMMON_MAGIC[1], RSDP_REQUEST_ID[0], RSDP_REQUEST_ID[1]],
    revision: 0,
    response: core::ptr::null_mut(),
};

#[derive(Clone, Copy)]
struct IoApicInfo { physical: u32, gsi_base: u32, virtual_base: usize, redirections: u32 }
impl IoApicInfo { const EMPTY: Self = Self { physical: 0, gsi_base: 0, virtual_base: 0, redirections: 0 }; }

#[derive(Clone, Copy)]
struct Override { gsi: u32, flags: u16, present: bool }
impl Override { const EMPTY: Self = Self { gsi: 0, flags: 0, present: false }; }

#[derive(Clone, Copy)]
struct MadtInfo {
    lapic_physical: u64,
    ioapics: [IoApicInfo; IOAPIC_MAX],
    ioapic_count: usize,
    timer_override: Override,
    keyboard_override: Override,
}
impl MadtInfo {
    const fn empty() -> Self {
        Self { lapic_physical: 0xFEE0_0000, ioapics: [IoApicInfo::EMPTY; IOAPIC_MAX], ioapic_count: 0,
            timer_override: Override::EMPTY, keyboard_override: Override::EMPTY }
    }
}

static ACTIVE: AtomicBool = AtomicBool::new(false);
static LAPIC_BASE: AtomicUsize = AtomicUsize::new(0);
static LAPIC_ID: AtomicU32 = AtomicU32::new(0);
static LAPIC_VERSION_VALUE: AtomicU32 = AtomicU32::new(0);
static IOAPIC_COUNT: AtomicU32 = AtomicU32::new(0);
static TIMER_GSI: AtomicU32 = AtomicU32::new(0);
static KEYBOARD_GSI: AtomicU32 = AtomicU32::new(1);
static IRQ_COUNT: [AtomicU64; 2] = [AtomicU64::new(0), AtomicU64::new(0)];

#[derive(Clone, Copy)]
pub struct ApicStats {
    pub active: bool,
    pub local_apic_id: u32,
    pub local_apic_version: u32,
    pub io_apics: u32,
    pub timer_gsi: u32,
    pub keyboard_gsi: u32,
    pub timer_interrupts: u64,
    pub keyboard_interrupts: u64,
}

pub fn is_active() -> bool { ACTIVE.load(Ordering::Acquire) }

pub fn initialize() -> Result<ApicStats, &'static str> {
    ACTIVE.store(false, Ordering::Release);
    if !memory::is_initialized() { return Err("APIC INITIALIZATION REQUIRES THE HHDM/PMM"); }
    if (__cpuid(1).edx & (1 << 9)) == 0 { return Err("CPU DOES NOT REPORT LOCAL APIC SUPPORT"); }

    // Base revision 3 returns the RSDP as a physical address, but does not
    // guarantee HHDM mappings for ACPI reclaimable/NVS tables. Base revision 4
    // maps those regions and returns the RSDP pointer already HHDM-translated.
    // Refuse older/unsupported revisions instead of dereferencing an unmapped
    // synthetic HHDM address (which previously caused an early #PF).
    let base_revision = crate::limine_base_revision()
        .ok_or("LIMINE DID NOT ACCEPT THE REQUESTED BASE REVISION")?;
    if base_revision < 4 {
        return Err("ACPI APIC ROUTING REQUIRES LIMINE BASE REVISION 4 OR NEWER");
    }

    let rsdp_response = unsafe { read_volatile(core::ptr::addr_of!(RSDP_REQUEST.response)) };
    if rsdp_response.is_null() { return Err("LIMINE DID NOT PROVIDE AN ACPI RSDP"); }
    let rsdp_address = unsafe { read_volatile(core::ptr::addr_of!((*rsdp_response).address)) };
    if rsdp_address.is_null() { return Err("LIMINE RETURNED A NULL ACPI RSDP ADDRESS"); }
    memory::hhdm_virtual_to_physical(rsdp_address as u64)
        .ok_or("LIMINE ACPI RSDP POINTER IS NOT INSIDE THE EXPECTED HHDM RANGE")?;
    // The base-revision-4 response is already a virtual HHDM pointer. Do not
    // pass it through physical_to_virtual(), which would add the offset twice.
    let rsdp = rsdp_address;
    let madt_physical = find_madt(rsdp)?;
    let mut madt = parse_madt(madt_physical)?;
    if madt.ioapic_count == 0 { return Err("ACPI MADT DOES NOT DESCRIBE AN I/O APIC"); }
    if madt.lapic_physical == 0 || madt.lapic_physical >= 0x1_0000_0000 { return Err("LOCAL APIC ADDRESS IS OUTSIDE THE 4-GIB MMIO LIMIT"); }

    let mut io_index = 0usize;
    while io_index < madt.ioapic_count {
        let info = &mut madt.ioapics[io_index];
        let physical = info.physical as u64;
        if info.physical == 0 || info.physical & 0xFFF != 0 {
            return Err("I/O APIC MMIO ADDRESS IS ZERO OR NOT PAGE-ALIGNED");
        }
        memory::map_mmio_region(physical, 0x20)?;
        let base = memory::physical_to_virtual(physical).ok_or("I/O APIC MMIO IS NOT HHDM-ACCESSIBLE")? as usize;
        let version = unsafe { ioapic_read(base, IOAPIC_REG_VERSION) };
        info.virtual_base = base;
        info.redirections = ((version >> 16) & 0xFF) + 1;
        // The I/O APIC selector is an 8-bit register index. The highest
        // redirection pair must fit both its low and high dwords (0x10..=0xFF).
        if info.redirections == 0 || info.redirections > 120 {
            return Err("I/O APIC REPORTS A REDIRECTION COUNT OUTSIDE THE SELECTOR RANGE");
        }
        for index in 0..info.redirections {
            write_redirection(base, index, 0, 1 << 16);
        }
        io_index += 1;
    }
    for left in 0..madt.ioapic_count {
        let left_start = madt.ioapics[left].gsi_base;
        let left_end = left_start.checked_add(madt.ioapics[left].redirections).ok_or("I/O APIC GSI RANGE OVERFLOW")?;
        for right in (left + 1)..madt.ioapic_count {
            let right_start = madt.ioapics[right].gsi_base;
            let right_end = right_start.checked_add(madt.ioapics[right].redirections).ok_or("I/O APIC GSI RANGE OVERFLOW")?;
            if left_start < right_end && right_start < left_end {
                return Err("ACPI MADT I/O APIC GSI RANGES OVERLAP");
            }
        }
    }

    // Resolve and validate all mandatory routes before enabling xAPIC or
    // unmasking any I/O APIC redirection. A partial failure must leave PIC usable.
    if madt.lapic_physical & 0xFFF != 0 {
        return Err("LOCAL APIC MMIO ADDRESS IS NOT PAGE-ALIGNED");
    }
    let timer_gsi = if madt.timer_override.present { madt.timer_override.gsi } else { 0 };
    let keyboard_gsi = if madt.keyboard_override.present { madt.keyboard_override.gsi } else { 1 };
    if timer_gsi == keyboard_gsi { return Err("ACPI MADT MAPS PIT AND KEYBOARD TO THE SAME GSI"); }
    validate_gsi(&madt, timer_gsi, if madt.timer_override.present { madt.timer_override.flags } else { 0 })?;
    let keyboard_ready = crate::interrupts::keyboard_is_initialized();
    if keyboard_ready {
        validate_gsi(&madt, keyboard_gsi, if madt.keyboard_override.present { madt.keyboard_override.flags } else { 0 })?;
    }

    let apic_msr = unsafe { read_msr(IA32_APIC_BASE) };
    if apic_msr & APIC_X2_ENABLE != 0 { return Err("X2APIC MODE IS ACTIVE; THIS RELEASE SUPPORTS XAPIC ONLY"); }
    let new_msr = (apic_msr & !APIC_BASE_MASK) | (madt.lapic_physical & APIC_BASE_MASK) | APIC_GLOBAL_ENABLE;
    unsafe { write_msr(IA32_APIC_BASE, new_msr); }
    memory::map_mmio_region(madt.lapic_physical, 4096)?;
    let lapic = memory::physical_to_virtual(madt.lapic_physical).ok_or("LOCAL APIC MMIO IS NOT HHDM-ACCESSIBLE")? as usize;

    unsafe {
        mmio_write(lapic, APIC_TPR, 0);
        mmio_write(lapic, APIC_LVT_TIMER, (1 << 16) | 0xFE); // masked until calibrated in a later release
        mmio_write(lapic, APIC_TIMER_DIVIDE, 0x3);
        // No dedicated APIC error ISR is installed yet; keep the LVT masked
        // rather than allowing a device error to enter the default exception gate.
        mmio_write(lapic, APIC_LVT_ERROR, (1 << 16) | APIC_ERROR_VECTOR as u32);
        mmio_write(lapic, APIC_SVR, (1 << 8) | APIC_SPURIOUS_VECTOR);
    }
    let local_id = unsafe { mmio_read(lapic, APIC_ID) >> 24 };
    let version = unsafe { mmio_read(lapic, APIC_VERSION) };

    // All route checks have already completed. First program every entry masked,
    // then unmask the validated routes in a separate pass.
    let timer_flags = if madt.timer_override.present { madt.timer_override.flags } else { 0 };
    let keyboard_flags = if madt.keyboard_override.present { madt.keyboard_override.flags } else { 0 };
    route_gsi(&madt, timer_gsi, VECTOR_TIMER, local_id as u8, timer_flags, false)?;
    if keyboard_ready { route_gsi(&madt, keyboard_gsi, VECTOR_KEYBOARD, local_id as u8, keyboard_flags, false)?; }
    route_gsi(&madt, timer_gsi, VECTOR_TIMER, local_id as u8, timer_flags, true)?;
    if keyboard_ready { route_gsi(&madt, keyboard_gsi, VECTOR_KEYBOARD, local_id as u8, keyboard_flags, true)?; }

    LAPIC_BASE.store(lapic, Ordering::Release);
    LAPIC_ID.store(local_id, Ordering::Release);
    LAPIC_VERSION_VALUE.store(version, Ordering::Release);
    IOAPIC_COUNT.store(madt.ioapic_count as u32, Ordering::Release);
    TIMER_GSI.store(timer_gsi, Ordering::Release);
    KEYBOARD_GSI.store(keyboard_gsi, Ordering::Release);
    // Switch the legacy dual-8259 interrupt output through the IMCR when present.
    // This is the conventional PIC-to-APIC routing switch on PC-compatible systems.
    unsafe { crate::interrupts::select_apic_destination(); }
    crate::interrupts::activate_apic_mode();
    ACTIVE.store(true, Ordering::Release);
    crate::klog::log(crate::klog::Level::Info, "xAPIC and I/O APIC interrupt routing active");
    Ok(stats())
}

fn validate_gsi(madt: &MadtInfo, gsi: u32, flags: u16) -> Result<(usize, u32, u16, u16), &'static str> {
    if flags & !0x0F != 0 { return Err("ACPI MADT INTERRUPT FLAGS CONTAIN RESERVED BITS"); }
    let polarity = flags & 0x3;
    let trigger = (flags >> 2) & 0x3;
    if polarity == 2 || trigger == 2 { return Err("ACPI MADT CONTAINS RESERVED INTERRUPT POLARITY/TRIGGER FLAGS"); }
    let mut found = None;
    for info in madt.ioapics.iter().take(madt.ioapic_count) {
        let end = info.gsi_base.checked_add(info.redirections).ok_or("I/O APIC GSI RANGE OVERFLOW")?;
        if gsi >= info.gsi_base && gsi < end {
            if found.is_some() { return Err("MULTIPLE I/O APICS CLAIM THE SAME GSI"); }
            found = Some((info.virtual_base, gsi - info.gsi_base, polarity, trigger));
        }
    }
    found.ok_or("NO I/O APIC COVERS THE REQUESTED GSI")
}

fn route_gsi(madt: &MadtInfo, gsi: u32, vector: u8, destination: u8, flags: u16, unmask: bool) -> Result<(), &'static str> {
    let (io_base, index, polarity, trigger) = validate_gsi(madt, gsi, flags)?;
    let mut low = vector as u32;
    if polarity == 3 { low |= 1 << 13; }
    if trigger == 3 { low |= 1 << 15; }
    // Keep the source masked on the programming pass; a second pass enables it.
    write_redirection(io_base, index, (destination as u32) << 24, low | (1 << 16));
    if unmask { write_redirection(io_base, index, (destination as u32) << 24, low); }
    Ok(())
}

fn find_madt(rsdp: *mut u8) -> Result<u64, &'static str> {
    if unsafe { core::slice::from_raw_parts(rsdp, 8) } != b"RSD PTR " { return Err("ACPI RSDP SIGNATURE IS INVALID"); }
    let revision = unsafe { read_volatile(rsdp.add(15)) };
    let rsdp_len = if revision >= 2 { (unsafe { read_volatile(rsdp.add(20).cast::<u32>()) }) as usize } else { 20 };
    if !(20..=4096).contains(&rsdp_len) { return Err("ACPI RSDP LENGTH IS INVALID"); }
    if checksum(unsafe { core::slice::from_raw_parts(rsdp, 20) }) != 0 { return Err("ACPI RSDP CHECKSUM FAILED"); }
    if revision >= 2 && checksum(unsafe { core::slice::from_raw_parts(rsdp, rsdp_len) }) != 0 { return Err("ACPI EXTENDED RSDP CHECKSUM FAILED"); }

    let xsdt_physical = if revision >= 2 { unsafe { read_volatile(rsdp.add(24).cast::<u64>()) } } else { 0 };
    let rsdt_physical = unsafe { read_volatile(rsdp.add(16).cast::<u32>()) } as u64;
    let (root_physical, stride, expected) = if xsdt_physical != 0 { (xsdt_physical, 8usize, b"XSDT" as &[u8]) }
        else { (rsdt_physical, 4usize, b"RSDT" as &[u8]) };
    if root_physical == 0 { return Err("ACPI RSDT/XSDT POINTER IS NULL"); }
    let root = table_pointer(root_physical)?;
    let root_len = table_length(root)?;
    if root_len < 36 || root_len > 1024 * 1024 { return Err("ACPI ROOT TABLE LENGTH IS INVALID"); }
    if unsafe { core::slice::from_raw_parts(root, 4) } != expected { return Err("ACPI ROOT TABLE SIGNATURE DOES NOT MATCH ITS POINTER"); }
    if checksum(unsafe { core::slice::from_raw_parts(root, root_len) }) != 0 { return Err("ACPI ROOT TABLE CHECKSUM FAILED"); }
    if (root_len - 36) % stride != 0 { return Err("ACPI ROOT TABLE HAS A PARTIAL ENTRY"); }
    let entries = (root_len - 36) / stride;
    for index in 0..entries {
        let entry_pointer = unsafe { root.add(36 + index * stride) };
        let physical = if stride == 8 { unsafe { read_volatile(entry_pointer.cast::<u64>()) } }
            else { (unsafe { read_volatile(entry_pointer.cast::<u32>()) }) as u64 };
        if physical == 0 { continue; }
        let Ok(table) = table_pointer(physical) else { continue; };
        if unsafe { core::slice::from_raw_parts(table, 4) } == b"APIC" {
            let length = table_length(table)?;
            if length < 44 || length > 1024 * 1024 { return Err("ACPI MADT LENGTH IS INVALID"); }
            if checksum(unsafe { core::slice::from_raw_parts(table, length) }) != 0 { return Err("ACPI MADT CHECKSUM FAILED"); }
            return Ok(physical);
        }
    }
    Err("ACPI MADT WAS NOT FOUND IN THE ROOT TABLE")
}

fn parse_madt(physical: u64) -> Result<MadtInfo, &'static str> {
    let table = table_pointer(physical)?;
    let length = table_length(table)?;
    if length < 44 || length > 1024 * 1024 { return Err("ACPI MADT LENGTH IS INVALID"); }
    let mut result = MadtInfo::empty();
    result.lapic_physical = unsafe { read_volatile(table.add(36).cast::<u32>()) } as u64;
    let mut offset = 44usize;
    let mut entries = 0usize;
    while offset < length {
        if length - offset < 2 { return Err("ACPI MADT HAS A TRUNCATED ENTRY HEADER"); }
        let entry_type = unsafe { read_volatile(table.add(offset)) };
        let entry_len = unsafe { read_volatile(table.add(offset + 1)) } as usize;
        if entry_len < 2 || entry_len > length - offset { return Err("ACPI MADT ENTRY LENGTH IS INVALID"); }
        match entry_type {
            1 => {
                if entry_len < 12 { return Err("ACPI MADT I/O APIC ENTRY IS TOO SHORT"); }
                if result.ioapic_count >= IOAPIC_MAX { return Err("ACPI MADT DESCRIBES MORE I/O APICS THAN THE DRIVER SUPPORTS"); }
                let entry = unsafe { table.add(offset) };
                let item = IoApicInfo {
                    physical: unsafe { read_volatile(entry.add(4).cast::<u32>()) },
                    gsi_base: unsafe { read_volatile(entry.add(8).cast::<u32>()) },
                    ..IoApicInfo::EMPTY
                };
                if item.physical == 0 || item.physical & 0xFFF != 0 { return Err("ACPI MADT I/O APIC ADDRESS IS ZERO OR NOT PAGE-ALIGNED"); }
                if result.ioapics[..result.ioapic_count].iter().any(|existing| existing.physical == item.physical || existing.gsi_base == item.gsi_base) {
                    return Err("ACPI MADT CONTAINS DUPLICATE I/O APIC ROUTING INFORMATION");
                }
                result.ioapics[result.ioapic_count] = item;
                result.ioapic_count += 1;
            }
            2 => {
                if entry_len < 10 { return Err("ACPI MADT INTERRUPT SOURCE OVERRIDE IS TOO SHORT"); }
                let entry = unsafe { table.add(offset) };
                if unsafe { read_volatile(entry.add(2)) } == 0 {
                    let source = unsafe { read_volatile(entry.add(3)) };
                    let item = Override {
                        gsi: unsafe { read_volatile(entry.add(4).cast::<u32>()) },
                        flags: unsafe { read_volatile(entry.add(8).cast::<u16>()) }, present: true,
                    };
                    match source {
                        0 => {
                            if result.timer_override.present { return Err("ACPI MADT DUPLICATES THE PIT INTERRUPT OVERRIDE"); }
                            result.timer_override = item;
                        }
                        1 => {
                            if result.keyboard_override.present { return Err("ACPI MADT DUPLICATES THE KEYBOARD INTERRUPT OVERRIDE"); }
                            result.keyboard_override = item;
                        }
                        _ => {}
                    }
                }
            }
            5 => {
                if entry_len < 12 { return Err("ACPI MADT LOCAL APIC ADDRESS OVERRIDE IS TOO SHORT"); }
                let entry = unsafe { table.add(offset) };
                result.lapic_physical = unsafe { read_volatile(entry.add(4).cast::<u64>()) };
            }
            _ => {}
        }
        offset += entry_len;
        entries += 1;
        if entries > 512 { return Err("ACPI MADT ENTRY COUNT EXCEEDS THE SAFETY LIMIT"); }
    }
    Ok(result)
}

fn table_pointer(physical: u64) -> Result<*mut u8, &'static str> {
    if physical == 0 || physical >= 0x1_0000_0000 { return Err("ACPI TABLE ADDRESS IS OUTSIDE THE 4-GIB HHDM LIMIT"); }
    memory::physical_to_virtual(physical).ok_or("ACPI TABLE IS NOT HHDM-ACCESSIBLE")
}
fn table_length(table: *mut u8) -> Result<usize, &'static str> {
    let len = unsafe { read_volatile(table.add(4).cast::<u32>()) } as usize;
    if len < 36 { Err("ACPI SDT HEADER LENGTH IS INVALID") } else { Ok(len) }
}
fn checksum(bytes: &[u8]) -> u8 { bytes.iter().fold(0u8, |sum, value| sum.wrapping_add(*value)) }

unsafe fn mmio_read(base: usize, offset: usize) -> u32 { unsafe { read_volatile((base + offset) as *const u32) } }
unsafe fn mmio_write(base: usize, offset: usize, value: u32) { unsafe { write_volatile((base + offset) as *mut u32, value); } }
unsafe fn ioapic_read(base: usize, register: u8) -> u32 {
    unsafe { mmio_write(base, IOAPIC_SELECT, register as u32); mmio_read(base, IOAPIC_WINDOW) }
}
unsafe fn ioapic_write(base: usize, register: u8, value: u32) {
    unsafe { mmio_write(base, IOAPIC_SELECT, register as u32); mmio_write(base, IOAPIC_WINDOW, value); }
}
fn write_redirection(base: usize, index: u32, high: u32, low: u32) {
    let register = IOAPIC_REG_REDIR_BASE.wrapping_add((index * 2) as u8);
    unsafe { ioapic_write(base, register + 1, high); ioapic_write(base, register, low); }
}
unsafe fn read_msr(msr: u32) -> u64 {
    let low: u32; let high: u32;
    unsafe { core::arch::asm!("rdmsr", in("ecx") msr, out("eax") low, out("edx") high, options(nomem, nostack)); }
    ((high as u64) << 32) | low as u64
}
unsafe fn write_msr(msr: u32, value: u64) {
    unsafe { core::arch::asm!("wrmsr", in("ecx") msr, in("eax") value as u32, in("edx") (value >> 32) as u32, options(nomem, nostack)); }
}

pub fn eoi() {
    let base = LAPIC_BASE.load(Ordering::Acquire);
    if base != 0 { unsafe { mmio_write(base, APIC_EOI, 0); } }
}

pub fn stats() -> ApicStats {
    ApicStats { active: is_active(), local_apic_id: LAPIC_ID.load(Ordering::Acquire),
        local_apic_version: LAPIC_VERSION_VALUE.load(Ordering::Acquire), io_apics: IOAPIC_COUNT.load(Ordering::Acquire),
        timer_gsi: TIMER_GSI.load(Ordering::Acquire), keyboard_gsi: KEYBOARD_GSI.load(Ordering::Acquire),
        timer_interrupts: IRQ_COUNT[0].load(Ordering::Acquire), keyboard_interrupts: IRQ_COUNT[1].load(Ordering::Acquire) }
}

pub fn record_irq(vector: u64) {
    match vector { 32 => { IRQ_COUNT[0].fetch_add(1, Ordering::Relaxed); }, 33 => { IRQ_COUNT[1].fetch_add(1, Ordering::Relaxed); }, _ => {} }
}

pub fn self_test() -> Result<(), &'static str> {
    if !is_active() { return Err("XAPIC/I/O APIC ROUTING IS NOT ACTIVE"); }
    if LAPIC_BASE.load(Ordering::Acquire) == 0 || IOAPIC_COUNT.load(Ordering::Acquire) == 0 {
        return Err("APIC MMIO BASES WERE NOT RECORDED");
    }
    if TIMER_GSI.load(Ordering::Acquire) == KEYBOARD_GSI.load(Ordering::Acquire) {
        return Err("PIT AND KEYBOARD GSI ROUTES COLLIDE");
    }
    Ok(())
}
