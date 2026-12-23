#![no_std]
#![no_main]

mod memory;
mod sync;
mod vm;
mod klog;
mod interrupts;
mod heap;
mod fs;
mod ata;
mod diskfs;
mod vfs;
mod task;
mod crypto;
mod users;
mod net;
mod clock;
mod config;
mod desktop;
mod pci;
mod virtio_blk;
mod graphics;
mod apic;
mod drivers;
mod virtio_net;
mod async_io;

use memory::MemoryStats;
use core::arch::asm;
use core::panic::PanicInfo;
use core::ptr::{addr_of, read_volatile, write_volatile};
use core::sync::atomic::{AtomicU8, Ordering};

const COM1: u16 = 0x3F8;
static SHIFT_STATE: AtomicU8 = AtomicU8::new(0);
static CONTROL_STATE: AtomicU8 = AtomicU8::new(0);
static EXTENDED_SCANCODE: AtomicU8 = AtomicU8::new(0);
const LIMINE_COMMON_MAGIC: [u64; 2] = [
    0xC7B1_DD30_DF4C_8B88,
    0x0A82_E883_A194_F07B,
];

// Ask Limine to negotiate its base protocol revision.
#[used]
#[unsafe(link_section = ".limine_requests")]
static mut LIMINE_BASE_REVISION: [u64; 3] = [
    0xF956_2B2D_5C95_A6C8,
    0x6A7B_3849_4453_6BDC,
    4,
];

/// Return the base revision actually selected by Limine, but only when the
/// requested revision was accepted. Limine replaces word 1 with the loaded
/// revision and sets word 2 to zero on success.
pub(crate) fn limine_base_revision() -> Option<u64> {
    let tag = core::ptr::addr_of!(LIMINE_BASE_REVISION).cast::<u64>();
    let first = unsafe { read_volatile(tag) };
    let loaded = unsafe { read_volatile(tag.add(1)) };
    let status = unsafe { read_volatile(tag.add(2)) };
    if first != 0xF956_2B2D_5C95_A6C8
        || loaded == 0x6A7B_3849_4453_6BDC
        || status != 0
    {
        None
    } else {
        Some(loaded)
    }
}

#[used]
#[unsafe(link_section = ".limine_requests_start")]
static LIMINE_REQUESTS_START: [u64; 4] = [
    0xF6B8_F4B3_9DE7_D1AE,
    0xFAB9_1A69_40FC_B9CF,
    0x785C_6ED0_15D3_E316,
    0x181E_920A_7852_B9D9,
];

// Limine framebuffer protocol structures (C ABI, as defined by limine-protocol).
#[repr(C)]
struct FramebufferResponse {
    revision: u64,
    framebuffer_count: u64,
    framebuffers: *mut *mut Framebuffer,
}

#[repr(C)]
#[derive(Clone, Copy)]
pub(crate) struct Framebuffer {
    pub(crate) address: *mut u8,
    pub(crate) width: u64,
    pub(crate) height: u64,
    pub(crate) pitch: u64,
    pub(crate) bpp: u16,
    pub(crate) memory_model: u8,
    pub(crate) red_mask_size: u8,
    pub(crate) red_mask_shift: u8,
    pub(crate) green_mask_size: u8,
    pub(crate) green_mask_shift: u8,
    pub(crate) blue_mask_size: u8,
    pub(crate) blue_mask_shift: u8,
    pub(crate) unused: [u8; 7],
    pub(crate) edid_size: u64,
    pub(crate) edid: *mut u8,
    pub(crate) mode_count: u64,
    pub(crate) modes: *mut *mut u8,
}

#[repr(C)]
struct FramebufferRequest {
    magic: [u64; 2],
    id: [u64; 2],
    revision: u64,
    response: *mut FramebufferResponse,
}

#[used]
#[unsafe(link_section = ".limine_requests")]
static mut FRAMEBUFFER_REQUEST: FramebufferRequest = FramebufferRequest {
    magic: LIMINE_COMMON_MAGIC,
    id: [0x9D58_27DC_D881_DD75, 0xA314_8604_F6FA_B11B],
    revision: 0,
    response: core::ptr::null_mut(),
};

#[used]
#[unsafe(link_section = ".limine_requests_end")]
static LIMINE_REQUESTS_END: [u64; 2] = [
    0xADC0_E053_1BB1_0D03,
    0x9572_709F_3176_4C62,
];

#[unsafe(no_mangle)]
pub extern "C" fn _start() -> ! {
    unsafe { asm!("cli", options(nomem, nostack)); }
    serial_init();
    serial_write("Limine base revision: ");
    match limine_base_revision() {
        Some(revision) => serial_write_u64(revision),
        None => serial_write("REQUEST NOT ACCEPTED"),
    }
    serial_write("\r\n");
    interrupts::initialize();
    interrupts::initialize_hardware();
    let mouse_ready = interrupts::initialize_ps2_mouse();
    serial_write(if mouse_ready {
        "PS/2 auxiliary mouse initialized in polling mode.\r\n"
    } else {
        "PS/2 mouse unavailable; desktop keyboard navigation remains enabled.\r\n"
    });
    serial_write("\r\nXavierOS v0.2.7\r\n");
    klog::log(klog::Level::Info, "kernel entry reached");
    serial_write("Rust x86_64 kernel entered.\r\n");
    serial_write("Requesting Limine framebuffer...\r\n");

    let response = unsafe { read_volatile(addr_of!(FRAMEBUFFER_REQUEST.response)) };
    if response.is_null() {
        serial_write("ERROR: Limine returned no framebuffer response.\r\n");
        halt_forever();
    }

    let count = unsafe { read_volatile(addr_of!((*response).framebuffer_count)) };
    let list = unsafe { read_volatile(addr_of!((*response).framebuffers)) };
    if count == 0 || list.is_null() {
        serial_write("ERROR: Limine framebuffer list is empty.\r\n");
        halt_forever();
    }

    let framebuffer_ptr = unsafe { read_volatile(list) };
    if framebuffer_ptr.is_null() {
        serial_write("ERROR: First framebuffer pointer is null.\r\n");
        halt_forever();
    }

    let framebuffer = unsafe { read_volatile(framebuffer_ptr) };
    serial_write("Limine framebuffer response received.\r\n");
    serial_write("Framebuffer mode: ");
    serial_write_u64(framebuffer.width);
    serial_write("x");
    serial_write_u64(framebuffer.height);
    serial_write("x");
    serial_write_u64(framebuffer.bpp as u64);
    serial_write(" pitch=");
    serial_write_u64(framebuffer.pitch);
    serial_write(" memory-model=");
    serial_write_u64(framebuffer.memory_model as u64);
    serial_write("\r\n");

    serial_write("Reading Limine memory map...\r\n");
    let memory_summary: Option<(MemoryStats, bool)> = match memory::initialize() {
        Ok(stats) => {
            serial_write("Memory-map entries: ");
            serial_write_u64(stats.entry_count as u64);
            serial_write("\r\nUsable RAM reported by Limine: ");
            serial_write_u64(stats.total_usable_bytes / (1024 * 1024));
            serial_write(" MiB\r\nHHDM direct-map offset: 0x");
            serial_write_u64_hex(stats.hhdm_offset);
            serial_write("\r\nHHDM direct map: READY\r\nPMM-managed pages below 4 GiB: ");
            serial_write_u64(stats.managed_pages as u64);
            serial_write("\r\nPMM free pages: ");
            serial_write_u64(memory::free_page_count() as u64);
            serial_write("\r\n");

            match memory::self_test() {
                Ok(()) => {
                    serial_write("PMM self-test: PASS (allocate/free/double-free guard).\r\n");
                    serial_write("HHDM test: PASS (zero page + read/write verification).\r\n");
                    Some((stats, true))
                }
                Err(error) => {
                    serial_write("PMM self-test: FAIL: ");
                    serial_write(error);
                    serial_write("\r\n");
                    Some((stats, false))
                }
            }
        }
        Err(error) => {
            serial_write("ERROR: Memory manager initialization failed: ");
            serial_write(error);
            serial_write("\r\n");
            None
        }
    };

    let vm_ready = if memory::is_initialized() {
        match vm::initialize() {
            Ok(()) => {
                serial_write("Virtual memory manager initialized from active Limine page tables.\r\n");
                klog::log(klog::Level::Info, "virtual memory manager ready");
                true
            }
            Err(error) => {
                serial_write("WARNING: Virtual memory manager unavailable: ");
                serial_write(error);
                serial_write("\r\n");
                klog::log(klog::Level::Warn, "virtual memory manager initialization failed");
                false
            }
        }
    } else { false };

    match memory_summary {
        Some((_, true)) => match heap::initialize() {
            Ok(stats) => {
                serial_write("Kernel heap self-test will be available in the shell. Capacity: ");
                serial_write_u64(stats.capacity_bytes as u64);
                serial_write(" bytes; free: ");
                serial_write_u64(stats.free_bytes as u64);
                serial_write(" bytes.\r\n");
                klog::log(klog::Level::Info, "kernel heap ready");
            }
            Err(error) => {
                serial_write("WARNING: Kernel heap initialization failed: ");
                serial_write(error);
                serial_write("\r\n");
            }
        },
        Some((_, false)) => serial_write("WARNING: Heap initialization skipped because PMM self-test failed.\r\n"),
        None => serial_write("WARNING: Heap initialization skipped because memory manager is unavailable.\r\n"),
    }

    drivers::initialize();
    drivers::set_state("XAPIC / IOAPIC", drivers::DriverState::Initializing);
    match apic::initialize() {
        Ok(stats) => {
            drivers::set_state("XAPIC / IOAPIC", drivers::DriverState::Active);
            serial_write("xAPIC / I/O APIC routing active. IOAPIC count: ");
            serial_write_u64(stats.io_apics as u64);
            serial_write("; Local APIC ID: ");
            serial_write_u64(stats.local_apic_id as u64);
            serial_write(".\r\n");
            klog::log(klog::Level::Info, "xAPIC and I/O APIC routing initialized");
        }
        Err(error) => {
            drivers::set_state("XAPIC / IOAPIC", drivers::DriverState::Unsupported);
            serial_write("APIC unavailable; retaining legacy PIC/PIT routing: ");
            serial_write(error);
            serial_write("\r\n");
            klog::log(klog::Level::Warn, "APIC unavailable; legacy PIC fallback active");
        }
    }

    drivers::set_state("PCI CONFIGURATION", drivers::DriverState::Initializing);
    match pci::initialize() {
        Ok(stats) => {
            serial_write("PCI bus enumeration complete. Devices found: ");
            serial_write_u64(stats.devices as u64);
            if stats.table_overflow { serial_write(" (DEVICE TABLE FULL)"); }
            serial_write(".\r\n");
            drivers::set_state("PCI CONFIGURATION", drivers::DriverState::Active);
            klog::log(klog::Level::Info, "PCI bus manager initialized");
        }
        Err(error) => {
            serial_write("WARNING: PCI enumeration failed: ");
            serial_write(error);
            serial_write("\r\n");
            drivers::set_state("PCI CONFIGURATION", drivers::DriverState::Failed);
            klog::log(klog::Level::Warn, "PCI bus manager initialization failed");
        }
    }
    drivers::set_state("VIRTIO BLOCK", drivers::DriverState::Initializing);
    match virtio_blk::initialize() {
        Ok(sectors) => {
            serial_write("VirtIO Block ready. Sectors: ");
            serial_write_u64(sectors);
            serial_write(".\r\n");
            drivers::set_state("VIRTIO BLOCK", drivers::DriverState::Active);
            klog::log(klog::Level::Info, "VirtIO block driver initialized");
        }
        Err(error) => {
            serial_write("VirtIO Block unavailable; ATA PIO fallback will be used if present: ");
            serial_write(error);
            serial_write("\r\n");
            drivers::set_state("VIRTIO BLOCK", if pci::find(0x1AF4, 0x1042).is_some() {
                drivers::DriverState::Failed
            } else { drivers::DriverState::Unsupported });
        }
    }

    drivers::set_state("ATA PIO", drivers::DriverState::Initializing);
    match diskfs::initialize() {
        Ok(info) => {
            klog::log(klog::Level::Info, "writable disk filesystem mounted");
            serial_write("Writable XVDISKFS mounted. Block sectors: ");
            serial_write_u64(info.total_sectors as u64);
            serial_write("; files: ");
            serial_write_u64(info.files as u64);
            serial_write("; directories: ");
            serial_write_u64(info.directories as u64);
            serial_write(".\r\n");
        }
        Err(error) => {
            serial_write("Writable disk filesystem unavailable: ");
            serial_write(error);
            serial_write("\r\n");
        }
    }
    if virtio_blk::is_ready() {
        // The storage facade is ready through VirtIO; that must not be mistaken
        // for a successfully probed legacy ATA controller.
        drivers::set_state("ATA PIO", drivers::DriverState::Unsupported);
    } else if ata::is_ready() {
        drivers::set_state("ATA PIO", drivers::DriverState::Active);
    } else {
        drivers::set_state("ATA PIO", drivers::DriverState::Failed);
    }
    drivers::set_state("DEFERRED I/O", drivers::DriverState::Initializing);
    drivers::set_state("DEFERRED I/O", if ata::is_ready() {
        drivers::DriverState::Active
    } else { drivers::DriverState::Unsupported });

    match config::initialize() {
        Ok(true) => serial_write("Persistent XavierOS configuration loaded.\r\n"),
        Ok(false) => serial_write("No saved configuration found; defaults are active.\r\n"),
        Err(error) => {
            serial_write("Configuration unavailable; safe defaults are active: ");
            serial_write(error);
            serial_write("\r\n");
        }
    }
    match users::initialize() {
        Ok(()) => {
            serial_write("Local user database ready; initial console identity is live.\r\n");
            serial_write("User account access is experimental and does not isolate kernel privileges.\r\n");
        }
        Err(error) => {
            serial_write("User database unavailable: ");
            serial_write(error);
            serial_write("; continuing in live session.\r\n");
        }
    }

    drivers::set_state("VIRTIO NETWORK", drivers::DriverState::Initializing);
    drivers::set_state("INTEL E1000", drivers::DriverState::Initializing);
    match net::initialize() {
        Ok(()) => {
            if virtio_net::is_ready() {
                drivers::set_state("VIRTIO NETWORK", drivers::DriverState::Active);
                drivers::set_state("INTEL E1000", if pci::find_class(0x02, 0x00, None).is_some() {
                    drivers::DriverState::Discovered
                } else { drivers::DriverState::Unsupported });
                klog::log(klog::Level::Info, "VirtIO network driver ready");
                serial_write("VirtIO Network driver initialized (polled RX/TX queues).\r\n");
            } else {
                drivers::set_state("VIRTIO NETWORK", if pci::find(0x1AF4, 0x1041).is_some() {
                    drivers::DriverState::Failed
                } else { drivers::DriverState::Unsupported });
                drivers::set_state("INTEL E1000", if net::is_ready() { drivers::DriverState::Active } else {
                    drivers::DriverState::Unsupported });
                klog::log(klog::Level::Info, "E1000 network fallback ready");
                serial_write("E1000 network driver initialized (fallback).\r\n");
            }
            let settings = config::current();
            if settings.use_dhcp {
                // DHCP waits on the PIT tick counter. Keep boot responsive by
                // deferring the synchronous exchange until the desktop has
                // presented its first frame and enabled interrupts.
                serial_write("Saved network mode is DHCP; lease request deferred until the desktop is visible.\r\n");
            } else {
                net::use_static_fallback();
                serial_write("Saved network mode is STATIC; using QEMU fallback profile.\r\n");
            }
        }
        Err(error) => {
            drivers::set_state("VIRTIO NETWORK", if pci::find(0x1AF4, 0x1041).is_some() {
                drivers::DriverState::Failed
            } else { drivers::DriverState::Unsupported });
            drivers::set_state("INTEL E1000", if pci::find_class(0x02, 0x00, None).is_some() {
                drivers::DriverState::Failed
            } else { drivers::DriverState::Unsupported });
            serial_write("Network unavailable: ");
            serial_write(error);
            serial_write("\r\n");
        }
    }

    if !framebuffer_is_supported(&framebuffer) {
        serial_write("ERROR: Unsupported framebuffer format or dimensions.\r\n");
        halt_forever();
    }

    serial_write("Framebuffer ready. Starting interactive console...\r\n");
    if vm_ready { klog::log(klog::Level::Info, "kernel diagnostics initialized"); }
    desktop::run(&framebuffer, memory_summary, mouse_ready)
}

fn halt_forever() -> ! {
    loop {
        unsafe { asm!("cli; hlt", options(nomem, nostack)); }
    }
}


const CONSOLE_MAX_COLS: usize = 120;
const CONSOLE_MAX_LINES: usize = 64;
const FETCH_RESPONSE_CAPACITY: usize = 16 * 1024;
static mut FETCH_RESPONSE_BUFFER: [u8; FETCH_RESPONSE_CAPACITY] = [0; FETCH_RESPONSE_CAPACITY];

const CONSOLE_INPUT_CAPACITY: usize = 128;
const CONSOLE_TEXT_X: usize = 40;
const CONSOLE_TEXT_Y: usize = 116;
const CONSOLE_FOOTER_HEIGHT: usize = 42;

#[derive(Clone, Copy)]
struct ConsoleLine {
    bytes: [u8; CONSOLE_MAX_COLS],
    len: usize,
}

impl ConsoleLine {
    const fn empty() -> Self {
        Self { bytes: [b' '; CONSOLE_MAX_COLS], len: 0 }
    }
}

struct Console {
    framebuffer: Framebuffer,
    lines: [ConsoleLine; CONSOLE_MAX_LINES],
    line_count: usize,
    scale: usize,
    line_height: usize,
    max_cols: usize,
    windowed: bool,
    rendered_line_count: usize,
    rendered_first_line: usize,
    scroll_generation: usize,
    rendered_scroll_generation: usize,
    full_repaint_pending: bool,
}

impl Console {
    fn new(framebuffer: Framebuffer, windowed: bool) -> Self {
        // Windowed Terminal uses a compact one-pixel font so the shell fits the
        // content area of a normal desktop window instead of drawing a second
        // full-screen console chrome inside it.
        let scale = if windowed { 1 } else if framebuffer.width >= 640 { 2 } else { 1 };
        let horizontal_padding = if windowed { 32 } else { 80 };
        let max_cols = (framebuffer.width as usize)
            .saturating_sub(horizontal_padding)
            .checked_div(6 * scale)
            .unwrap_or(1)
            .max(20)
            .min(CONSOLE_MAX_COLS);
        Self {
            framebuffer,
            lines: [ConsoleLine::empty(); CONSOLE_MAX_LINES],
            line_count: 1,
            scale,
            line_height: 7 * scale + 4,
            max_cols,
            windowed,
            rendered_line_count: 0,
            rendered_first_line: 0,
            scroll_generation: 0,
            rendered_scroll_generation: 0,
            full_repaint_pending: false,
        }
    }

    fn text_origin(&self) -> (usize, usize) {
        if self.windowed { (16, 52) } else { (CONSOLE_TEXT_X, CONSOLE_TEXT_Y) }
    }

    fn footer_height(&self) -> usize {
        if self.windowed { 24 } else { CONSOLE_FOOTER_HEIGHT }
    }

    fn clear(&mut self) {
        self.lines = [ConsoleLine::empty(); CONSOLE_MAX_LINES];
        self.line_count = 1;
        self.rendered_line_count = 0;
        self.rendered_first_line = 0;
        self.scroll_generation = 0;
        self.rendered_scroll_generation = 0;
        // CLEAR invalidates every pixel in the Terminal content area, not just
        // the rows represented by the new one-line console model. Force the
        // next render_pending() to repaint the full window chrome and panel.
        self.full_repaint_pending = true;
    }

    fn write(&mut self, text: &str) {
        serial_write(text);
        for byte in text.bytes() {
            match byte {
                b'\r' => {}
                b'\n' => self.newline(),
                b'\t' => {
                    for _ in 0..4 { self.put_byte(b' '); }
                }
                32..=126 => self.put_byte(byte.to_ascii_uppercase()),
                _ => {}
            }
        }
    }

    fn write_line(&mut self, text: &str) {
        self.write(text);
        self.newline();
    }

    fn write_decimal(&mut self, value: u64) {
        let mut buffer = [0u8; 20];
        self.write(decimal_text(value, &mut buffer));
    }

    fn write_hex(&mut self, value: u64) {
        const HEX: &[u8; 16] = b"0123456789ABCDEF";
        let mut buffer = [b'0'; 16];
        for (index, byte) in buffer.iter_mut().enumerate() {
            let shift = 60 - index * 4;
            *byte = HEX[((value >> shift) & 0xF) as usize];
        }
        self.write(core::str::from_utf8(&buffer).unwrap_or("0000000000000000"));
    }

    fn put_byte(&mut self, byte: u8) {
        let index = self.line_count - 1;
        if self.lines[index].len >= self.max_cols {
            self.newline();
        }
        let index = self.line_count - 1;
        let column = self.lines[index].len;
        if column < CONSOLE_MAX_COLS {
            self.lines[index].bytes[column] = byte;
            self.lines[index].len += 1;
        }
    }

    fn backspace(&mut self) {
        let index = self.line_count - 1;
        if self.lines[index].len > 0 {
            self.lines[index].len -= 1;
            let column = self.lines[index].len;
            self.lines[index].bytes[column] = b' ';
        }
    }

    fn newline(&mut self) {
        if self.line_count < CONSOLE_MAX_LINES {
            self.lines[self.line_count] = ConsoleLine::empty();
            self.line_count += 1;
        } else {
            self.lines.copy_within(1..CONSOLE_MAX_LINES, 0);
            self.lines[CONSOLE_MAX_LINES - 1] = ConsoleLine::empty();
            self.scroll_generation = self.scroll_generation.wrapping_add(1);
        }
        serial_write("\r\n");
    }

    fn input_limit(&self, prompt_len: usize) -> usize {
        self.max_cols.saturating_sub(prompt_len + 1).min(CONSOLE_INPUT_CAPACITY)
    }

    fn visible_rows(&self) -> usize {
        let (_, text_y) = self.text_origin();
        let available = (self.framebuffer.height as usize)
            .saturating_sub(self.footer_height() + text_y + 8);
        (available / self.line_height).max(1)
    }

