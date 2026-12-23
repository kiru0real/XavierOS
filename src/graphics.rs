//! Renderer V3: software backbuffer, tile presentation, antialiased geometry, and glass effects.
//!
//! Drawing remains CPU-rendered. UI code paints into a RAM backbuffer, using coverage-based
//! antialiasing and bounded separable backdrop blur for translucent surfaces. Dirty 32x32 tiles
//! are copied to the Limine framebuffer after a logical update. There is no GPU acceleration,
//! hardware page-flip, or vblank synchronization.

use core::ptr::{addr_of, addr_of_mut, read_volatile, write_volatile};
use core::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use crate::Framebuffer;

pub const MAX_WIDTH: usize = 1366;
pub const MAX_HEIGHT: usize = 768;
pub const TILE_SIZE: usize = 32;
const MAX_TILES_X: usize = MAX_WIDTH.div_ceil(TILE_SIZE);
const MAX_TILES_Y: usize = MAX_HEIGHT.div_ceil(TILE_SIZE);
const TILE_COUNT: usize = MAX_TILES_X * MAX_TILES_Y;
const DAMAGE_WORDS: usize = TILE_COUNT.div_ceil(64);
const PIXELS: usize = MAX_WIDTH * MAX_HEIGHT;

static mut BACKBUFFER: [u32; PIXELS] = [0; PIXELS];
// Shared scratch avoids placing multi-kilobyte blur buffers on a 16 KiB kernel-thread stack.
// The current renderer is single-core and called from the desktop context, not IRQ handlers.
static mut BLUR_ROW: [u32; MAX_WIDTH] = [0; MAX_WIDTH];
static mut BLUR_COLUMN: [u32; MAX_HEIGHT] = [0; MAX_HEIGHT];
static mut FRONT: Option<Framebuffer> = None;
static mut ACTIVE_WIDTH: usize = 0;
static mut ACTIVE_HEIGHT: usize = 0;
static mut BACK_PITCH: usize = 0;
static mut DAMAGE: [u64; DAMAGE_WORDS] = [0; DAMAGE_WORDS];
static ACTIVE: AtomicBool = AtomicBool::new(false);
static FRAME_COUNT: AtomicU64 = AtomicU64::new(0);
static PRESENTED_TILES: AtomicU64 = AtomicU64::new(0);
static PRESENTED_PIXELS: AtomicU64 = AtomicU64::new(0);

#[derive(Clone, Copy)]
pub struct GraphicsStats {
    pub active: bool,
    pub width: usize,
    pub height: usize,
    pub frames: u64,
    pub tiles_presented: u64,
    pub pixels_presented: u64,
}

/// Initialize the backbuffer after Login Manager has finished drawing directly
/// to the boot framebuffer. Returns a framebuffer descriptor targeting RAM.
pub fn initialize(front: &Framebuffer) -> Option<Framebuffer> {
    if front.bpp != 32 || front.width == 0 || front.height == 0 { return None; }
    let width = front.width as usize;
    let height = front.height as usize;
    if width > MAX_WIDTH || height > MAX_HEIGHT || front.pitch < (width * 4) as u64 { return None; }

    unsafe {
        ACTIVE.store(false, Ordering::Release);
        ACTIVE_WIDTH = width;
        ACTIVE_HEIGHT = height;
        BACK_PITCH = width * 4;
        FRONT = Some(*front);
        let back = addr_of_mut!(BACKBUFFER).cast::<u32>();
        for y in 0..height {
            let source = front.address.add(y * front.pitch as usize).cast::<u32>();
            let target = back.add(y * width);
            for x in 0..width {
                write_volatile(target.add(x), read_volatile(source.add(x)));
            }
        }
        DAMAGE = [0; DAMAGE_WORDS];
        ACTIVE.store(true, Ordering::Release);
    }
    mark_full();
    Some(backbuffer_descriptor(*front))
}

/// Get the current CPU backbuffer as a Limine-compatible framebuffer descriptor.
pub fn backbuffer_descriptor(mut descriptor: Framebuffer) -> Framebuffer {
    if !is_active() { return descriptor; }
    unsafe {
        descriptor.address = addr_of_mut!(BACKBUFFER).cast::<u8>();
        descriptor.pitch = BACK_PITCH as u64;
        descriptor
    }
}

