# Changelog

## 0.2.7 — Renderer V3 & Heap Hardening Update

### Added
- Added Renderer V3 software-graphics primitives: 4×4 coverage antialiasing for rounded rectangles and circles, native-framebuffer alpha blending, and a bounded separable box blur for translucent glass-inspired UI surfaces.
- Added restrained backdrop blur and translucent rim/highlight layers to application windows, Dock, and the system menu. The blur reads and writes only the RAM backbuffer and caps its radius at six pixels.
- Added renderer self-tests for antialiased edge coverage, solid rounded-rectangle interiors, and alpha-blend channel values.
- Added allocation headers with allocation-start, allocation-size, payload-address, and integrity-cookie fields to the kernel heap.
- Added bounded free-list traversal and range/alignment/order checks to allocation, deallocation, and heap statistics. The heap self-test now probes misaligned deallocation and duplicate-free rejection.

### Fixed and improved
- Moved the renderer's blur work buffers into statically allocated scratch storage instead of placing multi-kilobyte arrays on a kernel-thread stack.
- Optimized rounded-rectangle antialiasing so full interior pixels skip the 4×4 coverage loop; only corner regions require subpixel sampling.
- Prevented blur from reading arbitrary physical/MMIO framebuffers: `blur_rect` accepts only active RAM-backbuffer views and clips work to the framebuffer dimensions.
- Kept the existing 32×32 dirty-tile presentation path, volatile physical-framebuffer writes, 0.2.6 DHCP-after-first-frame startup ordering, and 1360×768 VBE-compatible resolution profile.
- Updated release metadata, kernel version strings, rootfs banner, and both README files for 0.2.7 while preserving the escaped `Pre--release` Shields badge segment.

### Limitations
- Renderer V3 is still a CPU software renderer. It does not provide GPU acceleration, independent retained layer surfaces, hardware page flipping, vblank synchronization, or a full scene graph.
- Text still uses the existing compact bitmap glyph renderer; the text is not resolution-independent or fully antialiased. A scalable font rasterizer is deferred to a later release.
- Backdrop blur is a bounded box blur over the RAM backbuffer, not a physically based glass shader. It is unavailable on the direct-framebuffer fallback path and can add CPU cost on large surfaces.
- The kernel heap cookie is an integrity check for accidental metadata damage, not cryptographic protection. Arbitrary writes from kernel code can still corrupt allocator state or unrelated memory.
- The heap and renderer remain designed for the current single-core desktop path. The shared blur scratch buffer is not a per-CPU buffer and is not safe for concurrent renderer calls; SMP support is not claimed.
- Ring 3 process isolation, memory-safe driver isolation, preemptive scheduling, guard pages, heap quarantine, SMP, and crash-safe/journaled storage remain future work.
- Host-side tests and Python syntax checks do not prove Rust compilation or QEMU runtime. A local `cargo build`/ISO build and QEMU visual test are still required.

## 0.2.6 — Networking & Interrupts Update

### Added
- Added a modern VirtIO 1.x PCI Network driver with one polled RX/TX split-queue pair, MAC address discovery, optional link-status reporting, bounded frame sizes, and a transport-neutral Ethernet API integrated with the existing IPv4 stack. Intel E1000 remains the fallback.
- Added ACPI RSDP discovery through Limine and bounded RSDT/XSDT + MADT parsing with checksums and entry validation. Added single-core xAPIC / I/O APIC routing for PIT IRQ0 and PS/2 keyboard IRQ1, including ACPI interrupt-source overrides and legacy PIC fallback.
- Added a static driver registry with explicit DISCOVERED, INITIALIZING, ACTIVE, FAILED and UNSUPPORTED states, surfaced through `DRIVERS` and Device Manager.
- Added a bounded deferred block-I/O request queue with generation-tagged handles, idle-path servicing, and `IOREAD`, `IOPOLL` and `IOSTAT` diagnostics.
- Added desktop Network Monitor (`M`) and Interrupt Monitor (`I`) panels with live link, MAC/IP, packet, PIT, keyboard and APIC-routing statistics.