    fn draw_chrome(&self) {
        let fb = &self.framebuffer;
        let width = fb.width as usize;
        let height = fb.height as usize;
        if self.windowed {
            let background = rgb(fb, 8, 13, 24);
            let header = rgb(fb, 16, 25, 42);
            let panel = rgb(fb, 11, 18, 31);
            let line = rgb(fb, 45, 64, 88);
            fill_rect(fb, 0, 0, width, height, background);
            fill_rect(fb, 0, 0, width, 32, header);
            fill_rect(fb, 0, 31, width, 2, rgb(fb, 78, 207, 245));
            draw_text(fb, 14, 11, "TERMINAL SESSION", 1, rgb(fb, 102, 224, 255));
            draw_text(fb, width.saturating_sub(120), 11, "XVR / SHELL", 1, rgb(fb, 133, 156, 189));
            let panel_bottom = height.saturating_sub(27);
            fill_rect(fb, 8, 39, width.saturating_sub(16), panel_bottom.saturating_sub(39), panel);
            fill_rect(fb, 8, 39, 2, panel_bottom.saturating_sub(39), rgb(fb, 81, 200, 166));
            let footer_y = height.saturating_sub(24);
            fill_rect(fb, 0, footer_y, width, 24, header);
            fill_rect(fb, 0, footer_y, width, 1, line);
            draw_text(fb, 12, height.saturating_sub(15), "ESC CLOSE  |  CTRL+C CANCEL  |  TAB COMPLETE", 1, rgb(fb, 141, 164, 195));
            return;
        }
        let background = rgb(fb, 10, 15, 29);
        let header = rgb(fb, 19, 28, 49);
        let panel = rgb(fb, 12, 18, 32);
        let border = rgb(fb, 49, 66, 93);
        let cyan = rgb(fb, 68, 205, 255);

        fill_rect(fb, 0, 0, width, height, background);
        fill_rect(fb, 0, 0, width, 82, header);
        fill_rect(fb, 0, 80, width, 4, cyan);
        draw_text(fb, 32, 20, "XAVIEROS", 3, rgb(fb, 89, 218, 255));
        draw_text(fb, 230, 30, "INTERACTIVE CONSOLE", 2, rgb(fb, 225, 234, 249));
        fill_rect(fb, 32, 96, width.saturating_sub(64), 2, border);

        let panel_bottom = height.saturating_sub(CONSOLE_FOOTER_HEIGHT + 6);
        fill_rect(
            fb,
            24,
            104,
            width.saturating_sub(48),
            panel_bottom.saturating_sub(104),
            panel,
        );
        fill_rect(fb, 24, 104, 3, panel_bottom.saturating_sub(104), rgb(fb, 95, 225, 170));

        let footer_y = height.saturating_sub(CONSOLE_FOOTER_HEIGHT);
        fill_rect(fb, 0, footer_y, width, CONSOLE_FOOTER_HEIGHT, header);
        fill_rect(fb, 0, footer_y, width, 2, border);
        draw_text(
            fb,
            32,
            height.saturating_sub(27),
            "XAVIEROS // BUILD 0.2.7 // INTERACTIVE CONSOLE",
            if width >= 640 { 2 } else { 1 },
            rgb(fb, 151, 169, 196),
        );
    }

    fn render(&mut self) {
        self.draw_chrome();
        let visible_rows = self.visible_rows();
        let first_line = self.line_count.saturating_sub(visible_rows);
        for line_index in first_line..self.line_count {
            self.render_line_at(line_index, first_line);
        }
        self.rendered_line_count = self.line_count;
        self.rendered_first_line = first_line;
        self.rendered_scroll_generation = self.scroll_generation;
        self.full_repaint_pending = false;
        crate::graphics::present();
    }

    // Append-only command output is drawn into the rows that changed. A full
    // Terminal repaint is reserved for scrolling the bounded history buffer.
    fn render_pending(&mut self) {
        // A command such as CLEAR discards old buffered lines. Incremental
        // rendering cannot erase rows that are no longer present in the model.
        if self.full_repaint_pending {
            self.render();
            return;
        }
        let first_line = self.line_count.saturating_sub(self.visible_rows());
        if self.rendered_scroll_generation != self.scroll_generation
            || self.rendered_first_line != first_line
        {
            // When the visible viewport advances, existing rows have to move.
            // For ordinary append-only output, only the newly added rows are drawn.
            self.render();
            return;
        }
        let start = self.rendered_line_count.max(first_line);
        for line_index in start..self.line_count {
            self.render_line_at(line_index, first_line);
        }
        self.rendered_line_count = self.line_count;
        crate::graphics::present();
    }

    fn render_completed_line(&self) {
        if self.line_count > 1 {
            let first_line = self.line_count.saturating_sub(self.visible_rows());
            self.render_line_at(self.line_count - 2, first_line);
        }
    }

    fn render_line_at(&self, line_index: usize, first_line: usize) {
        if line_index < first_line || line_index >= self.line_count { return; }
        let (text_x, text_y) = self.text_origin();
        let screen_row = line_index - first_line;
        let y = text_y + screen_row * self.line_height;
        let left = if self.windowed { 8 } else { 32 };
        let horizontal_padding = if self.windowed { 16 } else { 64 };
        fill_rect(
            &self.framebuffer,
            left,
            y,
            (self.framebuffer.width as usize).saturating_sub(horizontal_padding),
            self.line_height,
            rgb(&self.framebuffer, 11, 18, 31),
        );
        let line = &self.lines[line_index];
        let len = line.len.min(self.max_cols);
        let text = core::str::from_utf8(&line.bytes[..len]).unwrap_or("");
        let color = if line_index + 1 == self.line_count {
            rgb(&self.framebuffer, 104, 235, 174)
        } else {
            rgb(&self.framebuffer, 225, 234, 249)
        };
        if is_x_logo_line(text.as_bytes()) {
            let logo_color = rgb(&self.framebuffer, 89, 218, 255);
            let logo = core::str::from_utf8(&text.as_bytes()[..18]).unwrap_or("");
            draw_text(&self.framebuffer, text_x, y, logo, self.scale, logo_color);
            let rest = core::str::from_utf8(&text.as_bytes()[18..]).unwrap_or("");
            draw_text(
                &self.framebuffer,
                text_x + 18 * 6 * self.scale,
                y,
                rest,
                self.scale,
                color,
            );
        } else {
            draw_text(&self.framebuffer, text_x, y, text, self.scale, color);
        }
    }

    fn current_line_len(&self) -> usize {
        self.lines[self.line_count - 1].len
    }

    fn replace_current_input(&mut self, start: usize, input: &[u8]) {
        let line_index = self.line_count - 1;
        if start > self.max_cols || start > CONSOLE_MAX_COLS {
            return;
        }
        let available = self.max_cols.saturating_sub(start).min(CONSOLE_MAX_COLS - start);
        let length = input.len().min(available);
        self.lines[line_index].bytes[start..].fill(b' ');
        self.lines[line_index].bytes[start..start + length].copy_from_slice(&input[..length]);
        self.lines[line_index].len = start + length;
        self.render_current_line();
    }

    fn render_input_cursor(&self, column: usize) {
        // Draw a slim vertical caret in the character gap, not an underline
        // beneath the text. Keeping it in the inter-cell gap avoids covering
        // the glyph immediately before or after the insertion point.
        let visible_rows = self.visible_rows();
        let first_line = self.line_count.saturating_sub(visible_rows);
        let index = self.line_count - 1;
        let screen_row = index.saturating_sub(first_line);
        let (text_x, text_y) = self.text_origin();
        let cell_x = text_x.saturating_add(column.saturating_mul(6 * self.scale));
        let x = if column > 0 { cell_x.saturating_sub(self.scale) } else { cell_x };
        let y = text_y + screen_row * self.line_height;
        let cursor_width = self.scale.max(1);
        let cursor_height = (7 * self.scale).min(self.line_height);
        let width = self.framebuffer.width as usize;
        if x < width.saturating_sub(cursor_width) && cursor_height > 0 {
            fill_rect(
                &self.framebuffer,
                x,
                y,
                cursor_width,
                cursor_height,
                rgb(&self.framebuffer, 89, 218, 255),
            );
        }
    }

    fn render_current_line(&self) {
        let first_line = self.line_count.saturating_sub(self.visible_rows());
        self.render_line_at(self.line_count - 1, first_line);
    }
}

fn is_x_logo_line(bytes: &[u8]) -> bool {
    if bytes.len() < 18 {
        return false;
    }
    let prefix = &bytes[..18];
    prefix.iter().all(|byte| *byte == b' ' || *byte == b'X')
        && prefix.iter().filter(|byte| **byte == b'X').count() >= 4
}

#[derive(Clone, Copy)]
enum KeyboardKey {
    Character(u8),
    Enter,
    Backspace,
    HistoryUp,
    HistoryDown,
    CursorLeft,
    CursorRight,
    CursorHome,
    CursorEnd,
    Delete,
    ClearLine,
    Cancel,
    Escape,
    Tab,
}

const COMMAND_HISTORY_CAPACITY: usize = 16;

#[derive(Clone, Copy)]
struct HistoryEntry {
    bytes: [u8; CONSOLE_INPUT_CAPACITY],
    len: usize,
}

impl HistoryEntry {
    const EMPTY: Self = Self { bytes: [0; CONSOLE_INPUT_CAPACITY], len: 0 };
}

struct CommandHistory {
    entries: [HistoryEntry; COMMAND_HISTORY_CAPACITY],
    next: usize,
    count: usize,
}

impl CommandHistory {
    const fn new() -> Self {
        Self { entries: [HistoryEntry::EMPTY; COMMAND_HISTORY_CAPACITY], next: 0, count: 0 }
    }

    fn push(&mut self, command: &[u8]) {
        if command.is_empty() || command.iter().all(|byte| byte.is_ascii_whitespace()) { return; }
        if self.count > 0 {
            let previous = (self.next + COMMAND_HISTORY_CAPACITY - 1) % COMMAND_HISTORY_CAPACITY;
            let entry = &self.entries[previous];
            if entry.len == command.len() && entry.bytes[..entry.len].iter().copied().eq(command.iter().copied()) {
                return;
            }
        }
        let length = command.len().min(CONSOLE_INPUT_CAPACITY);
        let entry = &mut self.entries[self.next];
        entry.bytes.fill(0);
        entry.bytes[..length].copy_from_slice(&command[..length]);
        entry.len = length;
        self.next = (self.next + 1) % COMMAND_HISTORY_CAPACITY;
        self.count = (self.count + 1).min(COMMAND_HISTORY_CAPACITY);
    }

    fn copy_back(&self, offset: usize, output: &mut [u8; CONSOLE_INPUT_CAPACITY]) -> Option<usize> {
        if offset >= self.count { return None; }
        let index = (self.next + COMMAND_HISTORY_CAPACITY - 1 - offset) % COMMAND_HISTORY_CAPACITY;
        let entry = &self.entries[index];
        output[..entry.len].copy_from_slice(&entry.bytes[..entry.len]);
        Some(entry.len)
    }
}

fn framebuffer_is_supported(fb: &Framebuffer) -> bool {
    !fb.address.is_null()
        && fb.width >= 320
        && fb.height >= 240
        && fb.bpp == 32
        && fb.memory_model == 1 // LIMINE_FRAMEBUFFER_RGB
        && fb.pitch >= fb.width.saturating_mul(4)
}

fn run_console_window(
    framebuffer: &Framebuffer,
    desktop_framebuffer: &Framebuffer,
    memory_summary: Option<(MemoryStats, bool)>,
    mouse_ready: bool,
    mouse_x: &mut i32,
    mouse_y: &mut i32,
    mouse_buttons: &mut u8,
    cursor_background: &mut crate::desktop::CursorBackground,
) {
    if !framebuffer_is_supported(framebuffer) {
        serial_write("ERROR: Unsupported Terminal window framebuffer format or dimensions.\r\n");
        return;
    }

    let mut console = Console::new(*framebuffer, true);
    console.clear();
    console.write_line("XAVIEROS INTERACTIVE SHELL V0.2.7");
    console.write_line("RUST NO_STD KERNEL | LIMINE | X86_64");
    console.write_line("INITRAMFS: XVRFS V1 | WRITABLE DISK: /DISK");
    console.write_line("TYPE HELP TO SEE AVAILABLE COMMANDS.");
    console.write_line("SHELL: ARROWS EDIT LINE | UP/DOWN HISTORY | TAB COMPLETION");
    console.write_line("ACCOUNT SYSTEM: USERADD / LOGIN / LOGOUT / WHOAMI");
    console.write_line("FIRST SETUP: USERADD <name>, THEN LOGIN <name>.");
    console.write_line("");
    match memory_summary {
        Some((stats, pmm_ready)) => {
            console.write("USABLE RAM: ");
            console.write_decimal(stats.total_usable_bytes / (1024 * 1024));
            console.write_line(" MIB");
            console.write_line(if pmm_ready { "PMM STATUS: READY" } else { "PMM STATUS: TEST FAILED" });
        }
        None => console.write_line("MEMORY MANAGER: UNAVAILABLE"),
    }
    interrupts::enable_interrupts();
    console.write_line("");
    // Network configuration was applied once during kernel startup. Do not blindly
    // request DHCP again here: a saved STATIC mode must survive entering the shell.
    let network_settings = config::current();
    if network_settings.use_dhcp {
        console.write_line("NETWORK MODE: DHCP (STARTUP RESULT ABOVE; STATIC PROFILE IS THE FALLBACK).");
    } else {
        console.write_line("NETWORK MODE: STATIC QEMU PROFILE.");
    }
    if let Some(info) = net::info() {
        console.write("CURRENT IPV4: ");
        write_ipv4(&mut console, info.local_ip);
        console.write_line("");
    } else {
        console.write_line("NETWORK DEVICE UNAVAILABLE; USE NET FOR DETAILS.");
    }
    console.write_line("");
    write_shell_prompt(&mut console);
    crate::desktop::restore_cursor_background(desktop_framebuffer, cursor_background);
    console.render();
    if mouse_ready {
        crate::desktop::draw_mouse_cursor_saved(desktop_framebuffer, *mouse_x, *mouse_y, cursor_background);
    }
    crate::graphics::present();

    serial_write("Windowed Terminal ready. Press ESC to return to desktop; type HELP for commands.\r\n");

    let mut history = CommandHistory::new();
    loop {
        let mut input = [0u8; CONSOLE_INPUT_CAPACITY];
        let mut input_len = 0usize;
        let prompt_start = console.current_line_len();
        let prompt_len = users::current_name_len() + "@XAVIEROS> ".len();
        let input_limit = console.input_limit(prompt_len);
        if mouse_ready {
            crate::desktop::restore_cursor_background(desktop_framebuffer, cursor_background);
        }
        console.render_input_cursor(prompt_start);
        if mouse_ready {
            crate::desktop::draw_mouse_cursor_saved(desktop_framebuffer, *mouse_x, *mouse_y, cursor_background);
        }
        crate::graphics::present();
        let mut history_offset: Option<usize> = None;
        let mut saved_input = [0u8; CONSOLE_INPUT_CAPACITY];
        let mut saved_input_len = 0usize;
        let mut saved_cursor = 0usize;
        let mut cursor = 0usize;

        loop {
            // IRQ12 is intentionally masked in polling mode, so keep draining AUX packets here.
            // Avoid restoring/redrawing the cursor on idle timer ticks; only do it when
            // mouse or keyboard activity can alter the pixels beneath the pointer.
            let mouse_packet = interrupts::poll_mouse_packet();
            let mouse_event = mouse_packet.is_some();
            let key = keyboard_poll_key();
            let keyboard_event = key.is_some();
            if mouse_event || keyboard_event {
                crate::desktop::restore_cursor_background(desktop_framebuffer, cursor_background);
            }
            if let Some(packet) = mouse_packet {
                *mouse_x = (*mouse_x + packet.dx as i32).clamp(1, desktop_framebuffer.width.saturating_sub(2) as i32);
                *mouse_y = (*mouse_y - packet.dy as i32).clamp(1, desktop_framebuffer.height.saturating_sub(2) as i32);
                let left_now = packet.buttons & 0x01 != 0;
                let left_before = *mouse_buttons & 0x01 != 0;
                *mouse_buttons = packet.buttons;
                if left_now && !left_before && crate::desktop::close_button_hit(desktop_framebuffer, *mouse_x, *mouse_y) {
                    serial_write("Terminal window closed by pointer.\r\n");
                    return;
                }
            }
            match key {
                Some(KeyboardKey::Character(byte)) => {
                    if input_len < input_limit && is_console_character(byte) {
                        input.copy_within(cursor..input_len, cursor + 1);
                        input[cursor] = byte;
                        input_len += 1;
                        cursor += 1;
                        if input_len < input.len() { input[input_len] = 0; }
                        redraw_input(&mut console, prompt_start, &input, input_len, cursor);
                        history_offset = None;
                    }
                }
                Some(KeyboardKey::Backspace) => {
                    if cursor > 0 {
                        input.copy_within(cursor..input_len, cursor - 1);
                        input_len -= 1;
                        cursor -= 1;
                        if input_len < input.len() { input[input_len] = 0; }
                        redraw_input(&mut console, prompt_start, &input, input_len, cursor);
                        history_offset = None;
                    }
                }
                Some(KeyboardKey::Delete) => {
                    if cursor < input_len {
                        input.copy_within(cursor + 1..input_len, cursor);
                        input_len -= 1;
                        if input_len < input.len() { input[input_len] = 0; }
                        redraw_input(&mut console, prompt_start, &input, input_len, cursor);
                        history_offset = None;
                    }
                }
                Some(KeyboardKey::CursorLeft) => {
                    cursor = cursor.saturating_sub(1);
                    redraw_input(&mut console, prompt_start, &input, input_len, cursor);
                }
                Some(KeyboardKey::CursorRight) => {
                    cursor = (cursor + 1).min(input_len);
                    redraw_input(&mut console, prompt_start, &input, input_len, cursor);
                }
                Some(KeyboardKey::CursorHome) => {
                    cursor = 0;
                    redraw_input(&mut console, prompt_start, &input, input_len, cursor);
                }
                Some(KeyboardKey::CursorEnd) => {
                    cursor = input_len;
                    redraw_input(&mut console, prompt_start, &input, input_len, cursor);
                }
                Some(KeyboardKey::ClearLine) => {
                    input.fill(0);
                    input_len = 0;
                    cursor = 0;
                    history_offset = None;
                    redraw_input(&mut console, prompt_start, &input, input_len, cursor);
                }
                Some(KeyboardKey::Cancel) => {
                    input.fill(0);
                    input_len = 0;
                    cursor = 0;
                    console.replace_current_input(prompt_start, &[]);
                    console.write("^C");
                    console.newline();
                    console.render_completed_line();
                    write_shell_prompt(&mut console);
                    console.render_pending();
                    if mouse_ready {
                        crate::desktop::draw_mouse_cursor_saved(desktop_framebuffer, *mouse_x, *mouse_y, cursor_background);
                    }
                    break;
                }
                Some(KeyboardKey::HistoryUp) => {
                    if history.count > 0 {
                        let offset = match history_offset {
                            None => {
                                saved_input.fill(0);
                                saved_input[..input_len].copy_from_slice(&input[..input_len]);
                                saved_input_len = input_len;
                                saved_cursor = cursor;
                                Some(0)
                            }
                            Some(current) if current + 1 < history.count => Some(current + 1),
                            Some(current) => Some(current),
                        };
                        if let Some(offset) = offset {
                            history_offset = Some(offset);
                            if let Some(length) = history.copy_back(offset, &mut input) {
                                input_len = length.min(input_limit);
                                cursor = input_len;
                                redraw_input(&mut console, prompt_start, &input, input_len, cursor);
                            }
                        }
                    }
                }
                Some(KeyboardKey::HistoryDown) => {
                    if let Some(current) = history_offset {
                        if current == 0 {
                            history_offset = None;
                            input.fill(0);
                            input[..saved_input_len].copy_from_slice(&saved_input[..saved_input_len]);
                            input_len = saved_input_len.min(input_limit);
                            cursor = saved_cursor.min(input_len);
                        } else {
                            history_offset = Some(current - 1);
                            if let Some(length) = history.copy_back(current - 1, &mut input) {
                                input_len = length.min(input_limit);
                                cursor = input_len;
                            }
                        }
                        redraw_input(&mut console, prompt_start, &input, input_len, cursor);
                    }
                }
                Some(KeyboardKey::Escape) => {
                    serial_write("Returning to desktop from Terminal window.\r\n");
                    return;
                }
                Some(KeyboardKey::Tab) => {
                    // Completion currently operates on the token at the end of the line.
                    if cursor == input_len {
                        if let Some(new_len) = complete_input(&mut console, &mut input, input_len, input_limit) {
                            input_len = new_len;
                            cursor = new_len;
                            redraw_input(&mut console, prompt_start, &input, input_len, cursor);
                            history_offset = None;
                        }
                    }
                }
                Some(KeyboardKey::Enter) => {
                    console.newline();
                    console.render_completed_line();
                    history.push(&input[..input_len]);
                    let command_line = core::str::from_utf8(&input[..input_len]).unwrap_or("");
                    if command_line.trim().eq_ignore_ascii_case("DESKTOP") {
                        serial_write("Returning to XavierOS Desktop Preview.\r\n");
                        return;
                    }
                    process_command(&mut console, command_line, memory_summary);
                    write_shell_prompt(&mut console);
                    console.render_pending();
                    if mouse_ready {
                        crate::desktop::draw_mouse_cursor_saved(desktop_framebuffer, *mouse_x, *mouse_y, cursor_background);
                    }
                    break;
                }
                None => interrupts::wait_for_interrupt(),
            }
            if mouse_ready && (mouse_event || keyboard_event) {
                crate::desktop::draw_mouse_cursor_saved(desktop_framebuffer, *mouse_x, *mouse_y, cursor_background);
            }
            if mouse_event || keyboard_event { crate::graphics::present(); }
        }
    }
}

fn redraw_input(
    console: &mut Console,
    prompt_start: usize,
    input: &[u8; CONSOLE_INPUT_CAPACITY],
    input_len: usize,
    cursor: usize,
) {
    console.replace_current_input(prompt_start, &input[..input_len]);
    console.render_input_cursor(prompt_start.saturating_add(cursor.min(input_len)));
}

fn is_console_character(byte: u8) -> bool {
    byte.is_ascii_alphanumeric()
        || matches!(
            byte,
            b' ' | b'-' | b'_' | b'.' | b'/' | b':' | b'?' | b'!' | b'=' | b'<' | b'>'
                | b',' | b'(' | b')' | b'+' | b'*' | b'[' | b']' | b'%' | b'^' | b'&'
                | b'@' | b'#' | b'$' | b'{' | b'}' | b'|' | b'\\' | b'\'' | b'"'
        )
}