pub fn is_active() -> bool { ACTIVE.load(Ordering::Acquire) }

/// True when a framebuffer view points into the RAM backbuffer. Drawing to this
/// region does not need volatile stores; the volatile copy happens in `present()`.
pub fn is_backbuffer_view(fb: &Framebuffer) -> bool {
    if !is_active() || fb.address.is_null()
        || fb.width == 0 || fb.height == 0
        || fb.width > usize::MAX as u64 || fb.height > usize::MAX as u64
    {
        return false;
    }
    let (base, length, pitch, active_width, active_height) = unsafe {
        (addr_of!(BACKBUFFER) as usize, PIXELS * 4, BACK_PITCH, ACTIVE_WIDTH, ACTIVE_HEIGHT)
    };
    if pitch == 0 || fb.pitch != pitch as u64 { return false; }
    let address = fb.address as usize;
    let Some(offset) = address.checked_sub(base) else { return false; };
    if offset >= length || offset % 4 != 0 { return false; }
    let origin_y = offset / pitch;
    let origin_x = (offset % pitch) / 4;
    let Some(right) = origin_x.checked_add(fb.width as usize) else { return false; };
    let Some(bottom) = origin_y.checked_add(fb.height as usize) else { return false; };
    right <= active_width && bottom <= active_height
}

pub fn frontbuffer_address() -> Option<*mut u8> {
    if !is_active() { return None; }
    unsafe { FRONT.map(|front| front.address) }
}

/// Apply a successful live VBE mode change to both front and backbuffer metadata.
pub fn reconfigure_frontbuffer(address: *mut u8, width: usize, height: usize, pitch: usize) -> Option<Framebuffer> {
    if !is_active() || address.is_null() || width == 0 || height == 0
        || width > MAX_WIDTH || height > MAX_HEIGHT || pitch < width * 4
    { return None; }
    unsafe {
        let mut front = FRONT?;
        front.address = address;
        front.width = width as u64;
        front.height = height as u64;
        front.pitch = pitch as u64;
        FRONT = Some(front);
        ACTIVE_WIDTH = width;
        ACTIVE_HEIGHT = height;
        BACK_PITCH = width * 4;
        let back = addr_of_mut!(BACKBUFFER).cast::<u32>();
        for y in 0..height {
            let source = address.add(y * pitch).cast::<u32>();
            let target = back.add(y * width);
            for x in 0..width {
                write_volatile(target.add(x), read_volatile(source.add(x)));
            }
        }
        DAMAGE = [0; DAMAGE_WORDS];
        let mut shadow = front;
        shadow.address = back.cast::<u8>();
        shadow.pitch = BACK_PITCH as u64;
        mark_full();
        Some(shadow)
    }
}

/// Mark a rectangle relative to any framebuffer view. This also supports the
/// Terminal sub-framebuffer whose base pointer begins inside the desktop backbuffer.
pub fn mark_rect(fb: &Framebuffer, x: usize, y: usize, width: usize, height: usize) {
    if !is_active() || width == 0 || height == 0 { return; }
    let (screen_width, screen_height, back_pitch, base) = unsafe {
        (ACTIVE_WIDTH, ACTIVE_HEIGHT, BACK_PITCH, addr_of!(BACKBUFFER) as usize)
    };
    let address = fb.address as usize;
    let Some(offset) = address.checked_sub(base) else { return; };
    if offset >= PIXELS * 4 || offset % 4 != 0 || fb.pitch == 0 || fb.pitch as usize != back_pitch { return; }
    let origin_y = offset / back_pitch;
    let origin_x = (offset % back_pitch) / 4;
    if origin_x >= screen_width || origin_y >= screen_height { return; }
    // Clip against the view before translating it into desktop coordinates.
    // Using min(width, view_width) without subtracting x/y can dirty tiles
    // outside a sub-framebuffer such as the Terminal window.
    let local_left = x.min(fb.width as usize);
    let local_top = y.min(fb.height as usize);
    let local_right = x.saturating_add(width).min(fb.width as usize);
    let local_bottom = y.saturating_add(height).min(fb.height as usize);
    let left = origin_x.saturating_add(local_left).min(screen_width);
    let top = origin_y.saturating_add(local_top).min(screen_height);
    let right = origin_x.saturating_add(local_right).min(screen_width);
    let bottom = origin_y.saturating_add(local_bottom).min(screen_height);
    if left >= right || top >= bottom { return; }
    mark_absolute(left, top, right - left, bottom - top, screen_width, screen_height);
}