### Build fixes
- Fixed ACPI RSDP-length and RSDT-entry cast syntax so the unsafe volatile reads are parenthesized before integer casts.
- Fixed VirtIO Network link-status MMIO pointer conversions and supplied the RX queue ID to the 16-bit queue-notification write.
- Fixed the early ACPI page fault by requesting Limine base revision 4, validating the revision actually selected by the bootloader, and consuming the already-HHDM-translated RSDP pointer without applying the offset twice. If revision 4 is unavailable, APIC setup now exits cleanly and keeps the legacy PIC path.

### Display compatibility fix
- Replaced the 1366×768 boot and Settings profile with 1360×768. QEMU/Bochs VBE requires an 8-pixel-aligned horizontal resolution, which 1366 does not satisfy.
- Added a preflight guard so invalid VBE dimensions are rejected before device registers or framebuffer mappings are changed.
- Added serial startup diagnostics for the actual Limine framebuffer width, height, colour depth, pitch and memory model.

### Startup sequence fix
- Deferred the synchronous DHCP lease request until after the first desktop frame is presented. The previous boot path waited for DHCP before enabling interrupts even though the timeout depends on PIT ticks, which could leave QEMU on a black screen before the graphical Login Manager appeared.
- Added a host-side regression test that checks DHCP is not called before first paint and that the deferred request runs after the desktop has enabled interrupts.

### Improved
- Network initialization now prefers modern VirtIO Network and falls back to the shared-PCI E1000 driver. QEMU defaults to VirtIO Network; `--e1000-net` selects E1000.
- APIC initialization validates required GSI routes before enabling local APIC operation, checks I/O APIC ranges and redirect-table selector bounds, programs required entries masked before unmasking, and preserves unrelated IMCR bits.
- Driver status now distinguishes the active backend from a detected but unused fallback and from unsupported hardware.
- Network and interrupt monitors refresh their own application windows without forcing a full desktop repaint. The Dock switches to compact cells at narrower framebuffer widths to fit the nine applications.

### Limitations
- VirtIO Network uses a single polled RX/TX pair. Checksum/TSO offload, merged receive buffers, multiqueue, control virtqueue, interrupt-driven packet completion and recovery after a queue fault are not implemented.
- APIC support is single-core xAPIC + I/O APIC only and routes PIT IRQ0 and PS/2 keyboard IRQ1. The Local APIC timer remains masked; x2APIC, MSI/MSI-X, NMI routing, SMP and inter-processor interrupts are not implemented. The legacy PIC remains the fallback.
- The driver registry is static: no dynamic modules, hotplug, driver unload or general bus binding framework.
- Deferred block I/O provides queued handles and idle-path service, but the underlying storage transaction is still synchronous polling. It does not yet integrate scheduler blocking/wakeup or interrupt-driven DMA completion.
- USB xHCI, VirtIO-GPU, Ring 3 processes, isolated address spaces and SMP remain future work. Host-side tests do not prove Rust compilation or QEMU runtime; run the Windows build and QEMU checks before publishing.

## 0.2.5 — Graphics & Hardware Update

- Fixed a Rust compile error in VirtIO Block initialization by binding the parsed notification multiplier before validating and using it.
### Added
- Added Renderer V2 with a statically allocated 32-bit RAM backbuffer (up to 1366×768), 32×32 dirty tiles, dirty-region presentation to the Limine framebuffer, and `GFXINFO` / `GFXTEST` diagnostics.
- Added a shared PCI configuration-mechanism #1 enumerator with a 128-device inventory, hexadecimal BDF/vendor/device IDs, class/IRQ details, read-only assigned-BAR inspection, and `PCI` / `DEVICES` / `DRIVERS` commands.
- Added a pageable desktop Device Manager app (Dock entry and `D` shortcut) showing PCI inventory plus active storage and network driver state.
- Refactored the E1000 probe to use the shared PCI inventory instead of performing its own enumeration.
- Added a modern VirtIO 1.x PCI Block driver using one polled split virtqueue for synchronous 512-byte sector reads and writes. The storage facade prefers VirtIO Block and keeps ATA PIO as a fallback.
- Updated the QEMU launcher to attach the persistent disk through modern `virtio-blk-pci` by default; `--ata-disk` selects the legacy IDE/ATA fallback without changing the disk image.

