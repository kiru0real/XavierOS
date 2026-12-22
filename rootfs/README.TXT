XAVIEROS 0.2.6

The desktop includes Files, Terminal, Network, Clock, Settings, About,
Device Manager, Network Monitor (M), and Interrupt Monitor (I).
Use the mouse if available, or navigate with the keyboard. Press T to open
Terminal and type DESKTOP to return to the desktop.

Kernel additions in 0.2.6: modern VirtIO Network with E1000 fallback;
ACPI MADT-based single-core xAPIC/IOAPIC routing with legacy PIC fallback;
static driver registry; bounded deferred block-I/O queue; network and
interrupt diagnostics. Network RX/TX and storage I/O remain polled.

Version: 0.2.6
License: MIT
Limitations: no SMP, preemptive scheduling, Ring 3 process isolation,
interrupt-driven network/storage completion, USB xHCI, or VirtIO-GPU.