pub fn mark_absolute(x: usize, y: usize, width: usize, height: usize, screen_width: usize, screen_height: usize) {
    if !is_active() || width == 0 || height == 0 { return; }
    let active_width = unsafe { ACTIVE_WIDTH };
    let active_height = unsafe { ACTIVE_HEIGHT };
    if screen_width != active_width || screen_height != active_height { return; }
    let left = x.min(active_width);
    let top = y.min(active_height);
    let right = x.saturating_add(width).min(active_width);
    let bottom = y.saturating_add(height).min(active_height);
    if left >= right || top >= bottom { return; }
    let first_x = left / TILE_SIZE;
    let last_x = (right - 1) / TILE_SIZE;
    let first_y = top / TILE_SIZE;
    let last_y = (bottom - 1) / TILE_SIZE;
    unsafe {
        let damage = addr_of_mut!(DAMAGE).cast::<u64>();
        for tile_y in first_y..=last_y {
            for tile_x in first_x..=last_x {
                let index = tile_y * MAX_TILES_X + tile_x;
                let word = index / 64;
                let mask = 1u64 << (index % 64);
                write_volatile(damage.add(word), read_volatile(damage.add(word)) | mask);
            }
        }
    }
}

pub fn mark_full() {
    if !is_active() { return; }
    let words = unsafe { addr_of_mut!(DAMAGE).cast::<u64>() };
    unsafe {
        for index in 0..DAMAGE_WORDS { write_volatile(words.add(index), u64::MAX); }
    }
}

/// Copy only dirty tiles from RAM into the physical framebuffer.
pub fn present() {
    if !is_active() { return; }
    unsafe {
        let Some(front) = FRONT else { return; };
        let damage_ptr = addr_of_mut!(DAMAGE).cast::<u64>();
        let back = addr_of!(BACKBUFFER).cast::<u32>();
        let width = ACTIVE_WIDTH;
        let height = ACTIVE_HEIGHT;
        let pitch = BACK_PITCH;
        let tiles_x = width.div_ceil(TILE_SIZE);
        let tiles_y = height.div_ceil(TILE_SIZE);
        let mut frame_tiles = 0u64;
        let mut frame_pixels = 0u64;
        for tile_y in 0..tiles_y {
            for tile_x in 0..tiles_x {
                let index = tile_y * MAX_TILES_X + tile_x;
                let word = index / 64;
                let mask = 1u64 << (index % 64);
                let bits = read_volatile(damage_ptr.add(word));
                if bits & mask == 0 { continue; }
                write_volatile(damage_ptr.add(word), bits & !mask);
                let x0 = tile_x * TILE_SIZE;
                let y0 = tile_y * TILE_SIZE;
                let x1 = (x0 + TILE_SIZE).min(width);
                let y1 = (y0 + TILE_SIZE).min(height);
                for y in y0..y1 {
                    let source = back.add(y * (pitch / 4) + x0);
                    let destination = front.address.add(y * front.pitch as usize).cast::<u32>().add(x0);
                    for x in 0..(x1 - x0) {
                        // Backbuffer is ordinary cacheable RAM; only the physical
                        // framebuffer destination requires a volatile store.
                        let pixel = *source.add(x);
                        write_volatile(destination.add(x), pixel);
                    }
                }
                frame_tiles += 1;
                frame_pixels += ((x1 - x0) * (y1 - y0)) as u64;
            }
        }
        if frame_tiles != 0 {
            FRAME_COUNT.fetch_add(1, Ordering::Relaxed);
            PRESENTED_TILES.fetch_add(frame_tiles, Ordering::Relaxed);
            PRESENTED_PIXELS.fetch_add(frame_pixels, Ordering::Relaxed);
        }
    }
}