### Improved
- Backbuffer drawing uses ordinary RAM loads/stores for cacheable pixel memory; only dirty tiles are copied to the physical framebuffer using volatile writes. Text rendering batches dirty-tile marking once per string, and dirty rectangles are clipped to sub-framebuffer bounds.
- PCI capability parsing validates DWORD alignment, range, lengths, loops, and list termination before reading VirtIO MMIO descriptors. VirtIO Block also validates the notification offset alignment, the zero-or-even-power-of-two multiplier, and the device-config alignment before mapping registers.
- Cursor and saved-overlay restoration now mark their affected regions, ensuring they are presented by Renderer V2 rather than remaining only in RAM.
- `SELFTEST` now includes PCI inventory, Renderer V2, and the active storage backend checks.

### Limitations
- Renderer V2 is a CPU software backbuffer with tile presentation. It has logical painter-order layers, but no independent retained layer surfaces, GPU acceleration, hardware page flipping, or vblank synchronization.
- PCI discovery uses legacy configuration mechanism #1 and stores at most 128 devices. Bridge setup, PCIe extended capabilities, MSI/MSI-X, and hotplug are not implemented.
- VirtIO Block supports only modern PCI transport, one polled split virtqueue, synchronous 512-byte requests, and DMA memory below 4 GiB. Interrupt-driven I/O, multiqueue, packed rings, flush/discard, and recovery after a queue timeout are not implemented.
- VirtIO Network, APIC/IOAPIC operation, USB xHCI, and VirtIO-GPU are not implemented in this release. A detected device is not the same as an active driver.
- Rust compilation and QEMU runtime still require local validation; host-side tests do not prove boot or hardware behavior.

## 0.2.4 — Kernel Foundations

### Added
- Added an IRQ-safe generic `SpinLock` that saves/restores the local interrupt-enable state and records lock contention statistics.
- Protected kernel heap free-list metadata and PMM bitmap allocation/free operations with the shared synchronization primitive.
- Reworked the cooperative scheduler around 16 TCB slots, dynamically PMM-allocated 16 KiB kernel-thread stacks, priorities 0–7 with round-robin selection and aging for long-waiting tasks, runtime task creation, sleep/wake, block, zombie/finished states, and safe stack reclamation from the host context.
- Added a four-level x86_64 VMM for the active kernel address space: page-table walking across 4 KiB / 2 MiB / 1 GiB leaves, supervisor 4 KiB map/unmap operations, local TLB invalidation, NX enablement when supported by the CPU, and explicit rejection of unsupported five-level paging or permission widening.
- Added an allocation-free 64-entry kernel event log and `KLOG`, `SCHEDSTAT`, `VMSTAT`, `VMTEST`, `KERNEL`, and `TASKRUN` diagnostics.

### Fixed and improved
- PMM allocation, contiguous-run allocation, page release, and free-page accounting are now serialized and IRQ-safe on the current single-core execution model.
- Kernel heap metadata now uses the same IRQ-safe lock abstraction instead of a spin loop that could deadlock if an IRQ interrupted a lock holder. The lock self-test verifies local interrupt masking, failed nested `try_lock`, and restoration of the previous interrupt state.
- Scheduler task stacks are returned to PMM only after control has switched back to the host stack.
- Terminal `CLEAR` now marks the display for a full repaint after resetting the line buffer, so stale framebuffer rows are erased while ordinary output keeps incremental rendering.

### Limitations
- Scheduling remains cooperative. PIT ticks wake sleeping tasks but do not preempt CPU-bound kernel threads; the context switch does not save a separate FPU/SIMD context.
- The VMM operates on the active Limine address space and supports supervisor mappings only; it does not yet create isolated Ring 3 address spaces. Mapping APIs reject requests that would widen permissions inherited from existing parent entries.
- The PMM still manages physical memory below 4 GiB. Page-table pages created by VMM are retained after unmap; reclamation and SMP TLB shootdowns are not implemented.
- The TCB table is currently limited to 16 slots. Each task stack is 16 KiB of physically contiguous memory without a guard page or stack-overflow detector. Aging raises the effective priority of READY tasks, but cooperative CPU-bound tasks can still stall the system if they never yield.
- The kernel remains single-core in practice; IRQ-safe spinlocks are a foundation, not a claim that every subsystem is SMP-safe.