fn keyboard_poll_key() -> Option<KeyboardKey> {
    const LEFT_SHIFT: u8 = 0x01;
    const RIGHT_SHIFT: u8 = 0x02;
    const LEFT_CONTROL: u8 = 0x01;
    const RIGHT_CONTROL: u8 = 0x02;

    let scancode = interrupts::keyboard_pop_scancode()?;
    if scancode == 0xE0 {
        EXTENDED_SCANCODE.store(1, Ordering::Relaxed);
        return None;
    }
    if scancode == 0xE1 {
        EXTENDED_SCANCODE.store(0, Ordering::Relaxed);
        return None;
    }
    let extended = EXTENDED_SCANCODE.swap(0, Ordering::Relaxed) != 0;
    let released = scancode & 0x80 != 0;
    let code = scancode & 0x7F;

    if code == 0x1D {
        let bit = if extended { RIGHT_CONTROL } else { LEFT_CONTROL };
        if released {
            CONTROL_STATE.fetch_and(!bit, Ordering::Relaxed);
        } else {
            CONTROL_STATE.fetch_or(bit, Ordering::Relaxed);
        }
        return None;
    }
    if !extended && (code == 0x2A || code == 0x36) {
        let bit = if code == 0x2A { LEFT_SHIFT } else { RIGHT_SHIFT };
        if released {
            SHIFT_STATE.fetch_and(!bit, Ordering::Relaxed);
        } else {
            SHIFT_STATE.fetch_or(bit, Ordering::Relaxed);
        }
        return None;
    }
    if released { return None; }

    if extended {
        return match code {
            0x48 => Some(KeyboardKey::HistoryUp),
            0x50 => Some(KeyboardKey::HistoryDown),
            0x4B => Some(KeyboardKey::CursorLeft),
            0x4D => Some(KeyboardKey::CursorRight),
            0x47 => Some(KeyboardKey::CursorHome),
            0x4F => Some(KeyboardKey::CursorEnd),
            0x53 => Some(KeyboardKey::Delete),
            _ => None,
        };
    }
    if CONTROL_STATE.load(Ordering::Relaxed) != 0 {
        return match code {
            0x2E => Some(KeyboardKey::Cancel), // Ctrl+C
            0x16 => Some(KeyboardKey::ClearLine), // Ctrl+U
            _ => None,
        };
    }
    let shifted = SHIFT_STATE.load(Ordering::Relaxed) != 0;

    match code {
        0x01 => Some(KeyboardKey::Escape),
        0x1C => Some(KeyboardKey::Enter),
        0x0E => Some(KeyboardKey::Backspace),
        0x0F => Some(KeyboardKey::Tab),
        0x02 => Some(KeyboardKey::Character(if shifted { b'!' } else { b'1' })),
        0x03 => Some(KeyboardKey::Character(if shifted { b'@' } else { b'2' })),
        0x04 => Some(KeyboardKey::Character(if shifted { b'#' } else { b'3' })),
        0x05 => Some(KeyboardKey::Character(if shifted { b'$' } else { b'4' })),
        0x06 => Some(KeyboardKey::Character(if shifted { b'%' } else { b'5' })),
        0x07 => Some(KeyboardKey::Character(if shifted { b'^' } else { b'6' })),
        0x08 => Some(KeyboardKey::Character(if shifted { b'&' } else { b'7' })),
        0x09 => Some(KeyboardKey::Character(if shifted { b'*' } else { b'8' })),
        0x0A => Some(KeyboardKey::Character(if shifted { b'(' } else { b'9' })),
        0x0B => Some(KeyboardKey::Character(if shifted { b')' } else { b'0' })),
        0x0C => Some(KeyboardKey::Character(if shifted { b'_' } else { b'-' })),
        0x0D => Some(KeyboardKey::Character(if shifted { b'+' } else { b'=' })),
        0x10 => Some(KeyboardKey::Character(if shifted { b'Q' } else { b'q' })),
        0x11 => Some(KeyboardKey::Character(if shifted { b'W' } else { b'w' })),
        0x12 => Some(KeyboardKey::Character(if shifted { b'E' } else { b'e' })),
        0x13 => Some(KeyboardKey::Character(if shifted { b'R' } else { b'r' })),
        0x14 => Some(KeyboardKey::Character(if shifted { b'T' } else { b't' })),
        0x15 => Some(KeyboardKey::Character(if shifted { b'Y' } else { b'y' })),
        0x16 => Some(KeyboardKey::Character(if shifted { b'U' } else { b'u' })),
        0x17 => Some(KeyboardKey::Character(if shifted { b'I' } else { b'i' })),
        0x18 => Some(KeyboardKey::Character(if shifted { b'O' } else { b'o' })),
        0x19 => Some(KeyboardKey::Character(if shifted { b'P' } else { b'p' })),
        0x1A => Some(KeyboardKey::Character(if shifted { b'{' } else { b'[' })),
        0x1B => Some(KeyboardKey::Character(if shifted { b'}' } else { b']' })),
        0x1E => Some(KeyboardKey::Character(if shifted { b'A' } else { b'a' })),
        0x1F => Some(KeyboardKey::Character(if shifted { b'S' } else { b's' })),
        0x20 => Some(KeyboardKey::Character(if shifted { b'D' } else { b'd' })),
        0x21 => Some(KeyboardKey::Character(if shifted { b'F' } else { b'f' })),
        0x22 => Some(KeyboardKey::Character(if shifted { b'G' } else { b'g' })),
        0x23 => Some(KeyboardKey::Character(if shifted { b'H' } else { b'h' })),
        0x24 => Some(KeyboardKey::Character(if shifted { b'J' } else { b'j' })),
        0x25 => Some(KeyboardKey::Character(if shifted { b'K' } else { b'k' })),
        0x26 => Some(KeyboardKey::Character(if shifted { b'L' } else { b'l' })),
        0x27 => Some(KeyboardKey::Character(if shifted { b':' } else { b';' })),
        0x28 => Some(KeyboardKey::Character(if shifted { b'"' } else { b'\'' })),
        0x2B => Some(KeyboardKey::Character(if shifted { b'|' } else { b'\\' })),
        0x2C => Some(KeyboardKey::Character(if shifted { b'Z' } else { b'z' })),
        0x2D => Some(KeyboardKey::Character(if shifted { b'X' } else { b'x' })),
        0x2E => Some(KeyboardKey::Character(if shifted { b'C' } else { b'c' })),
        0x2F => Some(KeyboardKey::Character(if shifted { b'V' } else { b'v' })),
        0x30 => Some(KeyboardKey::Character(if shifted { b'B' } else { b'b' })),
        0x31 => Some(KeyboardKey::Character(if shifted { b'N' } else { b'n' })),
        0x32 => Some(KeyboardKey::Character(if shifted { b'M' } else { b'm' })),
        0x33 => Some(KeyboardKey::Character(if shifted { b'<' } else { b',' })),
        0x34 => Some(KeyboardKey::Character(if shifted { b'>' } else { b'.' })),
        0x35 => Some(KeyboardKey::Character(if shifted { b'?' } else { b'/' })),
        0x39 => Some(KeyboardKey::Character(b' ')),
        _ => None,
    }
}

const COMMAND_COMPLETIONS: &[&str] = &[
    "ABOUT", "BANNER", "CALC", "CAT", "CLEAR", "CONFIG", "CPU", "DIAG", "DIR", "DISK", "ECHO", "FETCH",
    "FORMAT", "FSCK", "FSINFO", "FSTEST", "HALT", "HEALTH", "HEAP", "HELP", "HHDM", "HOME", "HTTPGET", "IDT",
    "INFO", "IRQ", "KERNEL", "KLOG", "PCI", "DEVICES", "DRIVERS", "GFXINFO", "GFXTEST", "LOGIN", "LOGOUT", "LS", "MEM", "MKDIR", "PASSWD", "PMM", "PWD",
    "REBOOT", "RM", "SELFTEST", "STAT", "SCHEDSTAT", "SYSINFO", "TASKS", "TASKRUN", "TASKTEST", "TIME", "VMSTAT", "VMTEST", "TOUCH", "DF", "UPTIME",
    "TRAP", "USERADD", "USERS", "VERSION", "WHOAMI", "WRITE", "NET", "PING", "REPORT", "SETTINGS", "DESKTOP",
    "DATE", "DATETIME", "DHCP", "NTP", "TIMEZONE", "NETSTAT", "NETCHECK", "NETINFO", "IRQSTAT", "APICINFO", "IOSTAT", "IOREAD", "IOPOLL",
];

fn prefix_matches(candidate: &str, prefix: &[u8]) -> bool {
    candidate.as_bytes().len() >= prefix.len()
        && candidate.as_bytes()[..prefix.len()].iter().zip(prefix.iter())
            .all(|(left, right)| left.eq_ignore_ascii_case(right))
}

fn complete_input(
    console: &mut Console,
    input: &mut [u8; CONSOLE_INPUT_CAPACITY],
    input_len: usize,
    input_limit: usize,
) -> Option<usize> {
    if input_len >= input_limit { return None; }
    let snapshot = *input;
    let current = &snapshot[..input_len];
    let first_space = current.iter().position(|byte| byte.is_ascii_whitespace());
    if first_space.is_none() {
        let mut count = 0usize;
        let mut first_match = "";
        let mut common_len = 0usize;
        for &command in COMMAND_COMPLETIONS {
            if !prefix_matches(command, current) { continue; }
            if count == 0 {
                first_match = command;
                common_len = command.len();
            } else {
                common_len = common_len.min(command.as_bytes().iter().zip(first_match.as_bytes())
                    .take_while(|(a, b)| a.eq_ignore_ascii_case(b)).count());
            }
            count += 1;
        }
        if count == 0 { return None; }
        let chosen = if count == 1 { first_match.len() } else { common_len };
        if chosen <= input_len { return None; }
        let mut replacement = [0u8; CONSOLE_INPUT_CAPACITY];
        replacement[..chosen].copy_from_slice(&first_match.as_bytes()[..chosen]);
        let mut new_len = chosen;
        if count == 1 && new_len < input_limit {
            replacement[new_len] = b' ';
            new_len += 1;
        }
        let prompt_start = console.current_line_len().saturating_sub(input_len);
        input[..new_len].copy_from_slice(&replacement[..new_len]);
        input[new_len..].fill(0);
        console.replace_current_input(prompt_start, &input[..new_len]);
        return Some(new_len);
    }

    let command_end = first_space.unwrap_or(0);
    let command = core::str::from_utf8(&current[..command_end]).unwrap_or("");
    let path_command = ["LS", "DIR", "CAT", "STAT", "MKDIR", "WRITE", "TOUCH", "RM"]
        .iter().any(|known| command.eq_ignore_ascii_case(*known));
    if !path_command { return None; }
    // WRITE takes both a path and file contents; stop path completion once the content token starts.
    if command.eq_ignore_ascii_case("WRITE")
        && current.iter().filter(|byte| byte.is_ascii_whitespace()).count() > 1
    {
        return None;
    }
    let token_start = current.iter().rposition(|byte| byte.is_ascii_whitespace()).map(|i| i + 1).unwrap_or(0);
    let token = core::str::from_utf8(&current[token_start..]).unwrap_or("");

    let (directory, parent_prefix, leaf_prefix) = if token.is_empty() {
        ("/", "", "")
    } else if token.ends_with('/') {
        let parent = token.trim_end_matches('/');
        (if parent.is_empty() { "/" } else { parent }, token, "")
    } else if let Some(slash) = token.rfind('/') {
        let parent = &token[..slash];
        (if parent.is_empty() { "/" } else { parent }, &token[..slash + 1], &token[slash + 1..])
    } else {
        ("/", "", token)
    };
    if !users::may_access_path(directory) { return None; }

    let mut first_name = [0u8; 64];
    let mut first_name_len = 0usize;
    let mut first_is_dir = false;
    let mut count = 0usize;
    let mut common_len = 0usize;
    let result = vfs::list_directory(directory, |name, is_dir| {
        if !prefix_matches(name, leaf_prefix.as_bytes()) { return; }
        let name_bytes = name.as_bytes();
        if name_bytes.len() > first_name.len() { return; }
        let candidate_len = parent_prefix.len().saturating_add(name_bytes.len());
        if candidate_len > CONSOLE_INPUT_CAPACITY { return; }
        let mut candidate_path = [0u8; CONSOLE_INPUT_CAPACITY];
        candidate_path[..parent_prefix.len()].copy_from_slice(parent_prefix.as_bytes());
        candidate_path[parent_prefix.len()..candidate_len].copy_from_slice(name_bytes);
        let candidate_str = core::str::from_utf8(&candidate_path[..candidate_len]).unwrap_or("");
        if !users::may_access_path(candidate_str) { return; }
        if count == 0 {
            first_name[..name_bytes.len()].copy_from_slice(name_bytes);
            first_name_len = name_bytes.len();
            first_is_dir = is_dir;
            common_len = name_bytes.len();
        } else {
            common_len = common_len.min(name_bytes.iter().zip(first_name[..first_name_len].iter())
                .take_while(|(a, b)| a.eq_ignore_ascii_case(b)).count());
        }
        count += 1;
    });
    if result.is_err() || count == 0 { return None; }

    let unique = count == 1;
    let leaf_len = if unique { first_name_len } else { common_len };
    if leaf_len <= leaf_prefix.len() { return None; }
    let mut new_len = token_start.checked_add(parent_prefix.len())?.checked_add(leaf_len)?;
    // Reject an overlong completion before slicing into the fixed-size line buffer.
    if new_len > input_limit || new_len > CONSOLE_INPUT_CAPACITY { return None; }
    let mut replacement = [0u8; CONSOLE_INPUT_CAPACITY];
    replacement[..token_start].copy_from_slice(&current[..token_start]);
    let mut write_at = token_start;
    replacement[write_at..write_at + parent_prefix.len()].copy_from_slice(parent_prefix.as_bytes());
    write_at += parent_prefix.len();
    replacement[write_at..write_at + leaf_len].copy_from_slice(&first_name[..leaf_len]);
    write_at += leaf_len;
    if unique {
        let suffix = if first_is_dir { b'/' } else { b' ' };
        if write_at < input_limit { replacement[write_at] = suffix; new_len += 1; }
    }
    let prompt_start = console.current_line_len().saturating_sub(input_len);
    input[..new_len].copy_from_slice(&replacement[..new_len]);
    input[new_len..].fill(0);
    console.replace_current_input(prompt_start, &input[..new_len]);
    Some(new_len)
}

fn write_shell_prompt(console: &mut Console) {
    let mut name_buffer = [0u8; 16];
    console.write(users::current_name(&mut name_buffer));
    console.write("@XAVIEROS> ");
}

fn read_hidden_input(console: &mut Console, prompt: &str, output: &mut [u8]) -> Option<usize> {
    console.write(prompt);
    let masked_input_start = console.current_line_len();
    console.render();
    let mut length = 0usize;
    loop {
        // Password prompts also run outside the desktop event loop, so they
        // must drain the polled PS/2 mouse stream to keep keyboard input flowing.
        let _ = interrupts::poll_mouse_packet();
        match keyboard_poll_key() {
            Some(KeyboardKey::Character(byte)) if (0x20..=0x7E).contains(&byte) => {
                if length < output.len() {
                    output[length] = byte;
                    length += 1;
                    console.put_byte(b'*');
                    serial_write_byte(b'*');
                    console.render_current_line();
                }
            }
            Some(KeyboardKey::Backspace) if length > 0 => {
                length -= 1;
                output[length] = 0;
                console.backspace();
                serial_write("\x08 \x08");
                console.render_current_line();
            }
            Some(KeyboardKey::Enter) => {
                console.newline();
                console.render();
                return Some(length);
            }
            Some(KeyboardKey::Cancel) => {
                output.fill(0);
                console.replace_current_input(masked_input_start, &[]);
                console.write("^C");
                console.newline();
                console.render();
                return None;
            }
            None => interrupts::wait_for_interrupt(),
            _ => {}
        }
    }
}

fn command_user_add(console: &mut Console, username: &str) {
    if !users::is_initialized() {
        console.write_line("USER DATABASE IS UNAVAILABLE. CHECK THE DISK OR USE FORMAT DISK TO RECOVER.");
        return;
    }
    if !users::can_manage_accounts() {
        console.write_line("USERADD REQUIRES FIRST-RUN LIVE SETUP OR ADMINISTRATOR ACCESS.");
        return;
    }
    if username.is_empty() {
        console.write_line("USAGE: USERADD <LOWERCASE_NAME>");
        return;
    }
    if let Err(error) = users::validate_new_username(username) {
        console.write("USERADD ERROR: "); console.write_line(error);
        return;
    }
    let mut first = [0u8; 64];
    let mut second = [0u8; 64];
    let first_len = match read_hidden_input(console, "NEW PASSWORD (8-63 CHARS): ", &mut first) {
        Some(length) => length,
        None => { first.fill(0); second.fill(0); return; }
    };
    let second_len = match read_hidden_input(console, "CONFIRM PASSWORD: ", &mut second) {
        Some(length) => length,
        None => { first.fill(0); second.fill(0); return; }
    };
    if first_len != second_len || first[..first_len] != second[..second_len] {
        first.fill(0); second.fill(0);
        console.write_line("PASSWORDS DO NOT MATCH.");
        return;
    }
    let result = users::create(username, &first[..first_len]);
    first.fill(0); second.fill(0);
    match result {
        Ok(()) => {
            console.write("USER CREATED: "); console.write_line(username);
            console.write_line("HOME DIRECTORY CREATED UNDER /DISK/HOME.");
            console.write_line("USE LOGIN <NAME> TO SIGN IN.");
        }
        Err(error) => { console.write("USERADD ERROR: "); console.write_line(error); }
    }
}

fn command_login(console: &mut Console, username: &str) {
    let remaining = users::login_lockout_remaining_ticks();
    if remaining > 0 {
        console.write("LOGIN RATE-LIMITED. WAIT APPROXIMATELY ");
        console.write_decimal((remaining + 99) / 100);
        console.write_line(" SECOND(S).");
        return;
    }
    if username.is_empty() {
        console.write_line("USAGE: LOGIN <NAME>");
        return;
    }
    let mut password = [0u8; 64];
    let length = match read_hidden_input(console, "PASSWORD: ", &mut password) {
        Some(length) => length,
        None => { password.fill(0); return; }
    };
    let result = users::authenticate(username, &password[..length]);
    password.fill(0);
    match result {
        Ok(()) => {
            let mut name_buffer = [0u8; 16];
            console.write("LOGIN SUCCESSFUL. WELCOME, "); console.write_line(users::current_name(&mut name_buffer));
            if users::is_admin() {
                console.write_line("ROLE: ADMINISTRATOR. USER MANAGEMENT AND DISK ACCESS ENABLED.");
            } else {
                console.write_line("ROLE: USER. DISK ACCESS IS LIMITED TO YOUR HOME DIRECTORY.");
            }
            console.write_line("NOTE: THIS DOES NOT ISOLATE KERNEL PRIVILEGES.");
        }
        Err(error) => {
            console.write("LOGIN FAILED: "); console.write_line(error);
            let remaining = users::login_lockout_remaining_ticks();
            if remaining > 0 {
                console.write("RATE LIMIT ACTIVE FOR APPROXIMATELY ");
                console.write_decimal((remaining + 99) / 100);
                console.write_line(" SECOND(S).");
            }
        }
    }
}

fn command_change_password(console: &mut Console) {
    if users::is_live() {
        console.write_line("LIVE SESSION HAS NO PASSWORD. USE USERADD TO CREATE AN ACCOUNT.");
        return;
    }
    let mut old_password = [0u8; 64];
    let mut new_password = [0u8; 64];
    let mut confirm = [0u8; 64];
    let old_len = match read_hidden_input(console, "CURRENT PASSWORD: ", &mut old_password) {
        Some(length) => length,
        None => { old_password.fill(0); new_password.fill(0); confirm.fill(0); return; }
    };
    let new_len = match read_hidden_input(console, "NEW PASSWORD (8-63 CHARS): ", &mut new_password) {
        Some(length) => length,
        None => { old_password.fill(0); new_password.fill(0); confirm.fill(0); return; }
    };
    let confirm_len = match read_hidden_input(console, "CONFIRM NEW PASSWORD: ", &mut confirm) {
        Some(length) => length,
        None => { old_password.fill(0); new_password.fill(0); confirm.fill(0); return; }
    };
    if new_len != confirm_len || new_password[..new_len] != confirm[..confirm_len] {
        old_password.fill(0); new_password.fill(0); confirm.fill(0);
        console.write_line("PASSWORDS DO NOT MATCH.");
        return;
    }
    let result = users::change_password(&old_password[..old_len], &new_password[..new_len]);
    old_password.fill(0); new_password.fill(0); confirm.fill(0);
    match result {
        Ok(()) => console.write_line("PASSWORD UPDATED."),
        Err(error) => { console.write("PASSWD ERROR: "); console.write_line(error); }
    }
}