/// Blend a packed framebuffer colour into one pixel using an 8-bit source alpha.
/// The helper handles both ordinary backbuffer RAM and volatile physical framebuffer writes.
fn blend_packed_pixel(
    fb: &Framebuffer,
    x: usize,
    y: usize,
    source: u32,
    alpha: u8,
    backbuffer: bool,
) {
    if alpha == 0 { return; }
    let row = unsafe { fb.address.add(y * fb.pitch as usize).cast::<u32>() };
    let pixel = unsafe { row.add(x) };
    if alpha == 255 {
        unsafe {
            if backbuffer { pixel.write(source); }
            else { write_volatile(pixel, source); }
        }
        return;
    }

    let destination = unsafe {
        if backbuffer { pixel.read() } else { read_volatile(pixel) }
    };
    let source_red = unpack_component(source, fb.red_mask_size, fb.red_mask_shift);
    let source_green = unpack_component(source, fb.green_mask_size, fb.green_mask_shift);
    let source_blue = unpack_component(source, fb.blue_mask_size, fb.blue_mask_shift);
    let destination_red = unpack_component(destination, fb.red_mask_size, fb.red_mask_shift);
    let destination_green = unpack_component(destination, fb.green_mask_size, fb.green_mask_shift);
    let destination_blue = unpack_component(destination, fb.blue_mask_size, fb.blue_mask_shift);
    let inverse = 255u16 - alpha as u16;
    let blend = |src: u8, dst: u8| {
        ((src as u16 * alpha as u16 + dst as u16 * inverse + 127) / 255) as u8
    };
    let output = crate::rgb(
        fb,
        blend(source_red, destination_red),
        blend(source_green, destination_green),
        blend(source_blue, destination_blue),
    );
    unsafe {
        if backbuffer { pixel.write(output); }
        else { write_volatile(pixel, output); }
    }
}

fn unpack_component(pixel: u32, size: u8, shift: u8) -> u8 {
    if size == 0 || size > 8 || shift >= 32 { return 0; }
    let maximum = (1u32 << size) - 1;
    let value = (pixel >> shift) & maximum;
    ((value * 255 + maximum / 2) / maximum) as u8
}

fn valid_32bpp_framebuffer(fb: &Framebuffer) -> bool {
    !fb.address.is_null()
        && fb.bpp == 32
        && fb.width > 0
        && fb.height > 0
        && fb.width <= usize::MAX as u64
        && fb.height <= usize::MAX as u64
        && fb.pitch <= usize::MAX as u64
        && fb.width.checked_mul(4).map(|minimum| fb.pitch >= minimum).unwrap_or(false)
        && (fb.pitch as usize).checked_mul(fb.height as usize).is_some()
}

/// Alpha-blend a rectangular tint. Damage is marked once for the complete rectangle.
pub fn fill_rect_alpha(fb: &Framebuffer, x: usize, y: usize, width: usize, height: usize, shade: u32, alpha: u8) {
    if alpha == 0 || width == 0 || height == 0 || !valid_32bpp_framebuffer(fb) { return; }
    let fb_width = fb.width as usize;
    let fb_height = fb.height as usize;
    let left = x.min(fb_width);
    let top = y.min(fb_height);
    let right = x.saturating_add(width).min(fb_width);
    let bottom = y.saturating_add(height).min(fb_height);
    if left >= right || top >= bottom { return; }
    let backbuffer = is_backbuffer_view(fb);
    for py in top..bottom {
        for px in left..right {
            blend_packed_pixel(fb, px, py, shade, alpha, backbuffer);
        }
    }
    mark_rect(fb, left, top, right - left, bottom - top);
}

/// Fill an antialiased rounded rectangle in the framebuffer's native RGB format.
pub fn fill_rounded_rect_aa(
    fb: &Framebuffer,
    x: usize,
    y: usize,
    width: usize,
    height: usize,
    radius: usize,
    shade: u32,
) {
    fill_rounded_rect_alpha(fb, x, y, width, height, radius, shade, 255);
}

