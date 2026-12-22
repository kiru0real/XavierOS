//! Small built-in driver registry used by diagnostics and Device Manager.
//!
//! This is a static registry, not a dynamic module loader. Drivers register their
//! probe/initialization result during boot; hotplug and unload are not implemented.

use crate::sync::SpinLock;

const MAX_DRIVERS: usize = 12;

#[derive(Clone, Copy, PartialEq, Eq)]
pub enum DriverState { Unregistered, Discovered, Initializing, Active, Failed, Unsupported }

impl DriverState {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Unregistered => "UNREGISTERED", Self::Discovered => "DISCOVERED",
            Self::Initializing => "INITIALIZING", Self::Active => "ACTIVE",
            Self::Failed => "FAILED", Self::Unsupported => "UNSUPPORTED",
        }
    }
}

#[derive(Clone, Copy)]
pub struct DriverRecord {
    pub name: &'static str,
    pub bus: &'static str,
    pub vendor_id: u16,
    pub device_id: u16,
    pub state: DriverState,
}
impl DriverRecord {
    const EMPTY: Self = Self { name: "", bus: "", vendor_id: 0, device_id: 0, state: DriverState::Unregistered };
}

struct Registry { entries: [DriverRecord; MAX_DRIVERS], count: usize, transitions: u64 }
impl Registry { const fn new() -> Self { Self { entries: [DriverRecord::EMPTY; MAX_DRIVERS], count: 0, transitions: 0 } } }
static REGISTRY: SpinLock<Registry> = SpinLock::new(Registry::new());

pub fn initialize() {
    let mut registry = REGISTRY.lock();
    if registry.count != 0 { return; }
    let builtins = [
        DriverRecord { name: "PCI CONFIGURATION", bus: "PCI", vendor_id: 0, device_id: 0, state: DriverState::Discovered },
        DriverRecord { name: "VIRTIO BLOCK", bus: "PCI", vendor_id: 0x1AF4, device_id: 0x1042, state: DriverState::Discovered },
        DriverRecord { name: "VIRTIO NETWORK", bus: "PCI", vendor_id: 0x1AF4, device_id: 0x1041, state: DriverState::Discovered },
        DriverRecord { name: "INTEL E1000", bus: "PCI", vendor_id: 0x8086, device_id: 0, state: DriverState::Discovered },
        DriverRecord { name: "ATA PIO", bus: "LEGACY IO", vendor_id: 0, device_id: 0, state: DriverState::Discovered },
        DriverRecord { name: "XAPIC / IOAPIC", bus: "ACPI PLATFORM", vendor_id: 0, device_id: 0, state: DriverState::Discovered },
        DriverRecord { name: "DEFERRED I/O", bus: "KERNEL", vendor_id: 0, device_id: 0, state: DriverState::Discovered },
    ];
    for record in builtins {
        let index = registry.count;
        registry.entries[index] = record;
        registry.count = index + 1;
    }
}

pub fn set_state(name: &'static str, state: DriverState) -> bool {
    let mut registry = REGISTRY.lock();
    let count = registry.count;
    if let Some(index) = registry.entries[..count].iter().position(|entry| entry.name == name) {
        let changed = registry.entries[index].state != state;
        registry.entries[index].state = state;
        if changed { registry.transitions = registry.transitions.saturating_add(1); }
        true
    } else { false }
}

pub fn for_each(mut visit: impl FnMut(DriverRecord)) {
    let (entries, count) = { let registry = REGISTRY.lock(); (registry.entries, registry.count) };
    for item in entries.iter().take(count).copied() { visit(item); }
}

#[derive(Clone, Copy)]
pub struct DriverStats { pub count: usize, pub active: usize, pub failed: usize, pub transitions: u64 }
pub fn stats() -> DriverStats {
    let registry = REGISTRY.lock();
    let active = registry.entries[..registry.count].iter().filter(|entry| entry.state == DriverState::Active).count();
    let failed = registry.entries[..registry.count].iter().filter(|entry| entry.state == DriverState::Failed).count();
    DriverStats { count: registry.count, active, failed, transitions: registry.transitions }
}

pub fn self_test() -> Result<(), &'static str> {
    if REGISTRY.lock().count == 0 { return Err("DRIVER REGISTRY IS EMPTY"); }
    let stats = stats();
    if stats.count > MAX_DRIVERS || stats.active + stats.failed > stats.count { return Err("DRIVER REGISTRY COUNTS ARE INVALID"); }
    Ok(())
}
