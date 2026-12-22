//! Bounded deferred block-I/O request queue.
//!
//! Callers submit a request and receive a generation-tagged handle immediately.
//! The idle path services queued work and callers collect completion later. Device
//! transactions currently use the synchronous ATA/VirtIO backend internally, so this
//! is cooperative deferred I/O rather than interrupt-driven DMA completion.

use crate::sync::SpinLock;

const REQUEST_COUNT: usize = 8;
const SECTOR_SIZE: usize = 512;
const FREE: u8 = 0;
const QUEUED: u8 = 1;
const RUNNING: u8 = 2;
const COMPLETE: u8 = 3;
const FAILED: u8 = 4;
const READ: u8 = 0;
const WRITE: u8 = 1;

#[derive(Clone, Copy)]
struct Request {
    state: u8,
    generation: u32,
    operation: u8,
    lba: u32,
    buffer: [u8; SECTOR_SIZE],
    error: Option<&'static str>,
}
impl Request {
    const EMPTY: Self = Self { state: FREE, generation: 0, operation: READ, lba: 0, buffer: [0; SECTOR_SIZE], error: None };
}

struct Queue { requests: [Request; REQUEST_COUNT], submitted: u64, completed: u64, failed: u64, polls: u64 }
impl Queue { const fn new() -> Self { Self { requests: [Request::EMPTY; REQUEST_COUNT], submitted: 0, completed: 0, failed: 0, polls: 0 } } }
static QUEUE: SpinLock<Queue> = SpinLock::new(Queue::new());

#[derive(Clone, Copy)]
pub struct IoStats { pub queued: usize, pub running: usize, pub completed: u64, pub failed: u64, pub submitted: u64, pub poll_cycles: u64 }

fn allocate(operation: u8, lba: u32, data: Option<&[u8; SECTOR_SIZE]>) -> Result<u32, &'static str> {
    if !crate::ata::is_ready() { return Err("NO BLOCK STORAGE BACKEND IS READY"); }
    let mut queue = QUEUE.lock();
    let index = queue.requests.iter().position(|request| request.state == FREE)
        .ok_or("ASYNC I/O REQUEST TABLE IS FULL; COLLECT COMPLETED HANDLES")?;
    let generation = (queue.requests[index].generation.wrapping_add(1) & 0x00FF_FFFF).max(1);
    let mut request = Request::EMPTY;
    request.state = QUEUED;
    request.generation = generation;
    request.operation = operation;
    request.lba = lba;
    if let Some(input) = data { request.buffer.copy_from_slice(input); }
    queue.requests[index] = request;
    queue.submitted = queue.submitted.saturating_add(1);
    Ok((generation << 8) | index as u32)
}

pub fn submit_read(lba: u32) -> Result<u32, &'static str> { allocate(READ, lba, None) }
pub fn submit_write(lba: u32, data: &[u8; SECTOR_SIZE]) -> Result<u32, &'static str> { allocate(WRITE, lba, Some(data)) }

/// Process at most one queued request. Safe to call from the kernel idle path only.
pub fn poll() -> bool {
    let work = {
        let mut queue = QUEUE.lock();
        queue.polls = queue.polls.saturating_add(1);
        let Some(index) = queue.requests.iter().position(|request| request.state == QUEUED) else { return false; };
        let request = &mut queue.requests[index];
        request.state = RUNNING;
        (index, request.generation, request.operation, request.lba, request.buffer)
    };
    let (index, generation, operation, lba, mut buffer) = work;
    let result = if operation == READ { crate::ata::read_sector(lba, &mut buffer) }
        else { crate::ata::write_sector(lba, &buffer) };
    let mut queue = QUEUE.lock();
    if queue.requests[index].generation != generation || queue.requests[index].state != RUNNING { return true; }
    match result {
        Ok(()) => {
            let request = &mut queue.requests[index];
            if operation == READ { request.buffer.copy_from_slice(&buffer); }
            request.error = None;
            request.state = COMPLETE;
            queue.completed = queue.completed.saturating_add(1);
        }
        Err(error) => {
            let request = &mut queue.requests[index];
            request.error = Some(error);
            request.state = FAILED;
            queue.failed = queue.failed.saturating_add(1);
        }
    }
    true
}

/// Return Ok(false) while pending, Ok(true) after copying a completed read, or an I/O error.
pub fn take_result(handle: u32, output: &mut [u8; SECTOR_SIZE]) -> Result<bool, &'static str> {
    let index = (handle & 0xFF) as usize;
    let generation = handle >> 8;
    if index >= REQUEST_COUNT || generation == 0 { return Err("ASYNC I/O HANDLE IS INVALID"); }
    let mut queue = QUEUE.lock();
    let request = &mut queue.requests[index];
    if request.generation != generation || request.state == FREE { return Err("ASYNC I/O HANDLE IS STALE"); }
    match request.state {
        QUEUED | RUNNING => Ok(false),
        COMPLETE => {
            if request.operation == READ { output.copy_from_slice(&request.buffer); }
            request.state = FREE;
            Ok(true)
        }
        FAILED => {
            let error = request.error.unwrap_or("ASYNC I/O REQUEST FAILED");
            request.state = FREE;
            Err(error)
        }
        _ => Err("ASYNC I/O REQUEST HAS AN INVALID STATE"),
    }
}

pub fn has_pending() -> bool { QUEUE.lock().requests.iter().any(|request| request.state == QUEUED) }

pub fn stats() -> IoStats {
    let queue = QUEUE.lock();
    IoStats { queued: queue.requests.iter().filter(|r| r.state == QUEUED).count(),
        running: queue.requests.iter().filter(|r| r.state == RUNNING).count(), completed: queue.completed,
        failed: queue.failed, submitted: queue.submitted, poll_cycles: queue.polls }
}

pub fn self_test() -> Result<(), &'static str> {
    let queue = QUEUE.lock();
    if queue.requests.len() != REQUEST_COUNT { return Err("ASYNC I/O TABLE CAPACITY IS INVALID"); }
    if queue.requests.iter().any(|request| request.state > FAILED) { return Err("ASYNC I/O REQUEST STATE IS INVALID"); }
    if queue.completed.saturating_add(queue.failed) > queue.submitted { return Err("ASYNC I/O COMPLETION COUNTS EXCEED SUBMISSIONS"); }
    Ok(())
}