/// Fill a rounded rectangle with uniform alpha and 4x4 coverage antialiasing.
pub fn fill_rounded_rect_alpha(
    fb: &Framebuffer,
    x: usize,
    y: usize,
    width: usize,
    height: usize,
    radius: usize,
    shade: u32,
    alpha: u8,
) {
    if alpha == 0 || width == 0 || height == 0 || !valid_32bpp_framebuffer(fb) { return; }
    let fb_width = fb.width as usize;
    let fb_height = fb.height as usize;
    let left = x.min(fb_width);
    let top = y.min(fb_height);
    let right = x.saturating_add(width).min(fb_width);
    let bottom = y.saturating_add(height).min(fb_height);
    if left >= right || top >= bottom { return; }

    // The visible framebuffer bounds are small, but cap the mathematical shape dimensions
    // before fixed-point multiplication so hostile/accidental usize values cannot overflow.
    let shape_width = width.min((MAX_WIDTH * 4).max(fb_width.saturating_add(1))) as i64;
    let shape_height = height.min((MAX_HEIGHT * 4).max(fb_height.saturating_add(1))) as i64;
    let radius = radius.min((shape_width as usize) / 2).min((shape_height as usize) / 2) as i64;
    let radius4 = radius.saturating_mul(4);
    let shape_width4 = shape_width.saturating_mul(4);
    let shape_height4 = shape_height.saturating_mul(4);
    let radius_squared = radius4.saturating_mul(radius4);
    let backbuffer = is_backbuffer_view(fb);

    for py in top..bottom {
        let local_y4 = (py - y) as i64 * 4;
        for px in left..right {
            let local_x4 = (px - x) as i64 * 4;
            let in_corner_x = local_x4 < radius4 || local_x4 >= shape_width4 - radius4;
            let in_corner_y = local_y4 < radius4 || local_y4 >= shape_height4 - radius4;
            let mut covered = 16u16;
            if radius4 > 0 && in_corner_x && in_corner_y {
                covered = 0;
                for sample_y in [2i64, 6, 10, 14] {
                    let sample_y = local_y4 + sample_y;
                    for sample_x in [2i64, 6, 10, 14] {
                        let sample_x = local_x4 + sample_x;
                        if rounded_sample_inside(
                            sample_x,
                            sample_y,
                            shape_width4,
                            shape_height4,
                            radius4,
                            radius_squared,
                        ) {
                            covered += 1;
                        }
                    }
                }
            }
            if covered == 0 { continue; }
            let effective_alpha = ((alpha as u16 * covered + 8) / 16) as u8;
            blend_packed_pixel(fb, px, py, shade, effective_alpha, backbuffer);
        }
    }
    mark_rect(fb, left, top, right - left, bottom - top);
}

fn rounded_sample_inside(
    px: i64,
    py: i64,
    width: i64,
    height: i64,
    radius: i64,
    radius_squared: i64,
) -> bool {
    if px < 0 || py < 0 || px >= width || py >= height { return false; }
    if radius <= 0 { return true; }
    let left = px < radius;
    let right = px >= width - radius;
    let top = py < radius;
    let bottom = py >= height - radius;
    if !(left || right) || !(top || bottom) { return true; }
    let center_x = if left { radius } else { width - radius };
    let center_y = if top { radius } else { height - radius };
    let dx = px - center_x;
    let dy = py - center_y;
    dx.saturating_mul(dx).saturating_add(dy.saturating_mul(dy)) <= radius_squared
}

/// Draw a 4x4 coverage-antialiased circle. Negative centers are safely clipped.
pub fn fill_circle_aa(fb: &Framebuffer, center_x: i32, center_y: i32, radius: i32, shade: u32) {
    if radius <= 0 || !valid_32bpp_framebuffer(fb) { return; }
    let radius = radius as i64;
    let cx = center_x as i64;
    let cy = center_y as i64;
    let left = (cx - radius - 1).max(0).min(fb.width as i64) as usize;
    let top = (cy - radius - 1).max(0).min(fb.height as i64) as usize;
    let right = (cx + radius + 1).max(0).min(fb.width as i64) as usize;
    let bottom = (cy + radius + 1).max(0).min(fb.height as i64) as usize;
    if left >= right || top >= bottom { return; }
    let radius4 = radius.saturating_mul(4);
    let radius_squared = radius4.saturating_mul(radius4);
    let backbuffer = is_backbuffer_view(fb);
    for y in top..bottom {
        for x in left..right {
            let local_x4 = (x as i64 - cx) * 4;
            let local_y4 = (y as i64 - cy) * 4;
            let mut covered = 0u16;
            for sy in [2i64, 6, 10, 14] {
                for sx in [2i64, 6, 10, 14] {
                    let dx = local_x4 + sx;
                    let dy = local_y4 + sy;
                    if dx.saturating_mul(dx).saturating_add(dy.saturating_mul(dy)) <= radius_squared {
                        covered += 1;
                    }
                }
            }
            if covered == 0 { continue; }
            let alpha = ((255u16 * covered + 8) / 16) as u8;
            blend_packed_pixel(fb, x, y, shade, alpha, backbuffer);
        }
    }
    mark_rect(fb, left, top, right - left, bottom - top);
}