fn process_command(
    console: &mut Console,
    command_line: &str,
    memory_summary: Option<(MemoryStats, bool)>,
) {
    let command_line = command_line.trim();
    if command_line.is_empty() {
        return;
    }
    serial_write("SHELL COMMAND: ");
    serial_write(command_line);
    serial_write("\r\n");

    let raw_command = command_line.split_whitespace().next().unwrap_or("");
    let mut command_bytes = [0u8; 24];
    if raw_command.len() > command_bytes.len() {
        console.write_line("COMMAND NAME TOO LONG.");
        return;
    }
    for (index, byte) in raw_command.bytes().enumerate() {
        command_bytes[index] = byte.to_ascii_uppercase();
    }
    let command = core::str::from_utf8(&command_bytes[..raw_command.len()]).unwrap_or("");
    let arguments = command_line.get(raw_command.len()..).unwrap_or("").trim();

    match command {
        "HELP" | "?" => {
            console.write_line("XAVIEROS COMMANDS:");
            console.write_line("HELP / ?    - SHOW THIS LIST");
            console.write_line("UP / DOWN   - NAVIGATE COMMAND HISTORY (16 COMMANDS)");
            console.write_line("LEFT / RIGHT / HOME / END / DELETE - EDIT INPUT");
            console.write_line("CTRL+U       - CLEAR INPUT | CTRL+C - CANCEL INPUT");
            console.write_line("TAB         - COMPLETE COMMANDS AND VFS PATHS");
            console.write_line("ABOUT       - ABOUT XAVIEROS");
            console.write_line("DESKTOP     - RETURN TO DESKTOP PREVIEW");
            console.write_line("BANNER      - SHOW THE XAVIEROS LOGO");
            console.write_line("CALC A OP B - INTEGER CALCULATOR (+ - * /)");
            console.write_line("CLEAR       - CLEAR THE CONSOLE");
            console.write_line("CPU         - SHOW CPU DETAILS FROM CPUID");
            console.write_line("DIAG        - RUN A SYSTEM DIAGNOSTIC");
            console.write_line("ECHO TEXT   - PRINT TEXT");
            console.write_line("HHDM        - SHOW DIRECT-MAP INFORMATION");
            console.write_line("NET         - SHOW ACTIVE NETWORK BACKEND / IPV4 CONFIGURATION");
            console.write_line("NETSTAT     - SHOW NETWORK FRAME COUNTERS");
            console.write_line("NETCHECK    - CHECK LINK, GATEWAY ARP, AND DNS");
            console.write_line("CONFIG      - SHOW/SET/SAVE PERSISTENT OS SETTINGS");
            console.write_line("REPORT [SAVE PATH] - PRINT OR SAVE A DIAGNOSTIC REPORT");
            console.write_line("DHCP        - ACQUIRE / RENEW IPV4 CONFIGURATION");
            console.write_line("PING HOST [COUNT] - ICMP ECHO TEST (DEFAULT 4, MAX 8)");
            console.write_line("HTTPGET URL - FETCH PLAIN HTTP (BOUNDED REDIRECTS / CHUNKED)");
            console.write_line("FETCH URL PATH - DOWNLOAD A SMALL HTTP FILE TO /DISK");
            console.write_line("DATE        - SHOW CURRENT LOCAL DATE (RTC OR NTP)");
            console.write_line("TIME        - SHOW CURRENT LOCAL CLOCK TIME");
            console.write_line("DATETIME    - SHOW DATE, TIME, TIMEZONE AND SOURCE");
            console.write_line("TIMEZONE [UTC|+HH:MM|-HH:MM|+HHMM|-HHMM] - SET FIXED UTC OFFSET");
            console.write_line("NTP [SERVER] - SYNCHRONIZE WALL CLOCK (DEFAULT FROM CONFIG)");
            console.write_line("HEAP        - SHOW KERNEL HEAP STATISTICS");
            console.write_line("LS [PATH]   - LIST A VFS DIRECTORY (ALIAS: DIR)");
            console.write_line("CAT PATH    - PRINT A FILE FROM ANY MOUNT");
            console.write_line("STAT PATH   - SHOW FILE OR DIRECTORY METADATA");
            console.write_line("MKDIR PATH  - CREATE A DIRECTORY UNDER /DISK");
            console.write_line("WRITE PATH TEXT - WRITE TEXT UNDER /DISK");
            console.write_line("TOUCH PATH  - CREATE AN EMPTY FILE UNDER /DISK");
            console.write_line("RM PATH     - REMOVE A FILE / EMPTY DIRECTORY");
            console.write_line("USERADD NAME- CREATE A USER (FIRST USER / ADMIN ONLY)");
            console.write_line("USERS       - LIST USERS (ADMIN ONLY)");
            console.write_line("LOGIN NAME  - SIGN IN TO A LOCAL USER");
            console.write_line("LOGOUT      - RETURN TO THE LIVE SESSION");
            console.write_line("WHOAMI      - SHOW CURRENT SESSION IDENTITY");
            console.write_line("PASSWD      - CHANGE YOUR ACCOUNT PASSWORD");
            console.write_line("HOME        - SHOW THE CURRENT USER HOME");
            console.write_line("DISK        - SHOW WRITABLE DISK STATUS");
            console.write_line("DF          - SHOW DISK SPACE USAGE");
            console.write_line("FSCK        - CHECK DISK METADATA WITHOUT REPAIRING (ADMIN/LIVE)");
            console.write_line("HEALTH      - SHOW QUICK KERNEL SUBSYSTEM STATUS");
            console.write_line("UPTIME      - SHOW TIME SINCE KERNEL START");
            console.write_line("FORMAT DISK - ERASE AND FORMAT THE DATA DISK");
            console.write_line("TASKS       - LIST KERNEL THREADS AND STATES");
            console.write_line("TASKRUN     - RUN READY COOPERATIVE KERNEL THREADS");
            console.write_line("TASKTEST    - TEST SPAWN, YIELD, SLEEP AND STACK RECLAIM");
            console.write_line("SCHEDSTAT   - SHOW SCHEDULER AND LOCK STATISTICS");
            console.write_line("VMSTAT      - SHOW ACTIVE VIRTUAL MEMORY STATUS");
            console.write_line("VMTEST      - TEST ACTIVE PAGE TABLE WALKING");
            console.write_line("KLOG        - SHOW THE RECENT KERNEL EVENT LOG");
            console.write_line("KERNEL      - SHOW KERNEL SUBSYSTEM READINESS");
            console.write_line("PCI / DEVICES - LIST ENUMERATED PCI DEVICES");
            console.write_line("DRIVERS     - SHOW DEVICE DRIVER BINDINGS");
            console.write_line("GFXINFO     - SHOW BACKBUFFER / DIRTY-TILE RENDERER STATUS");
            console.write_line("GFXTEST     - VERIFY THE ACTIVE RENDERER STATE");
            console.write_line("PWD         - SHOW CURRENT DIRECTORY");
            console.write_line("FSINFO      - SHOW INITRAMFS STATISTICS");
            console.write_line("FSTEST      - TEST THE EMBEDDED INITRAMFS");
            console.write_line("IDT         - SHOW IDT / EXCEPTION / IRQ STATUS");
            console.write_line("IRQ         - SHOW ACTIVE INTERRUPT CONTROLLER MODE");
            console.write_line("IRQSTAT     - SHOW PIT / APIC INTERRUPT COUNTERS");
            console.write_line("APICINFO    - SHOW ACPI MADT / LOCAL APIC / IOAPIC STATUS");
            console.write_line("NETINFO     - SHOW ACTIVE NETWORK BACKEND AND LINK");
            console.write_line("NETSTAT     - SHOW ETHERNET / TCP / HTTP COUNTERS");
            console.write_line("IOSTAT      - SHOW DEFERRED BLOCK I/O QUEUE COUNTERS");
            console.write_line("IOREAD LBA  - QUEUE A READ-ONLY DEFERRED SECTOR REQUEST");
            console.write_line("IOPOLL ID   - CHECK / COLLECT A DEFERRED I/O REQUEST");
            console.write_line("DESKTOP APPS: M = NETWORK MONITOR | I = INTERRUPT MONITOR");
            console.write_line("UPTIME      - SHOW PIT TICKS AND KERNEL UPTIME");
            console.write_line("INFO        - SHOW KERNEL INFORMATION");
            console.write_line("MEM         - SHOW MEMORY USAGE");
            console.write_line("PMM         - SHOW PHYSICAL PAGE ALLOCATOR");
            console.write_line("SELFTEST    - TEST MEMORY, IRQ, HEAP, VFS, DISK, GFX, PCI AND TASKS");
            console.write_line("SYSINFO     - SHOW THE XAVIEROS SYSTEM SUMMARY");
            console.write_line("TRAP        - TRIGGER A TEST INVALID-OPCODE FAULT (HALTS)");
            console.write_line("VERSION     - SHOW THE OS VERSION");
            console.write_line("REBOOT      - RESTART THE VIRTUAL MACHINE");
            console.write_line("HALT        - STOP THE CPU");
        }
        "CLEAR" => console.clear(),
        "ABOUT" => {
            console.write_line("XAVIEROS IS AN EXPERIMENTAL X86_64 OS.");
            console.write_line("KERNEL: RUST NO_STD, BUILT FROM SCRATCH.");
            console.write_line("BOOT: LIMINE | TEST MACHINE: QEMU");
            console.write_line("PROJECT VERSION: 0.2.7");
            console.write_line("DESKTOP PREVIEW: DOCK, APP WINDOWS, AND TERMINAL.");
        }
        "BANNER" => show_banner(console),
        "CALC" => calculate(console, arguments),
        "CPU" => show_cpu(console),
        "DIAG" => run_diagnostics(console, memory_summary),
        "INFO" => {
            console.write_line("KERNEL: XAVIEROS");
            console.write_line("VERSION: 0.2.7");
            console.write_line("ARCHITECTURE: X86_64");
            console.write_line("BOOTLOADER: LIMINE");
            console.write_line("LANGUAGE: RUST NO_STD");
            console.write_line("INTERFACE: FRAMEBUFFER + PS/2 KEYBOARD IRQ");
        }
        "SYSINFO" => show_sysinfo(console, memory_summary),
        "MEM" => match memory_summary {
            Some((stats, pmm_ready)) => {
                console.write("MEMORY MAP ENTRIES: ");
                console.write_decimal(stats.entry_count as u64);
                console.write_line("");
                console.write("USABLE RAM: ");
                console.write_decimal(stats.total_usable_bytes / (1024 * 1024));
                console.write_line(" MIB");
                console.write("PMM MANAGED PAGES: ");
                console.write_decimal(stats.managed_pages as u64);
                console.write_line("");
                console.write("PMM FREE PAGES: ");
                console.write_decimal(memory::free_page_count() as u64);
                console.write_line("");
                console.write("PMM FREE MEMORY: ");
                console.write_decimal((memory::free_page_count() as u64 * 4096) / (1024 * 1024));
                console.write_line(" MIB");
                console.write("HHDM OFFSET: 0X");
                console.write_hex(stats.hhdm_offset);
                console.write_line("");
                console.write_line(if pmm_ready { "PMM SELF-TEST: PASS" } else { "PMM SELF-TEST: FAIL" });
            }
            None => console.write_line("MEMORY MANAGER IS NOT AVAILABLE."),
        },
        "PMM" => show_pmm(console, memory_summary),
        "HHDM" => show_hhdm(console, memory_summary),
        "NET" | "NETINFO" => show_network(console),
        "NETSTAT" => show_netstat(console),
        "IRQSTAT" => show_irq_stats(console),
        "APICINFO" => show_apic_info(console),
        "IOSTAT" => show_async_io_stats(console),
        "IOREAD" => command_async_read(console, arguments),
        "IOPOLL" => command_async_poll(console, arguments),
        "NETCHECK" => show_netcheck(console),
        "CONFIG" | "SETTINGS" => command_config(console, arguments),
        "REPORT" => command_report(console, arguments, memory_summary),
        "HTTPGET" => {
            if arguments.is_empty() || arguments.split_whitespace().count() != 1 {
                console.write_line("USAGE: HTTPGET http://example.com/");
                console.write_line("ONLY PLAIN HTTP IS SUPPORTED; HTTPS/TLS IS NOT IMPLEMENTED.");
            } else {
                let mut response = [0u8; 2048];
                console.write("HTTPGET: "); console.write_line(arguments);
                match net::http_get(arguments, &mut response) {
                    Ok(info) => {
                        console.write("HTTP STATUS: "); console.write_decimal(info.status_code as u64); console.write_line("");
                        console.write("RECEIVED: "); console.write_decimal(info.bytes_received as u64); console.write_line(" BYTES");
                        if info.truncated { console.write_line("WARNING: RESPONSE TRUNCATED TO THE FIXED BUFFER."); }
                        console.write_line("--- RESPONSE HEADERS ---");
                        if info.body_offset >= 4 { write_http_body(console, &response[..info.body_offset - 4]); }
                        console.write_line("--- RESPONSE BODY (NON-PRINTABLE BYTES ARE SHOWN AS '.') ---");
                        write_http_body(console, &response[info.body_offset..info.bytes_received]);
                    }
                    Err(error) => { console.write("HTTPGET FAILED: "); console.write_line(error); }
                }
            }
        },
        "FETCH" => {
            let mut parts = arguments.split_whitespace();
            let url = parts.next().unwrap_or("");
            let destination = parts.next().unwrap_or("");
            if url.is_empty() || destination.is_empty() || parts.next().is_some() {
                console.write_line("USAGE: FETCH http://example.com/file.txt /DISK/HOME/USER/file.txt");
                console.write_line("ONLY PLAIN HTTP IS SUPPORTED. MAXIMUM RESPONSE BUFFER IS 16 KIB.");
            } else if vfs::disk_path(destination).is_none() {
                console.write_line("FETCH DESTINATION MUST BE UNDER /DISK.");
            } else if !users::may_access_path(destination) {
                console.write_line("ACCESS DENIED: DESTINATION IS OUTSIDE YOUR HOME OR CONTAINS INVALID PATH COMPONENTS.");
            } else if vfs::exists(destination) {
                console.write_line("FETCH REFUSED: DESTINATION ALREADY EXISTS. REMOVE OR RENAME IT FIRST.");
            } else {
                let mut temporary_buffer = [0u8; 800];
                match fetch_temporary_path(destination, &mut temporary_buffer) {
                    Err(error) => { console.write("FETCH FAILED: "); console.write_line(error); }
                    Ok(temporary_path) if temporary_path.eq_ignore_ascii_case(destination) => {
                        console.write_line("FETCH FAILED: DESTINATION NAME IS RESERVED FOR TEMPORARY DOWNLOADS.");
                    }
                    Ok(temporary_path) if !users::may_access_path(temporary_path) => {
                        console.write_line("FETCH FAILED: TEMPORARY PATH IS OUTSIDE YOUR HOME.");
                    }
                    Ok(temporary_path) if vfs::exists(temporary_path) => {
                        console.write("FETCH BLOCKED: TEMPORARY FILE EXISTS: "); console.write_line(temporary_path);
                        console.write_line("INSPECT OR REMOVE THE LEFTOVER TEMP FILE BEFORE RETRYING.");
                    }
                    Ok(temporary_path) => {
                        console.write("FETCH: "); console.write(url); console.write(" -> "); console.write_line(destination);
                        console.write_line("DOWNLOAD IS BUFFERED; THE DESTINATION IS NOT CREATED UNTIL THE COMPLETE RESPONSE ARRIVES.");
                        let response = unsafe { &mut *core::ptr::addr_of_mut!(FETCH_RESPONSE_BUFFER) };
                        match net::http_get(url, response) {
                            Ok(info) if !(200..300).contains(&info.status_code) => {
                                console.write("FETCH FAILED: HTTP STATUS "); console.write_decimal(info.status_code as u64); console.write_line("");
                            }
                            Ok(info) if info.truncated => {
                                console.write_line("FETCH FAILED: RESPONSE EXCEEDED THE 16 KIB BUFFER; NO FILE WAS WRITTEN.");
                            }
                            Ok(info) => {
                                let body_end = info.bytes_received;
                                if info.body_offset <= body_end && body_end <= response.len() {
                                        if !users::may_access_path(destination) || !users::may_access_path(temporary_path) {
                                            console.write_line("ACCESS DENIED: PATH PERMISSIONS CHANGED; NO FILE WAS WRITTEN.");
                                        } else {
                                            let body = &response[info.body_offset..body_end];
                                            match vfs::write_file(temporary_path, body) {
                                                Err(error) => { console.write("FETCH FAILED WHILE WRITING TEMP FILE: "); console.write_line(error); }
                                                Ok(()) => match vfs::rename_file(temporary_path, destination) {
                                                    Ok(()) => {
                                                        console.write("FETCH COMPLETE: "); console.write_decimal(body.len() as u64); console.write_line(" BYTES SAVED.");
                                                    }
                                                    Err(error) => {
                                                        console.write("FETCH COMMIT FAILED: "); console.write_line(error);
                                                        console.write("COMPLETE TEMP FILE KEPT AT: "); console.write_line(temporary_path);
                                                    }
                                                }
                                            }
                                        }
                                    } else {
                                    console.write_line("FETCH FAILED: RESPONSE BOUNDS ARE INVALID; NO FILE WAS WRITTEN.");
                                }
                            }
                            Err(error) => { console.write("FETCH FAILED: "); console.write_line(error); }
                        }
                    }
                }
            }
        },
        "DHCP" => {
            console.write_line("DHCP: REQUESTING IPV4 CONFIGURATION...");
            match net::acquire_dhcp() {
                Ok(()) => {
                    console.write_line("DHCP: LEASE ACQUIRED.");
                    show_network(console);
                }
                Err(error) => {
                    console.write("DHCP FAILED: "); console.write_line(error);
                    console.write_line("PREVIOUS NETWORK CONFIGURATION WAS KEPT.");
                }
            }
        },
        "NTP" => {
            let settings = config::current();
            let server = if arguments.is_empty() { settings.ntp_server_str() } else { arguments };
            if server.split_whitespace().count() != 1 {
                console.write_line("USAGE: NTP [SERVER]");
            } else {
                console.write("NTP: SYNCHRONIZING WITH "); console.write_line(server);
                match clock::synchronize(server) {
                    Ok(_) => {
                        console.write_line("NTP: CLOCK SYNCHRONIZED TO UTC.");
                        show_datetime(console);
                    }
                    Err(error) => { console.write("NTP FAILED: "); console.write_line(error); }
                }
            }
        },
        "DATE" => show_clock_date(console),
        "TIME" => show_clock_time(console),
        "DATETIME" => show_datetime(console),
        "TIMEZONE" => {
            if arguments.is_empty() {
                show_timezone(console);
            } else if arguments.split_whitespace().count() != 1 {
                console.write_line("USAGE: TIMEZONE [UTC|+HH:MM|-HH:MM|+HHMM|-HHMM]");
            } else {
                match clock::set_timezone(arguments) {
                    Ok(_) => { let _ = config::set_timezone_minutes(clock::timezone_offset_minutes()); console.write("TIMEZONE SET: "); write_timezone(console); console.write_line(""); show_datetime(console); }
                    Err(error) => { console.write("TIMEZONE ERROR: "); console.write_line(error); }
                }
            }
        },
        "PING" => {
            let mut ping_args = arguments.split_whitespace();
            let target = ping_args.next().unwrap_or("");
            if target.is_empty() {
                console.write_line("USAGE: PING <IPV4 ADDRESS OR HOSTNAME> [COUNT 1-8]");
            } else {
                let count = match ping_args.next() {
                    None => 4usize,
                    Some(value) => match value.parse::<usize>() {
                        Ok(value) if (1..=8).contains(&value) => value,
                        _ => {
                            console.write_line("PING COUNT MUST BE BETWEEN 1 AND 8.");
                            return;
                        }
                    },
                };
                if ping_args.next().is_some() {
                    console.write_line("USAGE: PING <IPV4 ADDRESS OR HOSTNAME> [COUNT 1-8]");
                    return;
                }
                console.write("PING "); console.write(target);
                console.write(" WITH "); console.write_decimal(count as u64); console.write_line(" PROBE(S)");
                match net::resolve_target(target) {
                    Err(error) => { console.write("PING FAILED: "); console.write_line(error); }
                    Ok(address) => {
                        let mut received = 0usize;
                        for sequence in 1..=count {
                            match net::ping_address(address, sequence as u16) {
                                Ok(reply) => {
                                    received += 1;
                                    console.write("REPLY FROM "); write_ipv4(console, reply.address);
                                    console.write(": SEQ="); console.write_decimal(reply.sequence as u64);
                                    console.write(" TTL="); console.write_decimal(reply.ttl as u64);
                                    console.write(" TIME=");
                                    if let Some(microseconds) = reply.rtt_microseconds {
                                        console.write_decimal(microseconds / 1000);
                                        console.write(".");
                                        let fraction = microseconds % 1000;
                                        if fraction < 100 { console.write("0"); }
                                        if fraction < 10 { console.write("0"); }
                                        console.write_decimal(fraction);
                                        console.write_line(" MS");
                                    } else if reply.elapsed_ticks == 0 {
                                        console.write_line("<10 MS (PIT RESOLUTION)");
                                    } else {
                                        console.write("~");
                                        console.write_decimal(reply.elapsed_ticks.saturating_mul(10));
                                        console.write_line(" MS (PIT RESOLUTION)");
                                    }
                                }
                                Err(error) => {
                                    console.write("PROBE "); console.write_decimal(sequence as u64);
                                    console.write(": "); console.write_line(error);
                                }
                            }
                        }
                        let lost = count.saturating_sub(received);
                        let loss_percent = lost.saturating_mul(100) / count;
                        console.write("PING STATS: SENT="); console.write_decimal(count as u64);
                        console.write(" RECEIVED="); console.write_decimal(received as u64);
                        console.write(" LOST="); console.write_decimal(lost as u64);
                        console.write(" ("); console.write_decimal(loss_percent as u64); console.write_line("% LOSS)");
                    }
                }
            }
        }
        "HEAP" => show_heap(console),
        "LS" | "DIR" => {
            let mut home_buffer = [0u8; 48];
            let path = if arguments.is_empty() && !users::is_live() {
                users::home_path(&mut home_buffer).unwrap_or("/")
            } else if arguments.is_empty() { "/" } else { arguments };
            if !users::may_access_path(path) {
                console.write_line("ACCESS DENIED: DISK PATH IS OUTSIDE YOUR HOME.");
                return;
            }
            console.write("DIRECTORY: ");
            console.write_line(path);
            match vfs::list_directory(path, |name, is_dir| {
                console.write(if is_dir { "DIR  " } else { "FILE " });
                console.write_line(name);
            }) {
                Ok(0) => console.write_line("(EMPTY DIRECTORY)"),
                Ok(count) => {
                    console.write("ITEMS: ");
                    console.write_decimal(count as u64);
                    console.write_line("");
                }
                Err(error) => {
                    console.write("LS ERROR: ");
                    console.write_line(error);
                }
            }
        }
        "CAT" => {
            if arguments.is_empty() {
                console.write_line("USAGE: CAT PATH");
            } else if !users::may_access_path(arguments) {
                console.write_line("ACCESS DENIED: DISK PATH IS OUTSIDE YOUR HOME.");
            } else {
                let mut buffer = [0u8; 4096];
                match vfs::read_file(arguments, &mut buffer) {
                    Ok(length) => match core::str::from_utf8(&buffer[..length]) {
                        Ok(text) => {
                            console.write(text);
                            if !text.ends_with('\n') { console.write_line(""); }
                        }
                        Err(_) => {
                            console.write_line("CAT: FILE IS NOT UTF-8 TEXT.");
                            console.write("SIZE: ");
                            console.write_decimal(length as u64);
                            console.write_line(" BYTES");
                        }
                    },
                    Err(error) => {
                        console.write("CAT ERROR: ");
                        console.write_line(error);
                    }
                }
            }
        }
        "STAT" => {
            if arguments.is_empty() {
                console.write_line("USAGE: STAT PATH");
            } else if !users::may_access_path(arguments) {
                console.write_line("ACCESS DENIED: DISK PATH IS OUTSIDE YOUR HOME.");
            } else {
                match vfs::stat(arguments) {
                    Ok(entry) => {
                        console.write("PATH: ");
                        console.write_line(arguments);
                        console.write_line(if entry.is_dir { "TYPE: DIRECTORY" } else { "TYPE: FILE" });
                        console.write("SIZE: ");
                        console.write_decimal(entry.size as u64);
                        console.write_line(" BYTES");
                        console.write_line(if entry.on_disk { "SOURCE: WRITABLE DISK" } else { "SOURCE: EMBEDDED INITRAMFS" });
                    }
                    Err(error) => {
                        console.write("STAT ERROR: ");
                        console.write_line(error);
                    }
                }
            }
        }
        "MKDIR" => {
            if arguments.is_empty() { console.write_line("USAGE: MKDIR /DISK/PATH"); }
            else if !users::may_access_path(arguments) { console.write_line("ACCESS DENIED: DISK PATH IS OUTSIDE YOUR HOME."); }
            else { match vfs::mkdir(arguments) {
                Ok(()) => console.write_line("DIRECTORY CREATED."),
                Err(error) => { console.write("MKDIR ERROR: "); console.write_line(error); }
            } }
        }
        "WRITE" => {
            match arguments.split_once(' ') {
                Some((path, text)) if !path.is_empty() && users::may_access_path(path) => match vfs::write_file(path, text.trim_start().as_bytes()) {
                    Ok(()) => console.write_line("FILE WRITTEN TO DISK."),
                    Err(error) => { console.write("WRITE ERROR: "); console.write_line(error); }
                },
                Some((_, _)) => console.write_line("ACCESS DENIED OR INVALID PATH."),
                _ => console.write_line("USAGE: WRITE /DISK/PATH TEXT"),
            }
        }
        "TOUCH" => {
            if arguments.is_empty() { console.write_line("USAGE: TOUCH /DISK/PATH"); }
            else if !users::may_access_path(arguments) { console.write_line("ACCESS DENIED: DISK PATH IS OUTSIDE YOUR HOME."); }
            else { match vfs::touch(arguments) {
                Ok(()) => console.write_line("EMPTY FILE CREATED."),
                Err(error) => { console.write("TOUCH ERROR: "); console.write_line(error); }
            } }
        }
        "RM" => {
            if arguments.is_empty() { console.write_line("USAGE: RM /DISK/PATH"); }
            else if !users::may_access_path(arguments) { console.write_line("ACCESS DENIED: DISK PATH IS OUTSIDE YOUR HOME."); }
            else { match vfs::remove(arguments) {
                Ok(()) => console.write_line("ENTRY REMOVED."),
                Err(error) => { console.write("RM ERROR: "); console.write_line(error); }
            } }
        }
        "USERADD" => command_user_add(console, arguments),
        "USERS" => {
            if !users::can_manage_accounts() {
                console.write_line("ACCESS DENIED: ADMINISTRATOR REQUIRED.");
            } else if !users::is_initialized() {
                console.write_line("USER DATABASE IS UNAVAILABLE; CHECK DISK STATUS.");
            } else if users::count() == 0 {
                console.write_line("NO PERSISTENT USERS. USE: USERADD <NAME>");
            } else {
                console.write_line("LOCAL USERS:");
                users::list(|name| console.write_line(name));
            }
        }
        "LOGIN" => command_login(console, arguments),
        "LOGOUT" => match users::logout() {
            Ok(()) => console.write_line("SIGNED OUT. RETURNED TO LIVE SESSION."),
            Err(error) => { console.write("LOGOUT ERROR: "); console.write_line(error); }
        },
        "WHOAMI" => {
            let mut name_buffer = [0u8; 16];
            console.write("CURRENT USER: "); console.write_line(users::current_name(&mut name_buffer));
            console.write_line(if users::is_live() { "SESSION: LIVE / TEMPORARY" } else if users::is_admin() { "SESSION: PERSISTENT ADMINISTRATOR" } else { "SESSION: PERSISTENT USER" });
        }
        "PASSWD" => command_change_password(console),
        "HOME" => {
            if users::is_live() { console.write_line("LIVE SESSION HOME: / (NO PRIVATE HOME)"); }
            else {
                let mut buffer = [0u8; 48];
                console.write("HOME: ");
                console.write_line(users::home_path(&mut buffer).unwrap_or("/"));
            }
        }
        "DISK" | "DINFO" => show_disk_info(console),
        "FORMAT" => {
            if !users::can_manage_accounts() {
                console.write_line("FORMAT REQUIRES ADMINISTRATOR ACCESS.");
            } else if !arguments.eq_ignore_ascii_case("DISK") {
                console.write_line("USAGE: FORMAT DISK (ERASES THE WRITABLE DISK)");
            } else {
                console.write_line("WARNING: FORMATTING ERASES ALL FILES UNDER /DISK.");
                match diskfs::format() {
                    Ok(()) => {
                        console.write_line("XVDISKFS FORMATTED AND MOUNTED.");
                        match users::initialize() {
                            Ok(()) => console.write_line("EMPTY LIVE USER DATABASE INITIALIZED."),
                            Err(error) => { console.write("USER STORE RESET WARNING: "); console.write_line(error); }
                        }
                    },
                    Err(error) => { console.write("FORMAT ERROR: "); console.write_line(error); }
                }
            }
        }
        "VMSTAT" => show_vmstat(console),
        "VMTEST" => match vm::self_test() {
            Ok(()) => console.write_line("VMM ACTIVE PAGE-TABLE WALK SELF-TEST: PASS"),
            Err(error) => { console.write("VMTEST FAIL: "); console.write_line(error); }
        },
        "SCHEDSTAT" => show_scheduler_stats(console),
        "KLOG" => show_kernel_log(console),
        "KERNEL" => show_kernel_status(console),
        "PCI" | "DEVICES" => show_pci_devices(console),
        "DRIVERS" => show_driver_status(console),
        "GFXINFO" => show_graphics_info(console),
        "GFXTEST" => match graphics::self_test() {
            Ok(()) => console.write_line("RENDERER V3 SELF-TEST: PASS"),
            Err(error) => { console.write("RENDERER V3 SELF-TEST: FAIL: "); console.write_line(error); }
        },
        "TASKRUN" => match task::run_until_idle() {
            Ok(()) => console.write_line("SCHEDULER RETURNED TO SHELL; NO READY OR SLEEPING THREADS REMAIN."),
            Err(error) => { console.write("TASKRUN ERROR: "); console.write_line(error); }
        },
        "TASKS" => {
            let (total, runnable, switches) = task::stats();
            console.write("TASKS: "); console.write_decimal(total as u64);
            console.write(" | RUNNABLE: "); console.write_decimal(runnable as u64);
            console.write(" | CONTEXT SWITCHES: "); console.write_decimal(switches);
            console.write_line("");
            task::list(|id, name, state, priority, effective, count| {
                console.write("#"); console.write_decimal(id as u64); console.write(" ");
                console.write(name); console.write(" "); console.write(state);
                console.write(" PRIORITY="); console.write_decimal(priority as u64);
                console.write(" EFFECTIVE="); console.write_decimal(effective as u64);
                console.write(" SWITCHES="); console.write_decimal(count); console.write_line("");
            });
        }
        "TASKTEST" => match task::self_test() {
            Ok(()) => console.write_line("COOPERATIVE KERNEL THREAD SELF-TEST: PASS"),
            Err(error) => { console.write("TASKTEST FAIL: "); console.write_line(error); }
        },
        "PWD" => {
            if users::is_live() { console.write_line("CURRENT DIRECTORY: / (LIVE SESSION)"); }
            else {
                let mut buffer = [0u8; 48];
                console.write("CURRENT DIRECTORY: ");
                console.write_line(users::home_path(&mut buffer).unwrap_or("/"));
            }
        },
        "FSINFO" => show_fsinfo(console),
        "DF" => show_disk_usage(console),
        "FSCK" => {
            if !users::can_manage_accounts() {
                console.write_line("FSCK REQUIRES ADMINISTRATOR OR FIRST-RUN LIVE ACCESS.");
            } else {
                console.write_line("FSCK: READ-ONLY CHECK; DISK CONTENTS WILL NOT BE MODIFIED.");
                match diskfs::check_disk() {
                    Ok(report) => {
                        console.write_line("XVDISKFS CHECK: PASS");
                        console.write("FILES: "); console.write_decimal(report.files as u64);
                        console.write(" | DIRECTORIES: "); console.write_decimal(report.directories as u64);
                        console.write_line("");
                        console.write("ALLOCATED: "); console.write_decimal(report.used_sectors);
                        console.write(" / "); console.write_decimal(report.total_data_sectors as u64);
                        console.write_line(" DATA SECTORS");
                        console.write("FREE: "); console.write_decimal(report.free_sectors);
                        console.write_line(" DATA SECTORS");
                        console.write_line("CHECK MODE: READ ONLY; NO AUTOMATIC REPAIR.");
                    }
                    Err(error) => {
                        console.write("XVDISKFS CHECK: FAIL: "); console.write_line(error);
                        console.write_line("NO CHANGES WERE WRITTEN. BACK UP THE DISK BEFORE ANY REPAIR.");
                    }
                }
            }
        }
        "HEALTH" => show_health(console, memory_summary),
        "UPTIME" => show_time(console),
        "FSTEST" => match fs::self_test() {
            Ok(()) => console.write_line("FILESYSTEM SELF-TEST: PASS"),
            Err(error) => {
                console.write("FILESYSTEM SELF-TEST: FAIL: ");
                console.write_line(error);
            }
        },
        "IDT" => show_idt(console),
        "IRQ" => show_irq(console),
        "TRAP" => {
            console.write_line("TEST FAULT: EXECUTING UD2; CHECK THE SERIAL LOG.");
            console.render();
            unsafe { asm!("ud2", options(nomem, nostack)); }
            halt_forever();
        }
        "VERSION" => console.write_line("XAVIEROS V0.2.7"),
        "ECHO" => console.write_line(arguments),
        "SELFTEST" => {
            let mut failed = false;
            match memory_summary {
                Some((_, true)) => match memory::self_test() {
                    Ok(()) => console.write_line("PMM / HHDM SELF-TEST: PASS"),
                    Err(error) => {
                        failed = true;
                        console.write("PMM / HHDM SELF-TEST: FAIL: ");
                        console.write_line(error);
                    }
                },
                Some(_) => {
                    failed = true;
                    console.write_line("PMM / HHDM SELF-TEST: SKIPPED (INIT TEST FAILED)");
                }
                None => {
                    failed = true;
                    console.write_line("PMM / HHDM SELF-TEST: SKIPPED (MEMORY MANAGER UNAVAILABLE)");
                }
            }
            match heap::self_test() {
                Ok(()) => console.write_line("KERNEL HEAP SELF-TEST: PASS"),
                Err(error) => {
                    failed = true;
                    console.write("KERNEL HEAP SELF-TEST: FAIL: ");
                    console.write_line(error);
                }
            }
            match fs::self_test() {
                Ok(()) => console.write_line("INITRAMFS SELF-TEST: PASS"),
                Err(error) => {
                    failed = true;
                    console.write("INITRAMFS SELF-TEST: FAIL: ");
                    console.write_line(error);
                }
            }
            if diskfs::mount_status() {
                match diskfs::self_test() {
                    Ok(()) => console.write_line("WRITABLE DISK FILESYSTEM SELF-TEST: PASS"),
                    Err(error) => {
                        failed = true;
                        console.write("WRITABLE DISK FILESYSTEM SELF-TEST: FAIL: ");
                        console.write_line(error);
                    }
                }
            } else {
                console.write_line("WRITABLE DISK FILESYSTEM: SKIPPED (NOT MOUNTED)");
            }
            match vfs::self_test() {
                Ok(()) => console.write_line("VFS MOUNT SELF-TEST: PASS"),
                Err(error) => {
                    failed = true;
                    console.write("VFS MOUNT SELF-TEST: FAIL: ");
                    console.write_line(error);
                }
            }
            match sync::self_test() {
                Ok(()) => console.write_line("IRQ-SAFE SPINLOCK SELF-TEST: PASS"),
                Err(error) => { failed = true; console.write("SPINLOCK SELF-TEST: FAIL: "); console.write_line(error); }
            }
            match pci::self_test() {
                Ok(()) => console.write_line("PCI BUS ENUMERATION SELF-TEST: PASS"),
                Err(error) => { failed = true; console.write("PCI SELF-TEST: FAIL: "); console.write_line(error); }
            }
            if virtio_blk::is_ready() {
                match virtio_blk::self_test() {
                    Ok(()) => console.write_line("VIRTIO BLOCK DRIVER SELF-TEST: PASS"),
                    Err(error) => { failed = true; console.write("VIRTIO-BLK SELF-TEST: FAIL: "); console.write_line(error); }
                }
            } else if ata::is_ready() {
                console.write_line("VIRTIO BLOCK: SKIPPED (LEGACY ATA PIO FALLBACK IS ACTIVE)");
            } else {
                console.write_line("STORAGE DRIVER: SKIPPED (NO BLOCK DEVICE READY)");
            }
            match graphics::self_test() {
                Ok(()) => console.write_line("RENDERER V3 BACKBUFFER SELF-TEST: PASS"),
                Err(error) => { failed = true; console.write("RENDERER SELF-TEST: FAIL: "); console.write_line(error); }
            }
            if vm::is_initialized() {
                match vm::self_test() {
                    Ok(()) => console.write_line("VMM ACTIVE PAGE-TABLE WALK SELF-TEST: PASS"),
                    Err(error) => { failed = true; console.write("VMM SELF-TEST: FAIL: "); console.write_line(error); }
                }
            } else {
                failed = true;
                console.write_line("VMM SELF-TEST: SKIPPED (VMM UNAVAILABLE)");
            }
            match drivers::self_test() {
                Ok(()) => console.write_line("DRIVER REGISTRY V2 SELF-TEST: PASS"),
                Err(error) => { failed = true; console.write("DRIVER REGISTRY SELF-TEST: FAIL: "); console.write_line(error); }
            }
            match async_io::self_test() {
                Ok(()) => console.write_line("DEFERRED I/O QUEUE SELF-TEST: PASS"),
                Err(error) => { failed = true; console.write("DEFERRED I/O SELF-TEST: FAIL: "); console.write_line(error); }
            }
            if apic::is_active() {
                match apic::self_test() {
                    Ok(()) => console.write_line("XAPIC / IOAPIC SELF-TEST: PASS"),
                    Err(error) => { failed = true; console.write("APIC SELF-TEST: FAIL: "); console.write_line(error); }
                }
            } else {
                console.write_line("XAPIC / IOAPIC SELF-TEST: SKIPPED (LEGACY PIC FALLBACK)");
            }
            if virtio_net::is_ready() {
                match virtio_net::self_test() {
                    Ok(()) => console.write_line("VIRTIO NETWORK SELF-TEST: PASS"),
                    Err(error) => { failed = true; console.write("VIRTIO-NET SELF-TEST: FAIL: "); console.write_line(error); }
                }
            } else {
                console.write_line("VIRTIO NETWORK SELF-TEST: SKIPPED (E1000 FALLBACK OR NO NIC)");
            }
            match task::self_test() {
                Ok(()) => console.write_line("COOPERATIVE KERNEL THREAD SELF-TEST: PASS"),
                Err(error) => {
                    failed = true;
                    console.write("KERNEL THREAD SELF-TEST: FAIL: ");
                    console.write_line(error);
                }
            }
            if users::is_initialized() {
                match users::self_test() {
                    Ok(()) => console.write_line("USER DATABASE / PASSWORD HASH SELF-TEST: PASS"),
                    Err(error) => { failed = true; console.write("USER SELF-TEST: FAIL: "); console.write_line(error); }
                }
            } else {
                console.write_line("USER DATABASE: SKIPPED (DISK / DATABASE UNAVAILABLE)");
            }
            console.write_line(if interrupts::is_initialized() { "IDT INITIALIZATION: PASS" } else { "IDT INITIALIZATION: FAIL" });
            if !interrupts::is_initialized() { failed = true; }
            console.write_line(if interrupts::hardware_is_initialized() { "PIC / PIT INITIALIZATION: PASS" } else { "PIC / PIT INITIALIZATION: FAIL" });
            if !interrupts::hardware_is_initialized() { failed = true; }
            console.write_line(if interrupts::keyboard_is_initialized() { "PS/2 KEYBOARD IRQ SETUP: PASS" } else { "PS/2 KEYBOARD IRQ SETUP: FAIL" });
            if !interrupts::keyboard_is_initialized() { failed = true; }
            console.write_line(if interrupts::timer_ticks() > 0 { "PIT TICK DELIVERY: PASS" } else { "PIT TICK DELIVERY: FAIL" });
            if interrupts::timer_ticks() == 0 { failed = true; }
            match config::self_test() {
                Ok(()) => console.write_line("SYSTEM CONFIGURATION SELF-TEST: PASS"),
                Err(error) => { failed = true; console.write("CONFIG SELF-TEST: FAIL: "); console.write_line(error); }
            }
            if !failed { console.write_line("ALL SELF-TESTS: PASS"); } else { console.write_line("SELFTEST: ONE OR MORE CHECKS FAILED"); }
        },
        "REBOOT" => reboot_machine(),
        "HALT" => {
            console.write_line("CPU HALTED. CLOSE OR RESTART QEMU TO CONTINUE.");
            console.render();
            halt_forever();
        }
        _ => {
            console.write("UNKNOWN COMMAND: ");
            console.write_line(command);
            console.write_line("TYPE HELP FOR AVAILABLE COMMANDS.");
        }
    }
}