All notable XavierOS changes are documented here. Each release-kit Release Notes file describes only that release. This changelog retains the cumulative development history.

## 0.2.3 — Rendering and Responsiveness

### Fixed
- App updates now redraw the opaque application window in place instead of restoring the wallpaper before every refresh, reducing visible flashes.
- System-menu open, close, and selection changes now save/restore only the menu overlay area. Opening Terminal from the system menu restores the underlying desktop before saving the Terminal window background.
- Clock changes refresh only the clock text and top-bar time once per displayed minute; the Network panel is no longer repainted by the periodic clock tick.
- Terminal command output is appended by drawing only changed text rows. A full Terminal redraw is retained when the visible viewport actually scrolls or the bounded line history rolls over.

### Improved
- Wallpaper scaling keeps fixed-point bilinear interpolation while reusing precomputed framebuffer channel lookup tables and incrementally advancing source coordinates.
- Opaque custom cursor pixels skip destination reads and alpha-blending calculations.
- Dock selection is updated locally when an app is selected, without repainting the wallpaper.

### Verification
- Host-side Python tests cover packaging helpers and source-level rendering invariants. They do not compile the Rust kernel or prove QEMU runtime behavior; Rust compilation and visual flicker checks still require a local QEMU run.

## 0.2.2 — Session and Power Actions Fix

- Log Out now ends the current account session and returns to Login Manager with a visible signed-out notice; Switch User uses the same account picker with a distinct notice.
- The QEMU launcher no longer passes `-no-shutdown`, allowing the emulator to exit when XavierOS sends its ACPI poweroff request.
- Fixed first-run account setup keyboard input by enabling IRQ0/IRQ1 before entering the graphical Login Manager.
- Added the custom mouse pointer to first-run setup, account selection, password sign-in, and session lock screens, plus a visible insertion caret in first-run text fields.
- 70 host-side Python tests pass after extracting the updated source archive. They cover source-level invariants and build/package helpers; they do not compile Rust or prove GUI runtime behavior. Rust compilation and QEMU interaction still require local verification before publication.

## 0.2.2 — Accounts & Sessions Update

### Added
- Added a framebuffer Login Manager at startup, with a first-run wizard for the initial administrator account and password confirmation.
- Added an account picker with password-masked sign-in and an explicit passwordless `LIVE-USER` guest option.
- Added system-menu actions for Lock Screen, Switch User, and Log Out. Lock Screen verifies the current account password before resuming the same session.
- Added a password verification path for unlocking a locked session and retained the existing account database format.
- Restricted the passwordless guest session to `/DISK/HOME/live` for writable-disk paths enforced by the shell-level path checks.

### Limitations
- Login Manager controls are keyboard-driven; mouse-click account selection is not implemented yet.
- Account checks and file-path checks execute in ring 0 and are not real user-mode isolation. Applications and shell commands remain kernel code.
- Rust compilation and QEMU runtime behavior still require local verification; the packaging environment has no Rust toolchain or QEMU.

## 0.2.1 — Files interaction fix and Quick Access

### Fixed
- Added a dedicated **BACK** action backed by an eight-step in-session folder history; `Backspace` and `B` provide keyboard equivalents. `UP` and `Escape` continue to navigate to the parent directory.
- Added small hit-target tolerance to compact toolbar controls to make PS/2 mouse interaction less finicky.
- Made Files status feedback visible independently of the currently selected file preview, so errors such as “writes require /DISK” are no longer hidden behind a selected item.
- Added clear feedback for Previous/Next when the current directory has no additional pages.

### Added
- Added a session-pinned Favorite folder: use **PIN** (or `P`) in the current directory and **FAVORITE** in the sidebar (or `V`) to jump back to it.
- Added tests covering visible button labels, Back/history routing, Favorite pin/open actions, and visible status feedback.