/// Apply a bounded, separable box blur to a RAM-backbuffer rectangle.
/// The blur is deliberately restricted to the software backbuffer: it never reads from an
/// arbitrary MMIO framebuffer, and its radius is capped to keep UI redraw cost predictable.
pub fn blur_rect(fb: &Framebuffer, x: usize, y: usize, width: usize, height: usize, radius: usize) -> bool {
    if radius == 0 || !valid_32bpp_framebuffer(fb) || !is_backbuffer_view(fb) { return false; }
    let radius = radius.min(6);
    let fb_width = fb.width as usize;
    let fb_height = fb.height as usize;
    let left = x.min(fb_width);
    let top = y.min(fb_height);
    let right = x.saturating_add(width).min(fb_width);
    let bottom = y.saturating_add(height).min(fb_height);
    if left >= right || top >= bottom { return false; }
    let region_width = right - left;
    let region_height = bottom - top;
    if region_width > MAX_WIDTH || region_height > MAX_HEIGHT { return false; }

    let mut row = [0u32; MAX_WIDTH];
    // Scratch storage is global rather than stack-local: the kernel uses small task stacks.
    // Raw pointers avoid creating references to static mut storage under Rust 2024 rules.
    let row = core::ptr::addr_of_mut!(BLUR_ROW).cast::<u32>();
    for py in top..bottom {
        let source = unsafe { fb.address.add(py * fb.pitch as usize).cast::<u32>().add(left) };
        for index in 0..region_width {
            unsafe { row.add(index).write(source.add(index).read()); }
        }
        let mut sums = [0u32; 3];
        let initial_end = radius.saturating_add(1).min(region_width);
        for index in 0..initial_end {
            let channels = unpack_rgb(unsafe { row.add(index).read() }, fb);
            for channel in 0..3 { sums[channel] += channels[channel] as u32; }
        }
        for index in 0..region_width {
            let start = index.saturating_sub(radius);
            let end = index.saturating_add(radius).saturating_add(1).min(region_width);
            let count = (end - start) as u32;
            let output = crate::rgb(
                fb,
                (sums[0] / count) as u8,
                (sums[1] / count) as u8,
                (sums[2] / count) as u8,
            );
            unsafe { source.add(index).write(output); }
            if index + 1 < region_width {
                let next_start = (index + 1).saturating_sub(radius);
                let next_end = (index + 1).saturating_add(radius).saturating_add(1).min(region_width);
                if start < next_start {
                    let channels = unpack_rgb(unsafe { row.add(start).read() }, fb);
                    for channel in 0..3 { sums[channel] -= channels[channel] as u32; }
                }
                if end < next_end {
                    let channels = unpack_rgb(unsafe { row.add(end).read() }, fb);
                    for channel in 0..3 { sums[channel] += channels[channel] as u32; }
                }
            }
        }
    }

    let column = core::ptr::addr_of_mut!(BLUR_COLUMN).cast::<u32>();
    for px in left..right {
        for index in 0..region_height {
            let source = unsafe { fb.address.add((top + index) * fb.pitch as usize).cast::<u32>().add(px) };
            unsafe { column.add(index).write(source.read()); }
        }
        let mut sums = [0u32; 3];
        let initial_end = radius.saturating_add(1).min(region_height);
        for index in 0..initial_end {
            let channels = unpack_rgb(unsafe { column.add(index).read() }, fb);
            for channel in 0..3 { sums[channel] += channels[channel] as u32; }
        }
        for index in 0..region_height {
            let start = index.saturating_sub(radius);
            let end = index.saturating_add(radius).saturating_add(1).min(region_height);
            let count = (end - start) as u32;
            let output = crate::rgb(
                fb,
                (sums[0] / count) as u8,
                (sums[1] / count) as u8,
                (sums[2] / count) as u8,
            );
            let destination = unsafe { fb.address.add((top + index) * fb.pitch as usize).cast::<u32>().add(px) };
            unsafe { destination.write(output); }
            if index + 1 < region_height {
                let next_start = (index + 1).saturating_sub(radius);
                let next_end = (index + 1).saturating_add(radius).saturating_add(1).min(region_height);
                if start < next_start {
                    let channels = unpack_rgb(unsafe { column.add(start).read() }, fb);
                    for channel in 0..3 { sums[channel] -= channels[channel] as u32; }
                }
                if end < next_end {
                    let channels = unpack_rgb(unsafe { column.add(end).read() }, fb);
                    for channel in 0..3 { sums[channel] += channels[channel] as u32; }
                }
            }
        }
    }
    mark_rect(fb, left, top, region_width, region_height);
    true
}