fn fetch_temporary_path<'a>(destination: &str, output: &'a mut [u8; 800]) -> Result<&'a str, &'static str> {
    const TEMP_LEAF: &[u8] = b".XVRFETCH.TMP";
    if destination.len() > output.len() { return Err("DESTINATION PATH IS TOO LONG"); }
    let slash = destination.rfind('/').ok_or("DESTINATION MUST BE AN ABSOLUTE /DISK PATH")?;
    let prefix = &destination.as_bytes()[..slash + 1];
    let end = prefix.len().checked_add(TEMP_LEAF.len()).ok_or("TEMPORARY PATH LENGTH OVERFLOW")?;
    if end > output.len() { return Err("TEMPORARY PATH IS TOO LONG"); }
    output[..prefix.len()].copy_from_slice(prefix);
    output[prefix.len()..end].copy_from_slice(TEMP_LEAF);
    core::str::from_utf8(&output[..end]).map_err(|_| "TEMPORARY PATH IS INVALID UTF-8")
}

fn command_config(console: &mut Console, arguments: &str) {
    let mut parts = arguments.split_whitespace();
    let action = parts.next().unwrap_or("SHOW");
    if action.eq_ignore_ascii_case("SHOW") {
        if parts.next().is_some() { console.write_line("USAGE: CONFIG [SHOW|SET KEY VALUE|SAVE|RESET]"); return; }
        show_config(console);
        return;
    }
    if !users::can_manage_accounts() {
        console.write_line("ACCESS DENIED: CONFIGURATION CHANGES REQUIRE ADMINISTRATOR ACCESS.");
        return;
    }
    if action.eq_ignore_ascii_case("SAVE") {
        if parts.next().is_some() { console.write_line("USAGE: CONFIG SAVE"); return; }
        match config::save() {
            Ok(()) => console.write_line("CONFIGURATION SAVED TO /DISK/SYSTEM (ALTERNATING CHECKSUMMED SLOTS)."),
            Err(error) => { console.write("CONFIG SAVE FAILED: "); console.write_line(error); }
        }
        return;
    }
    if action.eq_ignore_ascii_case("RESET") {
        if parts.next().is_some() { console.write_line("USAGE: CONFIG RESET"); return; }
        match config::reset_to_defaults() {
            Ok(()) => {
                console.write_line("CONFIGURATION RESET TO DEFAULTS AND SAVED.");
                let settings = config::current();
                if settings.use_dhcp && net::is_ready() {
                    match net::acquire_dhcp() {
                        Ok(()) => console.write_line("DHCP LEASE ACQUIRED."),
                        Err(error) => { console.write("DHCP FAILED; FALLBACK RETAINED: "); console.write_line(error); }
                    }
                } else if net::is_ready() {
                    net::use_static_fallback();
                }
                show_config(console);
            }
            Err(error) => { console.write("CONFIG RESET FAILED: "); console.write_line(error); }
        }
        return;
    }
    if !action.eq_ignore_ascii_case("SET") {
        console.write_line("USAGE: CONFIG [SHOW|SET KEY VALUE|SAVE|RESET]");
        return;
    }
    let key = parts.next().unwrap_or("");
    let value = parts.next().unwrap_or("");
    if key.is_empty() || value.is_empty() || parts.next().is_some() {
        console.write_line("USAGE: CONFIG SET TIMEZONE +0300 | NTP time.cloudflare.com | NETWORK DHCP|STATIC | TIMEOUT 1-120");
        return;
    }
    let result: Result<(), &'static str> = if key.eq_ignore_ascii_case("TIMEZONE") {
        clock::set_timezone(value).and_then(|_| config::set_timezone_minutes(clock::timezone_offset_minutes()))
    } else if key.eq_ignore_ascii_case("NTP") {
        config::set_ntp_server(value)
    } else if key.eq_ignore_ascii_case("NETWORK") {
        if value.eq_ignore_ascii_case("DHCP") {
            config::set_dhcp(true);
            if net::is_ready() {
                match net::acquire_dhcp() {
                    Ok(()) => Ok(()),
                    Err(error) => { console.write("DHCP REQUEST FAILED; FALLBACK PROFILE IS STILL ACTIVE: "); console.write_line(error); Ok(()) }
                }
            } else { Ok(()) }
        } else if value.eq_ignore_ascii_case("STATIC") {
            config::set_dhcp(false);
            net::use_static_fallback();
            Ok(())
        } else {
            Err("NETWORK MODE MUST BE DHCP OR STATIC")
        }
    } else if key.eq_ignore_ascii_case("TIMEOUT") {
        match value.parse::<u16>() {
            Ok(seconds) => config::set_timeout(seconds),
            Err(_) => Err("TIMEOUT MUST BE A NUMBER BETWEEN 1 AND 120"),
        }
    } else {
        Err("UNKNOWN SETTING; USE TIMEZONE, NTP, NETWORK, OR TIMEOUT")
    };
    match result {
        Ok(()) => {
            console.write("SETTING UPDATED IN MEMORY: "); console.write(key); console.write(" = "); console.write_line(value);
            console.write_line("RUN CONFIG SAVE TO KEEP THIS CHANGE AFTER REBOOT.");
        }
        Err(error) => { console.write("CONFIG SET FAILED: "); console.write_line(error); }
    }
}