### Limitations
- The folder history and favorite are in-memory for the current Files session and are not persistent across reboot.
- Writable create/delete actions remain limited to `/DISK`; embedded root files are read-only.
- Rust compilation and QEMU runtime behavior must be confirmed locally because those tools are unavailable in the packaging environment.

## 0.2.0 — Desktop and File Manager Update

### Added
- Navigable Files application with folder navigation, paging, text preview, create-folder, create-empty-file, and delete-selected-file actions under writable `/DISK`.
- Clickable Files sidebar (Home, Disk, System), path bar, action buttons, and keyboard controls.
- Network diagnostics actions for gateway and DNS checks, transmission/reception frame counters, Clock controls for NTP synchronization and timezone offset/save, and About tabs for overview/kernel/license.
- Expanded release-wide documentation including every beta milestone.

### Fixed and improved
- Window underlay is saved before drawing a window and restored on close, replacing the previous full-screen wallpaper repaint that could look like a bottom-to-top printer scan.
- Changes inside an open app redraw its window area rather than the whole desktop, except when the framebuffer dimensions actually change.
- Wallpaper source is 1470×904 generated from the original user-provided image with Lanczos resizing and a restrained unsharp mask; the kernel uses bilinear cover interpolation. This smooths scaling but cannot recreate detail absent from the original image.
- App close via Escape, title-bar close controls, and Terminal return path restore the window underlay.

### Limitations
- Files preview is bounded, does not edit file contents, and only supports create/delete operations in the writable disk mount.
- GUI apps run in kernel space; there is no isolated user-mode GUI process model.
- Live display mode changes depend on QEMU/Bochs VBE support. HTTPS/TLS and IPv6 are not implemented. Physical hardware is not validated.

## 0.2.0 Beta 4 — Smoother Desktop and Windowed Terminal
- Replaced nearest-neighbor wallpaper scaling with fixed-point bilinear interpolation.
- Unified Files, Network, Clock, and About panels with a common visual language.
- Rendered the existing interactive shell inside the Terminal window while retaining the current command editor, history, and completion.
- Added incremental window/cursor redraws and window close controls.

## 0.2.0 Beta 3 — Compact Cursor and Display Settings
- Reduced the custom cursor rendering size to 28×28.
- Added selectable resolution cards and apply/current controls in Settings.
- Added guarded Bochs VBE live mode switching for supported QEMU VGA configurations and handling for unsupported modes.

## 0.2.0 Beta 2 — Custom Cursor
- Integrated the transparent custom cursor image as an RGBA framebuffer resource.
- Added contrast treatment and background save/restore for cursor drawing.
- Updated build invalidation to include changes under `assets/`.

## 0.2.0 Beta 1 — First Desktop
- Added the first framebuffer desktop, wallpaper, top bar, Dock, six application launch targets, and polled PS/2 mouse support.
- Fixed initial cursor-motion flicker by avoiding a full desktop redraw for every pointer update.
- Drained PS/2 mouse packets while the shell waits for keyboard input, reducing input-controller contention.
- Added Limine display profiles for 1024×768, 1280×720, and 1366×768.

## Earlier kernel milestones
- 0.1.8: persistent config slots with checksums, safer FETCH temp-file/commit flow, path/access validation, network timeouts, and diagnostic REPORT command.
- 0.1.7: experimental TCP/HTTP improvements, FETCH safeguards, retry/counter work, and safer response handling.
- 0.1.6: experimental TCP/HTTP client, HTTPGET, FETCH foundations, NETSTAT/NETCHECK improvements, and NTP refinements.
- 0.1.5: DHCP, RTC/NTP wall clock, DATE/TIME/DATETIME/TIMEZONE commands, and compact timezone offset input.
- 0.1.4: E1000 networking, ARP/IPv4/ICMP/PING/DNS foundations, MMIO page-fault correction, and SYSINFO output formatting fix.
- 0.1.3: shell and security improvements, FSCK/DF/HEALTH diagnostics, and preserved neofetch-style pixel X logo.
- 0.1.2: persistent user accounts, password login, home directory, command history, and Tab completion.
- 0.1.0: initial public kernel release.