fn unpack_rgb(pixel: u32, fb: &Framebuffer) -> [u8; 3] {
    [
        unpack_component(pixel, fb.red_mask_size, fb.red_mask_shift),
        unpack_component(pixel, fb.green_mask_size, fb.green_mask_shift),
        unpack_component(pixel, fb.blue_mask_size, fb.blue_mask_shift),
    ]
}

pub fn stats() -> GraphicsStats {
    let (width, height) = unsafe { (ACTIVE_WIDTH, ACTIVE_HEIGHT) };
    GraphicsStats {
        active: is_active(), width, height,
        frames: FRAME_COUNT.load(Ordering::Relaxed),
        tiles_presented: PRESENTED_TILES.load(Ordering::Relaxed),
        pixels_presented: PRESENTED_PIXELS.load(Ordering::Relaxed),
    }
}

pub fn self_test() -> Result<(), &'static str> {
    if !is_active() { return Err("RENDERER BACKBUFFER IS NOT ACTIVE"); }
    let (width, height, pitch, front) = unsafe { (ACTIVE_WIDTH, ACTIVE_HEIGHT, BACK_PITCH, FRONT) };
    if width == 0 || height == 0 || width > MAX_WIDTH || height > MAX_HEIGHT {
        return Err("RENDERER DIMENSIONS ARE OUT OF RANGE");
    }
    if pitch != width * 4 { return Err("BACKBUFFER PITCH DOES NOT MATCH 32-BIT WIDTH"); }
    if front.map(|value| value.address.is_null() || value.pitch < (width * 4) as u64).unwrap_or(true) {
        return Err("FRONTBUFFER METADATA IS INVALID");
    }
    let pointer = unsafe { addr_of!(BACKBUFFER) as usize };
    if pointer % 4 != 0 { return Err("BACKBUFFER IS NOT U32 ALIGNED"); }

    // Exercise coverage edges and alpha blending against ordinary RAM, independently of
    // the active physical framebuffer and without changing the displayed desktop.
    let mut probe = [0u32; 24 * 24];
    let probe_fb = Framebuffer {
        address: probe.as_mut_ptr().cast::<u8>(),
        width: 24,
        height: 24,
        pitch: 24 * 4,
        bpp: 32,
        memory_model: 1,
        red_mask_size: 8,
        red_mask_shift: 16,
        green_mask_size: 8,
        green_mask_shift: 8,
        blue_mask_size: 8,
        blue_mask_shift: 0,
        unused: [0; 7],
        edid_size: 0,
        edid: core::ptr::null_mut(),
        mode_count: 0,
        modes: core::ptr::null_mut(),
    };
    let red = crate::rgb(&probe_fb, 255, 0, 0);
    let blue = crate::rgb(&probe_fb, 0, 0, 255);
    fill_rounded_rect_aa(&probe_fb, 4, 4, 16, 16, 7, red);
    let edge = probe[4 * 24 + 4];
    let center = probe[11 * 24 + 11];
    if edge == 0 || edge == red { return Err("ANTIALIAS COVERAGE SELF-TEST FAILED"); }
    if center != red { return Err("ROUNDED RECTANGLE INTERIOR SELF-TEST FAILED"); }
    fill_rounded_rect_alpha(&probe_fb, 8, 8, 8, 8, 2, blue, 128);
    let blended = unpack_rgb(probe[11 * 24 + 11], &probe_fb);
    if blended[0] < 120 || blended[0] > 135 || blended[2] < 120 || blended[2] > 135 {
        return Err("ALPHA BLENDING SELF-TEST FAILED");
    }
    Ok(())
}