fn show_config(console: &mut Console) {
    let settings = config::current();
    console.write_line("XAVIEROS SYSTEM CONFIGURATION");
    console.write("NETWORK MODE: "); console.write_line(if settings.use_dhcp { "DHCP (STATIC FALLBACK IF LEASE FAILS)" } else { "STATIC QEMU PROFILE" });
    console.write("TIMEZONE: "); write_timezone(console); console.write_line("");
    console.write("PREFERRED NTP SERVER: "); console.write_line(settings.ntp_server_str());
    console.write("NETWORK TIMEOUT: "); console.write_decimal(settings.timeout_seconds as u64); console.write_line(" SECONDS");
    console.write("CONFIG GENERATION: "); console.write_decimal(settings.sequence); console.write_line("");
    if settings.dirty {
        console.write_line("PERSISTENCE: UNSAVED CHANGES (USE CONFIG SAVE)");
    } else if settings.loaded_from_disk {
        console.write_line("PERSISTENCE: LOADED FROM CHECKSUMMED DISK SLOT");
    } else {
        console.write_line("PERSISTENCE: DEFAULTS IN USE; NOT YET SAVED");
    }
    console.write_line("NOTE: SETTINGS ARE SAVED ONLY WHEN CONFIG SAVE SUCCEEDS.");
}

struct ReportBuffer<'a> {
    bytes: &'a mut [u8],
    len: usize,
    overflow: bool,
}

impl core::fmt::Write for ReportBuffer<'_> {
    fn write_str(&mut self, value: &str) -> core::fmt::Result {
        let Some(end) = self.len.checked_add(value.len()) else {
            self.overflow = true;
            return Err(core::fmt::Error);
        };
        if end > self.bytes.len() {
            self.overflow = true;
            return Err(core::fmt::Error);
        }
        self.bytes[self.len..end].copy_from_slice(value.as_bytes());
        self.len = end;
        Ok(())
    }
}

fn build_diagnostic_report<'a>(storage: &'a mut [u8]) -> Result<&'a str, &'static str> {
    use core::fmt::Write as _;
    let mut out = ReportBuffer { bytes: storage, len: 0, overflow: false };
    let settings = config::current();
    let mut name_buffer = [0u8; 16];
    let username = users::current_name(&mut name_buffer);
    let (total_tasks, runnable_tasks, switches) = task::stats();
    let _ = writeln!(&mut out, "XavierOS Diagnostic Report");
    let _ = writeln!(&mut out, "Version: 0.2.7");
    let _ = writeln!(&mut out, "Session: {} ({})", username, if users::is_admin() { "administrator" } else if users::is_live() { "live" } else { "user" });
    let _ = writeln!(&mut out, "Uptime: {} seconds", interrupts::timer_ticks() / 100);
    let _ = writeln!(&mut out, "IDT: {} | PIC/PIT: {} | Keyboard IRQ: {}", if interrupts::is_initialized() { "ready" } else { "unavailable" }, if interrupts::hardware_is_initialized() { "ready" } else { "unavailable" }, if interrupts::keyboard_is_initialized() { "ready" } else { "unavailable" });
    if let Some(stats) = heap::stats() { let _ = writeln!(&mut out, "Heap free: {} / {} bytes", stats.free_bytes, stats.capacity_bytes); } else { let _ = writeln!(&mut out, "Heap: unavailable"); }
    let _ = writeln!(&mut out, "PMM free pages: {}", memory::free_page_count());
    if let Some(info) = diskfs::info() {
        let _ = writeln!(&mut out, "Disk: {} | mounted: {} | files: {} | dirs: {}", if info.available { "available" } else { "unavailable" }, info.mounted, info.files, info.directories);
        let _ = writeln!(&mut out, "Disk data: {} used sectors / {} free sectors", info.used_sectors, info.free_sectors);
    } else { let _ = writeln!(&mut out, "Disk: statistics unavailable"); }
    let _ = writeln!(&mut out, "User database: {}", if users::is_initialized() { "ready" } else { "unavailable" });
    let _ = writeln!(&mut out, "Config: generation {} | {} | timezone {} minutes | NTP {} | timeout {}s", settings.sequence, if settings.use_dhcp { "DHCP" } else { "STATIC" }, settings.timezone_minutes, settings.ntp_server_str(), settings.timeout_seconds);
    if let Some(info) = net::info() {
        let _ = write!(&mut out, "Network: {} | IP {}.{}.{}.{} | gateway {}.{}.{}.{} | DNS {}.{}.{}.{}\n", net::status_text(), info.local_ip[0], info.local_ip[1], info.local_ip[2], info.local_ip[3], info.gateway[0], info.gateway[1], info.gateway[2], info.gateway[3], info.dns[0], info.dns[1], info.dns[2], info.dns[3]);
    } else { let _ = writeln!(&mut out, "Network: unavailable"); }
    let stats = net::statistics();
    let _ = writeln!(&mut out, "Network counters: TX {} RX {} TXERR {} RXDROP {}", stats.tx_frames, stats.rx_frames, stats.tx_errors, stats.rx_drops);
    let _ = writeln!(&mut out, "TCP retransmits: {} | HTTP: {} requests / {} succeeded / {} failed / {} response bytes", stats.tcp_retransmits, stats.http_requests, stats.http_successes, stats.http_failures, stats.http_response_bytes);
    let _ = writeln!(&mut out, "Scheduler: {} tasks / {} runnable / {} context switches", total_tasks, runnable_tasks, switches);
    match clock::now_local() {
        Ok(now) => { let _ = writeln!(&mut out, "Clock: {:04}-{:02}-{:02} {:02}:{:02}:{:02} | source {}", now.year, now.month, now.day, now.hour, now.minute, now.second, clock::source_name()); }
        Err(_) => { let _ = writeln!(&mut out, "Clock: unavailable"); }
    }
    let len = out.len;
    let overflow = out.overflow;
    drop(out);
    if overflow { return Err("REPORT EXCEEDED ITS FIXED BUFFER; NO FILE WAS WRITTEN"); }
    core::str::from_utf8(&storage[..len]).map_err(|_| "REPORT CONTAINS INVALID UTF-8")
}

fn command_report(console: &mut Console, arguments: &str, _memory_summary: Option<(MemoryStats, bool)>) {
    let mut storage = [0u8; 2048];
    if arguments.is_empty() {
        match build_diagnostic_report(&mut storage) {
            Ok(report) => { console.write(report); if !report.ends_with('\n') { console.write_line(""); } }
            Err(error) => { console.write("REPORT FAILED: "); console.write_line(error); }
        }
        return;
    }
    let mut parts = arguments.split_whitespace();
    let action = parts.next().unwrap_or("");
    let path = parts.next().unwrap_or("");
    if !action.eq_ignore_ascii_case("SAVE") || path.is_empty() || parts.next().is_some() {
        console.write_line("USAGE: REPORT  OR  REPORT SAVE /DISK/HOME/USER/REPORT.TXT");
        return;
    }
    if vfs::disk_path(path).is_none() || !users::may_access_path(path) {
        console.write_line("REPORT SAVE DENIED: USE AN ACCESSIBLE PATH UNDER /DISK.");
        return;
    }
    match build_diagnostic_report(&mut storage) {
        Ok(report) => match vfs::write_file(path, report.as_bytes()) {
            Ok(()) => { console.write("DIAGNOSTIC REPORT SAVED TO "); console.write_line(path); }
            Err(error) => { console.write("REPORT SAVE FAILED: "); console.write_line(error); }
        },
        Err(error) => { console.write("REPORT FAILED: "); console.write_line(error); }
    }
}

fn show_network(console: &mut Console) {
    console.write_line("XAVIEROS NETWORK STATUS");
    console.write("DRIVER: "); console.write_line(net::status_text());
    match net::info() {
        Some(info) => {
            console.write("LINK: "); console.write_line(if info.link_up { "UP" } else { "DOWN" });
            console.write("MAC: ");
            for (index, byte) in info.mac.iter().copied().enumerate() {
                if index != 0 { console.write(":"); }
                write_hex_byte(console, byte);
            }
            console.write_line("");
            console.write("IPV4: "); write_ipv4(console, info.local_ip); console.write_line("");
            console.write("NETMASK: "); write_ipv4(console, info.netmask); console.write_line("");
            console.write("GATEWAY: "); write_ipv4(console, info.gateway); console.write_line("");
            console.write("DNS: "); write_ipv4(console, info.dns); console.write_line("");
            console.write("CONFIGURATION: "); console.write_line(if info.dhcp { "DHCP LEASE" } else { "STATIC FALLBACK" });
            console.write_line("PROFILE: QEMU USER NETWORK");
            console.write_line("SUPPORTED: DHCP / ARP / IPV4 / ICMP / DNS A / NTP / TCP HTTP");
            console.write_line("LIMITS: NO HTTPS/TLS, CHUNKED REQUESTS, TCP REUSE, IPV6, OR NETWORK DEVICE IRQ MODE");
        }
        None => {
            console.write_line("NO READY NETWORK DEVICE.");
            console.write_line("RUN WITH THE PROJECT run.py SCRIPT TO ATTACH THE QEMU NIC.");
        }
    }
}

fn show_netstat(console: &mut Console) {
    console.write_line("XAVIEROS NETWORK STATISTICS");
    console.write("DRIVER: "); console.write_line(net::status_text());
    if let Some(info) = net::info() {
        console.write("LINK: "); console.write_line(if info.link_up { "UP" } else { "DOWN" });
        console.write("IPV4: "); write_ipv4(console, info.local_ip); console.write_line("");
        console.write("GATEWAY: "); write_ipv4(console, info.gateway); console.write_line("");
        console.write("DNS: "); write_ipv4(console, info.dns); console.write_line("");
        console.write("CONFIG: "); console.write_line(if info.dhcp { "DHCP" } else { "STATIC FALLBACK" });
    }
    let stats = net::statistics();
    console.write("TX FRAMES: "); console.write_decimal(stats.tx_frames); console.write_line("");
    console.write("RX FRAMES: "); console.write_decimal(stats.rx_frames); console.write_line("");
    console.write("TX ERRORS: "); console.write_decimal(stats.tx_errors); console.write_line("");
    console.write("RX DROPS: "); console.write_decimal(stats.rx_drops); console.write_line("");
    console.write("TCP RETRANSMITS: "); console.write_decimal(stats.tcp_retransmits); console.write_line("");
    console.write("HTTP REQUESTS: "); console.write_decimal(stats.http_requests); console.write_line("");
    console.write("HTTP SUCCEEDED: "); console.write_decimal(stats.http_successes); console.write_line("");
    console.write("HTTP FAILED: "); console.write_decimal(stats.http_failures); console.write_line("");
    console.write("HTTP RESPONSE BYTES: "); console.write_decimal(stats.http_response_bytes); console.write_line("");
    console.write_line("TCP: BOUNDED SYN/REQUEST RETRIES; NO TLS OR CONNECTION REUSE");
}

fn show_netcheck(console: &mut Console) {
    console.write_line("XAVIEROS NETWORK CHECK");
    let mut passed = 0u64;
    let mut failed = 0u64;
    let driver_ok = net::is_ready();
    console.write("NETWORK DRIVER: "); console.write_line(if driver_ok { "PASS" } else { "FAIL" });
    if driver_ok { passed += 1; } else { failed += 1; console.write_line("NETWORK CHECK STOPPED: NO READY NIC."); return; }
    let link_ok = net::info().map(|value| value.link_up).unwrap_or(false);
    console.write("ETHERNET LINK: "); console.write_line(if link_ok { "PASS" } else { "FAIL" });
    if link_ok { passed += 1; } else { failed += 1; }
    match net::check_gateway() {
        Ok(()) => { console.write_line("GATEWAY ARP: PASS"); passed += 1; }
        Err(error) => { console.write("GATEWAY ARP: FAIL ( "); console.write(error); console.write_line(" )"); failed += 1; }
    }
    match net::check_dns() {
        Ok(address) => { console.write("DNS A LOOKUP: PASS (example.com = "); write_ipv4(console, address); console.write_line(")"); passed += 1; }
        Err(error) => { console.write("DNS A LOOKUP: FAIL ( "); console.write(error); console.write_line(" )"); failed += 1; }
    }
    console.write("RESULT: PASS="); console.write_decimal(passed); console.write(" FAIL="); console.write_decimal(failed); console.write_line("");
    if failed == 0 { console.write_line("NETCHECK: ALL CHECKS PASSED."); } else { console.write_line("NETCHECK: SOME CHECKS FAILED; REVIEW NET AND DNS CONFIGURATION."); }
}

fn write_http_body(console: &mut Console, body: &[u8]) {
    let mut line = [0u8; 80];
    let mut used = 0usize;
    let mut displayed = 0usize;
    for &byte in body.iter().take(1200) {
        displayed += 1;
        if byte == b'\n' {
            let text = core::str::from_utf8(&line[..used]).unwrap_or("");
            console.write_line(text);
            used = 0;
        } else if byte == b'\r' {
            continue;
        } else {
            let printable = if byte == b'\t' { b' ' } else if (0x20..=0x7E).contains(&byte) { byte } else { b'.' };
            line[used] = printable;
            used += 1;
            if used == line.len() {
                console.write_line(core::str::from_utf8(&line).unwrap_or(""));
                used = 0;
            }
        }
    }
    if used != 0 { console.write_line(core::str::from_utf8(&line[..used]).unwrap_or("")); }
    if body.len() > displayed { console.write_line("(DISPLAY LIMITED TO FIRST 1200 BODY BYTES)"); }
    if body.is_empty() { console.write_line("(EMPTY RESPONSE BODY)"); }
}

fn write_hex_byte(console: &mut Console, value: u8) {
    const HEX: &[u8; 16] = b"0123456789ABCDEF";
    let bytes = [HEX[(value >> 4) as usize], HEX[(value & 0x0F) as usize]];
    console.write(core::str::from_utf8(&bytes).unwrap_or("00"));
}

fn write_ipv4(console: &mut Console, address: [u8; 4]) {
    for (index, octet) in address.iter().copied().enumerate() {
        if index != 0 { console.write("."); }
        console.write_decimal(octet as u64);
    }
}

fn show_disk_info(console: &mut Console) {
    console.write_line("XAVIEROS WRITABLE STORAGE");
    console.write_line(if ata::is_ready() { "ATA PRIMARY MASTER: READY" } else { "ATA PRIMARY MASTER: UNAVAILABLE" });
    console.write_line(if diskfs::mount_status() { "XVDISKFS: MOUNTED AT /DISK" } else { "XVDISKFS: NOT MOUNTED" });
    match diskfs::info() {
        Some(info) => {
            console.write_line(if info.available { "DEVICE: AVAILABLE" } else { "DEVICE: UNAVAILABLE" });
            console.write("SECTORS: "); console.write_decimal(info.total_sectors as u64);
            console.write(" (APPROX "); console.write_decimal((info.total_sectors as u64 * 512) / (1024 * 1024));
            console.write_line(" MIB)");
            console.write("FILES: "); console.write_decimal(info.files as u64);
            console.write(" | DIRECTORIES: "); console.write_decimal(info.directories as u64);
            console.write_line("");
            console.write("FREE DIRECTORY SLOTS: "); console.write_decimal(info.free_entries as u64);
            console.write_line("");
            console.write("FILE DATA: "); console.write_decimal(info.used_bytes);
            console.write_line(" BYTES");
        }
        None => console.write_line("DISK STATISTICS UNAVAILABLE."),
    }
    if !diskfs::mount_status() {
        console.write("DETAIL: "); console.write_line(diskfs::last_error());
    }
}

fn show_fsinfo(console: &mut Console) {
    match fs::info() {
        Ok(info) => {
            console.write_line("XAVIEROS READ-ONLY INITRAMFS");
            console.write_line("FORMAT: XVRFS V1");
            console.write("IMAGE SIZE: ");
            console.write_decimal(info.image_bytes as u64);
            console.write_line(" BYTES");
            console.write("ENTRIES: ");
            console.write_decimal(info.entries as u64);
            console.write_line("");
            console.write("DIRECTORIES: ");
            console.write_decimal(info.directories as u64);
            console.write_line("");
            console.write("FILES: ");
            console.write_decimal(info.files as u64);
            console.write_line("");
            console.write("FILE DATA: ");
            console.write_decimal(info.file_bytes as u64);
            console.write_line(" BYTES");
            console.write_line("STORAGE: EMBEDDED IN KERNEL ELF");
            console.write_line("MODE: READ ONLY");
        }
        Err(error) => {
            console.write("FILESYSTEM ERROR: ");
            console.write_line(error);
        }
    }
}

fn show_banner(console: &mut Console) {
    console.write_line("");
    console.write_line("XX              XX");
    console.write_line(" XX            XX ");
    console.write_line("  XX          XX  ");
    console.write_line("   XX        XX   ");
    console.write_line("    XX      XX    ");
    console.write_line("     XX    XX     ");
    console.write_line("      XX  XX      ");
    console.write_line("       XXXX       ");
    console.write_line("      XX  XX      ");
    console.write_line("     XX    XX     ");
    console.write_line("    XX      XX    ");
    console.write_line("   XX        XX   ");
    console.write_line("  XX          XX  ");
    console.write_line(" XX            XX ");
    console.write_line("XX              XX");
    console.write_line("");
    console.write_line("XAVIEROS");
    console.write_line("A SMALL OS. BUILT FROM SCRATCH IN RUST.");
    console.write_line("VERSION 0.2.7 | RENDERER V3 & HEAP HARDENING UPDATE.");
    console.write_line("");
}

fn calculate(console: &mut Console, arguments: &str) {
    let mut parts = arguments.split_whitespace();
    let left = parts.next().and_then(|value| value.parse::<i64>().ok());
    let operator = parts.next();
    let right = parts.next().and_then(|value| value.parse::<i64>().ok());
    if parts.next().is_some() || left.is_none() || right.is_none() || operator.is_none() {
        console.write_line("USAGE: CALC NUMBER OP NUMBER");
        console.write_line("EXAMPLE: CALC 12 * 4");
        return;
    }

    let left = left.unwrap_or(0);
    let right = right.unwrap_or(0);
    let result = match operator.unwrap_or("") {
        "+" => left.checked_add(right),
        "-" => left.checked_sub(right),
        "*" => left.checked_mul(right),
        "/" if right != 0 => left.checked_div(right),
        "/" => {
            console.write_line("ERROR: DIVISION BY ZERO.");
            return;
        }
        _ => {
            console.write_line("ERROR: SUPPORTED OPERATORS ARE + - * /");
            return;
        }
    };

    match result {
        Some(value) => {
            console.write("RESULT: ");
            if value < 0 {
                console.write("-");
                console.write_decimal(value.unsigned_abs());
            } else {
                console.write_decimal(value as u64);
            }
            console.write_line("");
        }
        None => console.write_line("ERROR: INTEGER OVERFLOW."),
    }
}

fn show_cpu(console: &mut Console) {
    let cpu = detect_cpu();
    console.write("CPU VENDOR: ");
    console.write_line(core::str::from_utf8(&cpu.vendor).unwrap_or("UNKNOWN"));
    console.write("CPU MODEL: ");
    if cpu.brand_len > 0 {
        console.write_line(core::str::from_utf8(&cpu.brand[..cpu.brand_len]).unwrap_or("UNKNOWN"));
    } else {
        console.write_line("NOT REPORTED BY CPUID");
    }
    console.write_line("NOTE: THIS IS THE CPU MODEL EXPOSED TO XAVIEROS.");
}

fn show_pmm(console: &mut Console, memory_summary: Option<(MemoryStats, bool)>) {
    match memory_summary {
        Some((stats, pmm_ready)) => {
            let free_pages = memory::free_page_count() as u64;
            console.write_line("PHYSICAL MEMORY MANAGER");
            console.write_line(if pmm_ready { "STATUS: READY" } else { "STATUS: SELF-TEST FAILED" });
            console.write("PAGE SIZE: ");
            console.write_decimal(4096);
            console.write_line(" BYTES");
            console.write("MANAGED PAGES: ");
            console.write_decimal(stats.managed_pages as u64);
            console.write_line("");
            console.write("FREE PAGES: ");
            console.write_decimal(free_pages);
            console.write_line("");
            console.write("FREE MANAGED MEMORY: ");
            console.write_decimal((free_pages * 4096) / (1024 * 1024));
            console.write_line(" MIB");
            console.write_line("RANGE: PHYSICAL ADDRESSES BELOW 4 GIB");
            console.write_line("MODE: SINGLE-CORE BITMAP ALLOCATOR");
        }
        None => console.write_line("PMM IS NOT INITIALIZED."),
    }
}

fn show_hhdm(console: &mut Console, memory_summary: Option<(MemoryStats, bool)>) {
    match memory_summary {
        Some((stats, _)) if stats.hhdm_offset != 0 => {
            console.write_line("HIGHER HALF DIRECT MAP");
            console.write_line("STATUS: READY");
            console.write("OFFSET: 0X");
            console.write_hex(stats.hhdm_offset);
            console.write_line("");
            console.write_line("PHYSICAL ADDRESS + OFFSET = VIRTUAL ADDRESS");
            console.write_line("TRANSLATION IS CHECKED FOR OVERFLOW.");
        }
        _ => {
            console.write_line("HHDM IS NOT AVAILABLE.");
            console.write_line("CHECK LIMINE MEMORY-MAP INITIALIZATION.");
        }
    }
}

fn show_heap(console: &mut Console) {
    console.write_line("XAVIEROS KERNEL HEAP");
    match heap::stats() {
        Some(stats) => {
            console.write_line("STATUS: READY");
            console.write("CAPACITY: ");
            console.write_decimal((stats.capacity_bytes / 1024) as u64);
            console.write_line(" KIB");
            console.write("FREE: ");
            console.write_decimal(stats.free_bytes as u64);
            console.write_line(" BYTES");
            console.write("USED / RESERVED: ");
            console.write_decimal(stats.capacity_bytes.saturating_sub(stats.free_bytes) as u64);
            console.write_line(" BYTES");
            console.write_line("BACKING: 256 CONTIGUOUS PMM PAGES");
            console.write_line("ALLOCATOR: FIRST-FIT FREE LIST");
        }
        None => console.write_line("STATUS: UNAVAILABLE (CHECK PMM / HHDM)"),
    }
}

fn show_idt(console: &mut Console) {
    console.write_line("XAVIEROS INTERRUPT DESCRIPTOR TABLE");
    console.write_line(if interrupts::is_initialized() { "STATUS: READY" } else { "STATUS: NOT INITIALIZED" });
    console.write_line("GATES: 256 PRESENT");
    console.write_line("CPU EXCEPTIONS: VECTORS 0-31");
    console.write_line("PIT TIMER: VECTOR 32 / IRQ0");
    console.write_line("PS/2 KEYBOARD: VECTOR 33 / IRQ1");
    console.write_line("PAGE FAULT: CR2 ADDRESS + REGISTER DUMP");
    console.write_line(if interrupts::hardware_is_initialized() { "LEGACY PIC: REMAPPED / IRQ0 ENABLED" } else { "LEGACY PIC: NOT INITIALIZED" });
    console.write_line(if interrupts::keyboard_is_initialized() { "PS/2 KEYBOARD IRQ1: READY" } else { "PS/2 KEYBOARD IRQ1: UNAVAILABLE" });
}

fn show_clock_date(console: &mut Console) {
    match clock::now_local() {
        Ok(value) => {
            console.write("DATE: "); write_four_digit_year(console, value.year);
            console.write("-"); write_two_digits(console, value.month);
            console.write("-"); write_two_digits(console, value.day);
            console.write(" | SOURCE: "); console.write_line(clock::source_name());
        }
        Err(error) => { console.write("DATE UNAVAILABLE: "); console.write_line(error); }
    }
}

fn show_clock_time(console: &mut Console) {
    match clock::now_local() {
        Ok(value) => {
            console.write("TIME: "); write_two_digits(console, value.hour);
            console.write(":"); write_two_digits(console, value.minute);
            console.write(":"); write_two_digits(console, value.second);
            console.write(" | TIMEZONE: "); write_timezone(console);
            console.write(" | SOURCE: "); console.write_line(clock::source_name());
        }
        Err(error) => { console.write("TIME UNAVAILABLE: "); console.write_line(error); }
    }
}

fn show_datetime(console: &mut Console) {
    match clock::now_local() {
        Ok(value) => {
            console.write("DATETIME: "); write_four_digit_year(console, value.year);
            console.write("-"); write_two_digits(console, value.month);
            console.write("-"); write_two_digits(console, value.day);
            console.write(" "); write_two_digits(console, value.hour);
            console.write(":"); write_two_digits(console, value.minute);
            console.write(":"); write_two_digits(console, value.second);
            console.write(" "); write_timezone(console);
            console.write(" (SOURCE: "); console.write(clock::source_name()); console.write_line(")");
        }
        Err(error) => { console.write("DATETIME UNAVAILABLE: "); console.write_line(error); }
    }
}

fn show_timezone(console: &mut Console) {
    console.write("TIMEZONE: "); write_timezone(console); console.write_line("");
    console.write_line("TIMEZONE IS A MANUAL FIXED UTC OFFSET; DST/AUTO-LOCATION ARE NOT IMPLEMENTED.");
}

fn write_timezone(console: &mut Console) {
    let offset = clock::timezone_offset_minutes();
    if offset == 0 { console.write("UTC"); return; }
    console.write(if offset < 0 { "UTC-" } else { "UTC+" });
    let magnitude = offset.unsigned_abs();
    write_two_digits(console, (magnitude / 60) as u32);
    console.write(":");
    write_two_digits(console, (magnitude % 60) as u32);
}

fn write_two_digits(console: &mut Console, value: u32) {
    if value < 10 { console.write("0"); }
    console.write_decimal(value as u64);
}

fn write_four_digit_year(console: &mut Console, year: i64) {
    if year >= 0 && year < 1000 { console.write("0"); }
    if year >= 0 && year < 100 { console.write("0"); }
    if year >= 0 && year < 10 { console.write("0"); }
    if year < 0 { console.write("-"); console.write_decimal(year.unsigned_abs()); }
    else { console.write_decimal(year as u64); }
}

fn show_time(console: &mut Console) {
    let ticks = interrupts::timer_ticks();
    console.write_line("XAVIEROS PIT CLOCK");
    console.write("TIMER FREQUENCY: 100 HZ | TICKS: ");
    console.write_decimal(ticks);
    console.write_line("");
    console.write("UPTIME: ");
    console.write_decimal(ticks / 100);
    console.write(".");
    let fractional = ticks % 100;
    if fractional < 10 { console.write("0"); }
    console.write_decimal(fractional);
    console.write_line(" SECONDS (APPROXIMATE)");
}

fn show_vmstat(console: &mut Console) {
    if !vm::is_initialized() {
        console.write_line("VIRTUAL MEMORY MANAGER: UNAVAILABLE");
        return;
    }
    let stats = vm::stats();
    console.write_line("XAVIEROS VIRTUAL MEMORY MANAGER");
    console.write("ACTIVE PML4 PHYSICAL: "); console.write_hex(stats.root_physical); console.write_line("");
    console.write_line("PAGE WALK: 4-LEVEL X86_64 (4 KIB / 2 MIB / 1 GIB LEAVES)");
    console.write_line("MANAGED PHYSICAL RANGE: BELOW 4 GIB | SUPERVISOR MAPPINGS ONLY");
    console.write_line(if stats.nx_enabled { "NX PAGE PROTECTION: ENABLED" } else { "NX PAGE PROTECTION: UNAVAILABLE" });
    console.write("MAPPED 4 KIB PAGES: "); console.write_decimal(stats.mapped_pages); console.write_line("");
    console.write("UNMAPPED 4 KIB PAGES: "); console.write_decimal(stats.unmapped_pages); console.write_line("");
    console.write("PAGE-TABLE PAGES ALLOCATED: "); console.write_decimal(stats.page_tables_allocated); console.write_line("");
    console.write("PAGE TABLE WALKS: "); console.write_decimal(stats.page_walks); console.write_line("");
    console.write_line("SCOPE: ACTIVE KERNEL ADDRESS SPACE; NO USER ADDRESS SPACES YET.");
}

fn show_scheduler_stats(console: &mut Console) {
    let stats = task::detailed_stats();
    let sync = sync::stats();
    console.write_line("XAVIEROS KERNEL THREAD SCHEDULER");
    console.write_line("POLICY: PRIORITY-AWARE ROUND ROBIN / COOPERATIVE");
    console.write_line("PRIORITY AGING: +1 EVERY 25 READY TICKS, CAPPED AT 7");
    console.write_line("TCB CAPACITY: 16 | PER-TASK STACK: 16 KIB FROM PMM");
    console.write("CURRENT TID: "); console.write_decimal(stats.current_id as u64); console.write_line("");
    console.write("TOTAL / CREATED: "); console.write_decimal(stats.total as u64); console.write(" / "); console.write_decimal(stats.created); console.write_line("");
    console.write("READY: "); console.write_decimal(stats.ready as u64); console.write(" | RUNNING: "); console.write_decimal(stats.running as u64);
    console.write(" | SLEEPING: "); console.write_decimal(stats.sleeping as u64); console.write_line("");
    console.write("BLOCKED: "); console.write_decimal(stats.blocked as u64); console.write(" | ZOMBIE: "); console.write_decimal(stats.zombie as u64);
    console.write(" | FINISHED: "); console.write_decimal(stats.finished as u64); console.write_line("");
    console.write("CONTEXT SWITCHES: "); console.write_decimal(stats.switches); console.write_line("");
    console.write("LOCK ACQUISITIONS: "); console.write_decimal(sync.acquisitions); console.write(" | CONTENDED: ");
    console.write_decimal(sync.contended_acquisitions); console.write(" | SPINS: "); console.write_decimal(sync.spin_iterations); console.write_line("");
    console.write_line("PIT WAKES SLEEPERS; IT DOES NOT PREEMPT A RUNNING THREAD.");
}

fn show_kernel_log(console: &mut Console) {
    let mut entries = [klog::LogEntry { tick: 0, level: klog::Level::Info, message: "" }; klog::CAPACITY];
    let count = klog::snapshot(&mut entries);
    console.write_line("XAVIEROS KERNEL EVENT LOG (OLDEST FIRST)");
    for entry in &entries[..count] {
        console.write("T+"); console.write_decimal(entry.tick / 100);
        console.write("S ["); console.write(entry.level.as_str()); console.write("] ");
        console.write_line(entry.message);
    }
    console.write("ENTRIES: "); console.write_decimal(count as u64);
    console.write(" | OVERWRITTEN: "); console.write_decimal(klog::dropped_count()); console.write_line("");
}

fn show_kernel_status(console: &mut Console) {
    console.write_line("XAVIEROS KERNEL STATUS");
    console.write_line("ARCHITECTURE: X86_64 | RUST NO_STD | LIMINE");
    console.write_line(if interrupts::is_initialized() { "IDT: READY" } else { "IDT: UNAVAILABLE" });
    console.write_line(if memory::is_initialized() { "PMM / HHDM: READY (BELOW 4 GIB MANAGED)" } else { "PMM / HHDM: UNAVAILABLE" });
    console.write_line(if vm::is_initialized() { "VMM: ACTIVE PAGE-TABLE WALK / SUPERVISOR MAPPING" } else { "VMM: UNAVAILABLE" });
    console.write_line(if heap::is_initialized() { "KERNEL HEAP: READY (IRQ-SAFE LOCK)" } else { "KERNEL HEAP: UNAVAILABLE" });
    console.write_line("SCHEDULER: COOPERATIVE KERNEL THREADS; PRIORITIES AND SLEEP/WAKE");
    console.write_line("SYNCHRONIZATION: IRQ-SAFE SPINLOCK; SINGLE-CORE ASSUMPTION");
    console.write_line(if diskfs::mount_status() { "DISK VFS: READY" } else { "DISK VFS: UNAVAILABLE" });
    console.write("NETWORK: "); console.write_line(net::status_text());
    console.write("INTERRUPTS: "); console.write_line(interrupts::interrupt_mode_name());
    console.write_line(if apic::is_active() { "ACPI / MADT / XAPIC / IOAPIC: ACTIVE (PIT + KEYBOARD ROUTED)" } else { "APIC: UNAVAILABLE; PIC FALLBACK" });
    console.write_line("VIRTIO NETWORK: POLLED RX/TX; NO DEVICE IRQ / OFFLOAD / MULTIQUEUE");
    console.write_line("DEFERRED I/O: COOPERATIVE IDLE-PATH QUEUE");
    console.write_line(if pci::is_initialized() { "PCI BUS MANAGER: READY" } else { "PCI BUS MANAGER: UNAVAILABLE" });
    console.write_line(if virtio_blk::is_ready() { "VIRTIO BLOCK: READY" } else if ata::is_ready() { "STORAGE: ATA PIO FALLBACK" } else { "STORAGE DRIVER: UNAVAILABLE" });
    console.write_line(if graphics::is_active() { "RENDERER V3: AA + GLASS + DIRTY TILES" } else { "RENDERER V3: DIRECT FRAMEBUFFER FALLBACK" });
    console.write_line("PROCESS ISOLATION / RING 3: NOT IMPLEMENTED");
    console.write_line("SMP / APIC PREEMPTION / TLB SHOOTDOWN: NOT IMPLEMENTED");
}

fn show_pci_devices(console: &mut Console) {
    if !pci::is_initialized() {
        console.write_line("PCI BUS MANAGER IS NOT INITIALIZED.");
        return;
    }
    let stats = pci::stats();
    console.write_line("XAVIEROS PCI DEVICE MANAGER");
    console.write("DEVICES: "); console.write_decimal(stats.devices as u64);
    if stats.table_overflow { console.write(" | WARNING: TABLE CAPACITY REACHED"); }
    console.write_line("");
    pci::for_each(|device| {
        console.write("["); console.write_decimal(device.bus as u64); console.write(":");
        console.write_decimal(device.device as u64); console.write("."); console.write_decimal(device.function as u64); console.write("] ");
        console.write_hex(((device.vendor_id as u64) << 16) | device.device_id as u64);
        console.write(" CLASS "); console.write(pci::class_name(device));
        console.write(" IRQ "); console.write_decimal(device.interrupt_line as u64);
        console.write_line("");
    });
    console.write_line("PCI CONFIGURATION METHOD: MECHANISM #1 (CF8/CFC), READ-ONLY ENUMERATION.");
}

fn show_driver_status(console: &mut Console) {
    console.write_line("XAVIEROS DRIVER REGISTRY V2");
    drivers::for_each(|record| {
        console.write(record.name);
        console.write(" ["); console.write(record.bus); console.write("] : ");
        console.write_line(record.state.as_str());
    });
    let stats = drivers::stats();
    console.write("REGISTERED: "); console.write_decimal(stats.count as u64);
    console.write(" | ACTIVE: "); console.write_decimal(stats.active as u64);
    console.write(" | FAILED: "); console.write_decimal(stats.failed as u64);
    console.write(" | STATE CHANGES: "); console.write_decimal(stats.transitions);
    console.write_line("");
    if pci::find_class(0x0C, 0x03, Some(0x30)).is_some() {
        console.write_line("USB XHCI: DETECTED / UNSUPPORTED IN THIS RELEASE");
    }
    console.write_line("REGISTRY IS STATIC: NO HOTPLUG, MODULE LOADER OR DRIVER UNLOAD.");
}

fn show_graphics_info(console: &mut Console) {
    let stats = graphics::stats();
    console.write_line("XAVIEROS RENDERER V3");
    console.write_line(if stats.active { "MODE: SOFTWARE BACKBUFFER + DIRTY-TILE PRESENT" } else { "MODE: DIRECT FRAMEBUFFER FALLBACK" });
    console.write("DISPLAY: "); console.write_decimal(stats.width as u64); console.write(" X ");
    console.write_decimal(stats.height as u64); console.write_line("");
    console.write("TILE SIZE: "); console.write_decimal(graphics::TILE_SIZE as u64); console.write_line(" X 32 PIXELS");
    console.write("PRESENTED FRAMES: "); console.write_decimal(stats.frames); console.write_line("");
    console.write("PRESENTED TILES: "); console.write_decimal(stats.tiles_presented); console.write_line("");
    console.write("PRESENTED PIXELS: "); console.write_decimal(stats.pixels_presented); console.write_line("");
    console.write_line("COMPOSITION ORDER: WALLPAPER / DESKTOP / WINDOWS / OVERLAYS / CURSOR");
    console.write_line("NO GPU ACCELERATION OR VBLANK PAGE FLIP.");
}

fn show_irq(console: &mut Console) {
    console.write_line("XAVIEROS HARDWARE INTERRUPTS");
    console.write("MODE: "); console.write_line(interrupts::interrupt_mode_name());
    console.write_line(if interrupts::hardware_is_initialized() { "PIT: READY (100 HZ LEGACY TIMER SOURCE)" } else { "PIT: NOT INITIALIZED" });
    console.write_line(if interrupts::keyboard_is_initialized() { "PS/2 KEYBOARD IRQ1: ENABLED" } else { "PS/2 KEYBOARD IRQ1: MASKED / SETUP FAILED" });
    console.write("PIT TICKS: "); console.write_decimal(interrupts::timer_ticks()); console.write_line("");
    console.write("DROPPED KEYBOARD SCANCODES: "); console.write_decimal(interrupts::keyboard_dropped_scancodes()); console.write_line("");
    if apic::is_active() { show_irq_stats(console); }
}

fn show_apic_info(console: &mut Console) {
    let stats = apic::stats();
    console.write_line("XAVIEROS ACPI / APIC STATUS");
    console.write("INTERRUPT MODE: "); console.write_line(interrupts::interrupt_mode_name());
    if stats.active {
        console.write("LOCAL APIC ID: "); console.write_decimal(stats.local_apic_id as u64); console.write_line("");
        console.write("LOCAL APIC VERSION: 0x"); console.write_hex(stats.local_apic_version as u64); console.write_line("");
        console.write("IO APICS: "); console.write_decimal(stats.io_apics as u64); console.write_line("");
        console.write("PIT GSI: "); console.write_decimal(stats.timer_gsi as u64); console.write_line("");
        console.write("KEYBOARD GSI: "); console.write_decimal(stats.keyboard_gsi as u64); console.write_line("");
        console.write_line("ROUTED SOURCES: PIT IRQ0 / PS2 KEYBOARD IRQ1 ONLY");
        console.write_line("LOCAL APIC TIMER IS MASKED; PIT REMAINS THE TIME SOURCE.");
    } else {
        console.write_line("ACPI MADT / XAPIC ROUTING IS NOT ACTIVE; LEGACY PIC FALLBACK IS IN USE.");
    }
    console.write_line("X2APIC, MSI/MSI-X AND SMP ARE NOT ENABLED.");
}

fn show_irq_stats(console: &mut Console) {
    let stats = apic::stats();
    console.write_line("XAVIEROS INTERRUPT COUNTERS");
    console.write("INTERRUPT MODE: "); console.write_line(interrupts::interrupt_mode_name());
    console.write("PIT TICKS: "); console.write_decimal(interrupts::timer_ticks()); console.write_line("");
    console.write("IOAPIC PIT ROUTE: ");
    if stats.active { console.write_decimal(stats.timer_interrupts); } else { console.write("N/A (PIC MODE)"); }
    console.write_line("");
    console.write("KEYBOARD IOAPIC ROUTE: ");
    if stats.active { console.write_decimal(stats.keyboard_interrupts); } else { console.write("N/A (PIC MODE)"); }
    console.write_line("");
    console.write("DROPPED KEYBOARD SCANCODES: "); console.write_decimal(interrupts::keyboard_dropped_scancodes()); console.write_line("");
}

fn show_async_io_stats(console: &mut Console) {
    let stats = async_io::stats();
    console.write_line("XAVIEROS DEFERRED BLOCK I/O");
    console.write("QUEUED: "); console.write_decimal(stats.queued as u64);
    console.write(" | RUNNING: "); console.write_decimal(stats.running as u64); console.write_line("");
    console.write("SUBMITTED: "); console.write_decimal(stats.submitted);
    console.write(" | COMPLETED: "); console.write_decimal(stats.completed);
    console.write(" | FAILED: "); console.write_decimal(stats.failed); console.write_line("");
    console.write("IDLE-PATH POLLS: "); console.write_decimal(stats.poll_cycles); console.write_line("");
    console.write_line("NOTE: REQUESTS ARE DEFERRED; DEVICE TRANSACTIONS STILL USE SYNCHRONOUS POLLING.");
}

fn command_async_read(console: &mut Console, arguments: &str) {
    let Some(lba_text) = arguments.split_whitespace().next() else {
        console.write_line("USAGE: IOREAD <LBA> (READ-ONLY SECTOR TEST)"); return;
    };
    if arguments.split_whitespace().count() != 1 {
        console.write_line("USAGE: IOREAD <LBA>"); return;
    }
    let Ok(lba) = lba_text.parse::<u32>() else {
        console.write_line("LBA MUST BE A DECIMAL 32-BIT INTEGER."); return;
    };
    match async_io::submit_read(lba) {
        Ok(handle) => {
            console.write("QUEUED READ: LBA "); console.write_decimal(lba as u64);
            console.write(" | HANDLE "); console.write_decimal(handle as u64);
            console.write_line(". USE IOPOLL <HANDLE> TO COLLECT THE RESULT.");
        }
        Err(error) => { console.write("IOREAD FAILED: "); console.write_line(error); }
    }
}

fn command_async_poll(console: &mut Console, arguments: &str) {
    let Some(handle_text) = arguments.split_whitespace().next() else {
        console.write_line("USAGE: IOPOLL <HANDLE>"); return;
    };
    if arguments.split_whitespace().count() != 1 { console.write_line("USAGE: IOPOLL <HANDLE>"); return; }
    let Ok(handle) = handle_text.parse::<u32>() else { console.write_line("HANDLE MUST BE A DECIMAL 32-BIT INTEGER."); return; };
    let mut sector = [0u8; 512];
    match async_io::take_result(handle, &mut sector) {
        Ok(false) => console.write_line("I/O REQUEST IS STILL PENDING. RETRY IOPOLL."),
        Ok(true) => {
            console.write_line("READ COMPLETED: 512 BYTES. FIRST 32 BYTES:");
            for (index, byte) in sector[..32].iter().copied().enumerate() {
                if index != 0 { console.write(" "); }
                write_hex_byte(console, byte);
            }
            console.write_line("");
        }
        Err(error) => { console.write("IOPOLL FAILED: "); console.write_line(error); }
    }
}

fn run_diagnostics(console: &mut Console, memory_summary: Option<(MemoryStats, bool)>) {
    let framebuffer_width = console.framebuffer.width;
    let framebuffer_height = console.framebuffer.height;
    console.write_line("XAVIEROS SYSTEM DIAGNOSTICS");
    console.write_line("KERNEL: RUNNING");
    console.write("FRAMEBUFFER: ");
    console.write_decimal(framebuffer_width);
    console.write(" X ");
    console.write_decimal(framebuffer_height);
    console.write_line(" @ 32 BPP");
    console.write_line("INPUT: PS/2 KEYBOARD IRQ + RING BUFFER");
    console.write("STORAGE BACKEND: "); console.write_line(ata::backend_name());
    console.write("NETWORK DRIVER: "); console.write_line(net::status_text());
    console.write_line(if diskfs::mount_status() { "XVDISKFS MOUNT: /DISK READY" } else { "XVDISKFS MOUNT: UNAVAILABLE" });
    let (task_total, task_runnable, context_switches) = task::stats();
    console.write("COOPERATIVE TASKS: "); console.write_decimal(task_total as u64);
    console.write(" | RUNNABLE: "); console.write_decimal(task_runnable as u64);
    console.write(" | SWITCHES: "); console.write_decimal(context_switches); console.write_line("");
    console.write_line(if interrupts::hardware_is_initialized() { "PIC / PIT: READY" } else { "PIC / PIT: UNAVAILABLE" });
    console.write_line("TIMER: 100 HZ PIT");
    console.write_line(if vm::is_initialized() { "VMM: READY" } else { "VMM: UNAVAILABLE" });
    console.write_line("SCHEDULER: COOPERATIVE PRIORITY ROUND-ROBIN");
    console.write_line("BOOTLOADER: LIMINE");
    console.write_line(if interrupts::is_initialized() { "IDT: READY (CPU EXCEPTIONS INSTALLED)" } else { "IDT: UNAVAILABLE" });
    console.write_line(if heap::is_initialized() { "KERNEL HEAP: READY" } else { "KERNEL HEAP: UNAVAILABLE" });
    match memory_summary {
        Some((stats, pmm_ready)) => {
            console.write_line(if stats.hhdm_offset != 0 { "HHDM: READY" } else { "HHDM: FAILED" });
            console.write_line(if pmm_ready { "PMM INIT SELF-TEST: PASS" } else { "PMM INIT SELF-TEST: FAIL" });
            if pmm_ready {
                match memory::self_test() {
                    Ok(()) => console.write_line("PMM LIVE SELF-TEST: PASS"),
                    Err(_) => console.write_line("PMM LIVE SELF-TEST: FAIL"),
                }
            } else {
                console.write_line("PMM LIVE SELF-TEST: SKIPPED (INIT TEST FAILED)");
            }
        }
        None => console.write_line("MEMORY SUBSYSTEM: UNAVAILABLE"),
    }
    console.write_line("DIAGNOSTICS COMPLETE.");
}

#[derive(Clone, Copy)]
struct CpuInfo {
    vendor: [u8; 12],
    brand: [u8; 48],
    brand_len: usize,
}

fn detect_cpu() -> CpuInfo {
    use core::arch::x86_64::__cpuid;

    let mut info = CpuInfo {
        vendor: [b' '; 12],
        brand: [b' '; 48],
        brand_len: 0,
    };

    // CPUID is available on x86_64 CPUs. The brand string, when supplied by the
    // processor or hypervisor, describes the CPU model exposed to this guest OS.
    unsafe {
        let basic = __cpuid(0);
        info.vendor[0..4].copy_from_slice(&basic.ebx.to_le_bytes());
        info.vendor[4..8].copy_from_slice(&basic.edx.to_le_bytes());
        info.vendor[8..12].copy_from_slice(&basic.ecx.to_le_bytes());

        let max_extended = __cpuid(0x8000_0000).eax;
        if max_extended >= 0x8000_0004 {
            let mut offset = 0usize;
            for leaf in 0x8000_0002..=0x8000_0004 {
                let result = __cpuid(leaf);
                for register in [result.eax, result.ebx, result.ecx, result.edx] {
                    let bytes = register.to_le_bytes();
                    info.brand[offset..offset + 4].copy_from_slice(&bytes);
                    offset += 4;
                }
            }
            info.brand_len = 48;
            while info.brand_len > 0
                && (info.brand[info.brand_len - 1] == 0 || info.brand[info.brand_len - 1] == b' ')
            {
                info.brand_len -= 1;
            }
            for byte in &mut info.brand[..info.brand_len] {
                if !byte.is_ascii_graphic() && *byte != b' ' {
                    *byte = b'?';
                }
            }
        }
    }
    info
}

fn show_sysinfo(console: &mut Console, memory_summary: Option<(MemoryStats, bool)>) {
    let cpu = detect_cpu();
    let vendor = core::str::from_utf8(&cpu.vendor).unwrap_or("UNKNOWN");
    let cpu_brand = if cpu.brand_len > 0 {
        core::str::from_utf8(&cpu.brand[..cpu.brand_len]).unwrap_or("UNKNOWN CPU")
    } else {
        "UNKNOWN CPU MODEL"
    };
    let mut current_name = [0u8; 16];
    let username = users::current_name(&mut current_name);
    let framebuffer = &console.framebuffer;
    let display_width = framebuffer.width;
    let display_height = framebuffer.height;

    console.write_line("");
    if console.max_cols >= 74 {
        sysinfo_row(console, "XX              XX", "XAVIEROS 0.2.7");
        sysinfo_row(console, " XX            XX ", "----------------");
        sysinfo_row(console, "  XX          XX  ", "OS: XAVIEROS 0.2.7");
        sysinfo_row(console, "   XX        XX   ", "KERNEL: RUST NO_STD");
        sysinfo_row(console, "    XX      XX    ", "ARCH: X86_64");
        sysinfo_row(console, "     XX    XX     ", "BOOTLOADER: LIMINE");
        sysinfo_prefix(console, "      XX  XX      "); console.write("CPU VENDOR: "); console.write_line(vendor);
        sysinfo_prefix(console, "       XXXX       "); console.write("CPU: "); console.write_line(cpu_brand);
        sysinfo_prefix(console, "      XX  XX      "); console.write("USER: "); console.write(username);
        console.write(" (");
        console.write(if users::is_live() { "LIVE" } else if users::is_admin() { "ADMIN" } else { "USER" });
        console.write_line(")");
        sysinfo_prefix(console, "     XX    XX     "); console.write("UPTIME: "); write_uptime(console); console.write_line("");
        // Every logo row must end before the next row starts; otherwise DISPLAY
        // and the next logo fragment are concatenated onto the UPTIME line.
        sysinfo_prefix(console, "    XX      XX    "); console.write("DISPLAY: ");
        console.write_decimal(display_width); console.write("X"); console.write_decimal(display_height); console.write_line("");
        match memory_summary {
            Some((stats, pmm_ready)) => {
                sysinfo_prefix(console, "   XX        XX   "); console.write("RAM: ");
                console.write_decimal(stats.total_usable_bytes / (1024 * 1024)); console.write_line(" MIB USABLE");
                sysinfo_prefix(console, "  XX          XX  "); console.write("PMM FREE: ");
                console.write_decimal(memory::free_page_count() as u64); console.write_line(" PAGES");
                sysinfo_row(console, " XX            XX ", if stats.hhdm_offset != 0 { "HHDM: READY" } else { "HHDM: UNAVAILABLE" });
                sysinfo_row(console, "XX              XX", if pmm_ready { "PMM: PASS" } else { "PMM: FAILED" });
            }
            None => {
                sysinfo_row(console, "   XX        XX   ", "RAM: MEMORY MAP UNAVAILABLE");
                sysinfo_row(console, "  XX          XX  ", "PMM: UNAVAILABLE");
                sysinfo_row(console, " XX            XX ", "HHDM: UNAVAILABLE");
                sysinfo_row(console, "XX              XX", "PMM: NOT TESTED");
            }
        }
        if let Some(heap_stats) = heap::stats() {
            sysinfo_prefix(console, "                  "); console.write("HEAP: ");
            console.write_decimal((heap_stats.capacity_bytes.saturating_sub(heap_stats.free_bytes)) as u64 / 1024);
            console.write(" / "); console.write_decimal(heap_stats.capacity_bytes as u64 / 1024);
            console.write_line(" KIB USED");
        } else {
            sysinfo_row(console, "                  ", "HEAP: UNAVAILABLE");
        }
        if let Some(info) = diskfs::info() {
            sysinfo_prefix(console, "                  "); console.write("DISK: ");
            if info.mounted {
                console.write("XVDISKFS ");
                console.write_decimal((info.total_sectors as u64 * 512) / (1024 * 1024));
                console.write_line(" MIB");
            } else {
                console.write_line("UNAVAILABLE");
            }
        }
        sysinfo_row(console, "                  ", "SCHEDULER: PRIORITY COOPERATIVE");
        sysinfo_row(console, "                  ", "SHELL: XAVIER CONSOLE");
    } else {
        console.write_line("      XX  XX"); console.write_line("     XX    XX");
        console.write_line("    XX      XX"); console.write_line("   XX        XX");
        console.write_line("  XX          XX"); console.write_line(" XX            XX");
        console.write_line("XX              XX");
        console.write_line("XAVIEROS 0.2.7"); console.write_line("---------------");
        console.write_line("KERNEL: RUST NO_STD"); console.write_line("ARCH: X86_64");
        console.write_line("BOOTLOADER: LIMINE");
        console.write("USER: "); console.write_line(username);
        console.write("UPTIME: "); write_uptime(console); console.write_line("");
        console.write("DISPLAY: "); console.write_decimal(display_width); console.write("X"); console.write_decimal(display_height); console.write_line("");
        console.write("CPU VENDOR: "); console.write_line(vendor);
        console.write("CPU: ");
        let max_cpu_chars = console.max_cols.saturating_sub(5);
        console.write_line(&cpu_brand[..cpu_brand.len().min(max_cpu_chars)]);
        match memory_summary {
            Some((stats, pmm_ready)) => {
                console.write("RAM: "); console.write_decimal(stats.total_usable_bytes / (1024 * 1024)); console.write_line(" MIB USABLE");
                console.write("PMM FREE: "); console.write_decimal(memory::free_page_count() as u64); console.write_line(" PAGES");
                console.write_line(if pmm_ready { "PMM: PASS" } else { "PMM: FAILED" });
            }
            None => console.write_line("MEMORY / PMM: UNAVAILABLE"),
        }
        if let Some(heap_stats) = heap::stats() {
            console.write("HEAP FREE: "); console.write_decimal(heap_stats.free_bytes as u64 / 1024); console.write_line(" KIB");
        }
        console.write_line(if diskfs::mount_status() { "DISK: XVDISKFS READY" } else { "DISK: UNAVAILABLE" });
        console.write_line("SCHEDULER: PRIORITY COOPERATIVE");
    }
    console.write_line("");
}

fn write_uptime(console: &mut Console) {
    let total_seconds = interrupts::timer_ticks() / 100;
    let hours = total_seconds / 3600;
    let minutes = (total_seconds % 3600) / 60;
    let seconds = total_seconds % 60;
    if hours > 0 {
        console.write_decimal(hours); console.write("H ");
    }
    if hours > 0 || minutes > 0 {
        console.write_decimal(minutes); console.write("M ");
    }
    console.write_decimal(seconds); console.write("S");
}

fn show_disk_usage(console: &mut Console) {
    let Some(info) = diskfs::info() else {
        console.write_line("DF: DISK STATISTICS UNAVAILABLE.");
        return;
    };
    if !info.available || !info.mounted {
        console.write_line("DF: WRITABLE XVDISKFS IS NOT MOUNTED.");
        console.write("DETAIL: "); console.write_line(diskfs::last_error());
        return;
    }
    console.write_line("XVDISKFS SPACE USAGE (512-BYTE SECTORS)");
    console.write("TOTAL DATA: "); console.write_decimal(info.total_data_sectors as u64);
    console.write(" SECTORS / "); console.write_decimal(info.total_data_sectors as u64 * 512); console.write_line(" BYTES");
    console.write("ALLOCATED: "); console.write_decimal(info.used_sectors);
    console.write(" SECTORS / "); console.write_decimal(info.used_sectors * 512); console.write_line(" BYTES");
    console.write("FREE: "); console.write_decimal(info.free_sectors); console.write_line(" SECTORS");
    console.write("LOGICAL FILE DATA: "); console.write_decimal(info.used_bytes); console.write_line(" BYTES");
    console.write("FILES: "); console.write_decimal(info.files as u64);
    console.write(" | DIRECTORIES: "); console.write_decimal(info.directories as u64); console.write_line("");
    console.write("DIRECTORY SLOTS FREE: "); console.write_decimal(info.free_entries as u64); console.write_line("");
}

fn show_health(console: &mut Console, memory_summary: Option<(MemoryStats, bool)>) {
    console.write_line("XAVIEROS SYSTEM HEALTH");
    let mut warnings = 0usize;
    let (ram_ok, hhdm_ok) = match memory_summary {
        Some((stats, pmm_ok)) => (pmm_ok, stats.hhdm_offset != 0),
        None => (false, false),
    };
    let rows: [(&str, bool); 11] = [
        ("IDT / EXCEPTIONS", interrupts::is_initialized()),
        ("PIC / PIT", interrupts::hardware_is_initialized()),
        ("PS/2 KEYBOARD IRQ", interrupts::keyboard_is_initialized()),
        ("PMM / HHDM", ram_ok && hhdm_ok),
        ("IRQ-SAFE SYNCHRONIZATION", sync::self_test().is_ok()),
        ("VIRTUAL MEMORY MANAGER", vm::is_initialized()),
        ("KERNEL HEAP", heap::is_initialized()),
        ("INITRAMFS", fs::info().is_ok()),
        ("WRITABLE XVDISKFS", diskfs::mount_status()),
        ("USER DATABASE", users::is_initialized()),
        ("NETWORK BACKEND", net::is_ready()),
    ];
    for (name, okay) in rows {
        console.write(name); console.write(": "); console.write_line(if okay { "READY" } else { "UNAVAILABLE / CHECK" });
        if !okay { warnings += 1; }
    }
    console.write("PASSWORD SALT RNG: ");
    if users::secure_salt_available() { console.write_line("RDRAND AVAILABLE"); }
    else { console.write_line("RDRAND UNAVAILABLE (ACCOUNT CREATE / PASSWD DISABLED)"); warnings += 1; }
    console.write("UPTIME: "); write_uptime(console); console.write_line("");
    console.write("TASKS: ");
    let (total, runnable, switches) = task::stats();
    console.write_decimal(total as u64); console.write(" TOTAL / "); console.write_decimal(runnable as u64);
    console.write(" RUNNABLE / "); console.write_decimal(switches); console.write_line(" SWITCHES");
    if warnings == 0 { console.write_line("HEALTH SUMMARY: ALL CHECKED SUBSYSTEMS READY"); }
    else { console.write("HEALTH SUMMARY: "); console.write_decimal(warnings as u64); console.write_line(" CHECK(S) NEED ATTENTION"); }
    console.write_line("NOTE: THIS IS A STATUS SUMMARY, NOT A SECURITY AUDIT.");
}

fn sysinfo_prefix(console: &mut Console, logo: &str) {
    console.write(logo);
    console.write("   ");
}

fn sysinfo_row(console: &mut Console, logo: &str, info: &str) {
    sysinfo_prefix(console, logo);
    console.write_line(info);
}

fn reboot_machine() -> ! {
    serial_write("Reboot requested by shell.\r\n");
    // The 8042 keyboard controller reset command is supported by QEMU's PC chipset.
    for _ in 0..100_000 {
        if unsafe { inb(0x64) } & 0x02 == 0 {
            unsafe { outb(0x64, 0xFE); }
            break;
        }
        core::hint::spin_loop();
    }
    halt_forever()
}

fn rgb(fb: &Framebuffer, red: u8, green: u8, blue: u8) -> u32 {
    channel(red, fb.red_mask_size, fb.red_mask_shift)
        | channel(green, fb.green_mask_size, fb.green_mask_shift)
        | channel(blue, fb.blue_mask_size, fb.blue_mask_shift)
}

fn channel(value: u8, size: u8, shift: u8) -> u32 {
    if size == 0 || size > 8 || shift >= 32 {
        return 0;
    }
    let max = (1u32 << size) - 1;
    (((value as u32 * max + 127) / 255) << shift) & (max << shift)
}

fn fill_rect_pixels(fb: &Framebuffer, x: usize, y: usize, w: usize, h: usize, color: u32, backbuffer: bool) {
    if x >= fb.width as usize || y >= fb.height as usize || w == 0 || h == 0 { return; }
    let end_x = x.saturating_add(w).min(fb.width as usize);
    let end_y = y.saturating_add(h).min(fb.height as usize);
    for py in y..end_y {
        let row = unsafe { fb.address.add(py * fb.pitch as usize) as *mut u32 };
        for px in x..end_x {
            unsafe {
                if backbuffer { row.add(px).write(color); }
                else { write_volatile(row.add(px), color); }
            }
        }
    }
}

fn fill_rect(fb: &Framebuffer, x: usize, y: usize, w: usize, h: usize, color: u32) {
    fill_rect_pixels(fb, x, y, w, h, color, graphics::is_backbuffer_view(fb));
    graphics::mark_rect(fb, x, y, w, h);
}

fn draw_text(fb: &Framebuffer, x: usize, y: usize, text: &str, scale: usize, color: u32) {
    if scale == 0 || text.is_empty() { return; }
    // A glyph consists of 5 pixels plus one spacing column. Paint glyph pixels
    // without repeatedly touching the dirty-tile map, then mark the text bounds once.
    let backbuffer = graphics::is_backbuffer_view(fb);
    for (char_index, byte) in text.bytes().enumerate() {
        let rows = glyph(byte.to_ascii_uppercase());
        for (row_index, bits) in rows.iter().enumerate() {
            for col in 0..5 {
                if bits & (1 << (4 - col)) == 0 { continue; }
                let character_column = char_index.saturating_mul(6).saturating_add(col);
                let px = x.saturating_add(character_column.saturating_mul(scale));
                let py = y.saturating_add(row_index.saturating_mul(scale));
                fill_rect_pixels(fb, px, py, scale, scale, color, backbuffer);
            }
        }
    }
    let text_width = text.len().saturating_mul(6).saturating_mul(scale);
    let text_height = 7usize.saturating_mul(scale);
    graphics::mark_rect(fb, x, y, text_width, text_height);
}

// Compact 5x7 bitmap font for the ASCII characters used by the framebuffer console.
fn glyph(c: u8) -> [u8; 7] {
    match c {
        b'A' => [14, 17, 17, 31, 17, 17, 17],
        b'B' => [30, 17, 17, 30, 17, 17, 30],
        b'C' => [14, 17, 16, 16, 16, 17, 14],
        b'D' => [30, 17, 17, 17, 17, 17, 30],
        b'E' => [31, 16, 16, 30, 16, 16, 31],
        b'F' => [31, 16, 16, 30, 16, 16, 16],
        b'G' => [14, 17, 16, 23, 17, 17, 15],
        b'H' => [17, 17, 17, 31, 17, 17, 17],
        b'I' => [14, 4, 4, 4, 4, 4, 14],
        b'J' => [7, 2, 2, 2, 2, 18, 12],
        b'K' => [17, 18, 20, 24, 20, 18, 17],
        b'L' => [16, 16, 16, 16, 16, 16, 31],
        b'M' => [17, 27, 21, 21, 17, 17, 17],
        b'N' => [17, 25, 21, 19, 17, 17, 17],
        b'O' => [14, 17, 17, 17, 17, 17, 14],
        b'P' => [30, 17, 17, 30, 16, 16, 16],
        b'Q' => [14, 17, 17, 17, 21, 18, 13],
        b'R' => [30, 17, 17, 30, 20, 18, 17],
        b'S' => [15, 16, 16, 14, 1, 1, 30],
        b'T' => [31, 4, 4, 4, 4, 4, 4],
        b'U' => [17, 17, 17, 17, 17, 17, 14],
        b'V' => [17, 17, 17, 17, 17, 10, 4],
        b'W' => [17, 17, 17, 21, 21, 21, 10],
        b'X' => [17, 17, 10, 4, 10, 17, 17],
        b'Y' => [17, 17, 10, 4, 4, 4, 4],
        b'Z' => [31, 1, 2, 4, 8, 16, 31],
        b'0' => [14, 17, 19, 21, 25, 17, 14],
        b'1' => [4, 12, 4, 4, 4, 4, 14],
        b'2' => [14, 17, 1, 2, 4, 8, 31],
        b'3' => [30, 1, 1, 14, 1, 1, 30],
        b'4' => [2, 6, 10, 18, 31, 2, 2],
        b'5' => [31, 16, 16, 30, 1, 1, 30],
        b'6' => [14, 16, 16, 30, 17, 17, 14],
        b'7' => [31, 1, 2, 4, 8, 8, 8],
        b'8' => [14, 17, 17, 14, 17, 17, 14],
        b'9' => [14, 17, 17, 15, 1, 1, 14],
        b':' => [0, 4, 4, 0, 4, 4, 0],
        b'-' => [0, 0, 0, 31, 0, 0, 0],
        b'_' => [0, 0, 0, 0, 0, 0, 31],
        b'/' => [1, 2, 2, 4, 8, 8, 16],
        b'.' => [0, 0, 0, 0, 0, 12, 12],
        b',' => [0, 0, 0, 0, 0, 4, 8],
        b'!' => [4, 4, 4, 4, 4, 0, 4],
        b'?' => [14, 17, 1, 2, 4, 0, 4],
        b'>' => [16, 8, 4, 8, 16, 0, 0],
        b'<' => [2, 4, 8, 4, 2, 0, 0],
        b'=' => [0, 31, 0, 31, 0, 0, 0],
        b'+' => [0, 4, 4, 31, 4, 4, 0],
        b'*' => [0, 21, 14, 31, 14, 21, 0],
        b'(' => [2, 4, 8, 8, 8, 4, 2],
        b')' => [8, 4, 2, 2, 2, 4, 8],
        b'[' => [14, 8, 8, 8, 8, 8, 14],
        b']' => [14, 2, 2, 2, 2, 2, 14],
        b'|' => [4, 4, 4, 4, 4, 4, 4],
        b';' => [0, 4, 4, 0, 4, 4, 8],
        b'\\' => [16, 8, 8, 4, 2, 2, 1],
        b'\'' => [4, 4, 2, 0, 0, 0, 0],
        b' ' => [0; 7],
        _ => [0; 7],
    }
}


fn decimal_text<'a>(mut value: u64, buffer: &'a mut [u8; 20]) -> &'a str {
    let mut cursor = buffer.len();
    loop {
        cursor -= 1;
        buffer[cursor] = b'0' + (value % 10) as u8;
        value /= 10;
        if value == 0 {
            break;
        }
    }
    // The buffer contains only ASCII decimal digits.
    core::str::from_utf8(&buffer[cursor..]).unwrap_or("0")
}

fn serial_write_u64(value: u64) {
    let mut buffer = [0u8; 20];
    serial_write(decimal_text(value, &mut buffer));
}

fn serial_write_u64_hex(value: u64) {
    const HEX: &[u8; 16] = b"0123456789ABCDEF";
    for shift in (0..16).rev() {
        let digit = ((value >> (shift * 4)) & 0xF) as usize;
        serial_write_byte(HEX[digit]);
    }
}

fn serial_init() {
    unsafe {
        outb(COM1 + 1, 0x00);
        outb(COM1 + 3, 0x80);
        outb(COM1, 0x01);
        outb(COM1 + 1, 0x00);
        outb(COM1 + 3, 0x03);
        outb(COM1 + 2, 0xC7);
        outb(COM1 + 4, 0x0B);
    }
}

fn serial_write(text: &str) {
    for byte in text.bytes() { serial_write_byte(byte); }
}

fn serial_write_byte(byte: u8) {
    for _ in 0..100_000 {
        if unsafe { inb(COM1 + 5) & 0x20 != 0 } {
            unsafe { outb(COM1, byte); }
            return;
        }
        core::hint::spin_loop();
    }
}

unsafe fn outb(port: u16, value: u8) {
    unsafe {
        asm!("out dx, al", in("dx") port, in("al") value,
             options(nomem, nostack, preserves_flags));
    }
}

unsafe fn inb(port: u16) -> u8 {
    let value: u8;
    unsafe {
        asm!("in al, dx", in("dx") port, out("al") value,
             options(nomem, nostack, preserves_flags));
    }
    value
}

#[panic_handler]
fn panic(_info: &PanicInfo) -> ! {
    serial_write("\r\nKERNEL PANIC\r\n");
    halt_forever()
}
