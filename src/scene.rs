// SPDX-License-Identifier: GPL-3.0-or-later
//! Safe wrapper around the C scenes.
//!
//! The scenes keep their state in C statics, so [`Scene::open`] works once per
//! process and `Scene` stays on the thread that opened it.

use std::ffi::{CStr, CString, c_char, c_int};
use std::marker::PhantomData;
use std::os::unix::ffi::OsStrExt;
use std::path::Path;
use std::sync::atomic::{AtomicBool, Ordering};

use anyhow::{Context, Result, bail};

#[repr(C)]
struct RawSlot {
    _opaque: [u8; 0],
}

unsafe extern "C" {
    fn gb_scene_count() -> c_int;
    fn gb_scene_name(i: c_int) -> *const c_char;
    fn gb_open(scene: c_int);
    fn gb_aim(x: f32, y: f32) -> bool;
    fn gb_pace() -> c_int;
    fn gb_slot_new(pixels: *mut u32, w: c_int, h: c_int) -> *mut RawSlot;
    fn gb_slot_free(slot: *mut RawSlot);
    fn gb_render(slot: *mut RawSlot, bounds: *mut c_int);
    fn gb_write_png(pixels: *mut u32, w: c_int, h: c_int, path: *const c_char) -> c_int;
}

/// Every scene name, in upstream's order.
pub fn names() -> Vec<&'static str> {
    // SAFETY: the count is a constant, and each name is a static ASCII string.
    unsafe {
        (0..gb_scene_count())
            .map(|i| CStr::from_ptr(gb_scene_name(i)).to_str().unwrap_or("?"))
            .collect()
    }
}

/// Changed pixels: x, y, width, height.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Bounds {
    pub x: i32,
    pub y: i32,
    pub w: i32,
    pub h: i32,
}

impl Bounds {
    pub fn is_empty(self) -> bool {
        self.w <= 0 || self.h <= 0
    }
}

/// A pixel buffer the scene draws into, with its record of what it holds.
pub struct Slot {
    raw: *mut RawSlot,
}

impl Slot {
    /// # Safety
    /// `pixels` must be valid for reads and writes of `w * h` u32 values, and
    /// must stay so until the slot is dropped.
    pub unsafe fn new(pixels: *mut u32, w: i32, h: i32) -> Result<Self> {
        // SAFETY: gb_slot_new only stores the pointer.
        let raw = unsafe { gb_slot_new(pixels, w, h) };
        if raw.is_null() {
            bail!("out of memory");
        }
        Ok(Self { raw })
    }
}

impl Drop for Slot {
    fn drop(&mut self) {
        // SAFETY: raw came from gb_slot_new and is freed once.
        unsafe { gb_slot_free(self.raw) }
    }
}

pub struct Scene {
    _not_send: PhantomData<*mut ()>,
}

impl Scene {
    pub fn open(name: &str) -> Result<Self> {
        static OPENED: AtomicBool = AtomicBool::new(false);
        let index = names()
            .iter()
            .position(|n| *n == name)
            .with_context(|| format!("no scene called {name:?}"))?;
        if OPENED.swap(true, Ordering::SeqCst) {
            bail!("a process can only open one scene");
        }
        // SAFETY: the index is in range, and the guard above makes this the
        // only call that touches the C state.
        unsafe { gb_open(index as c_int) };
        Ok(Self {
            _not_send: PhantomData,
        })
    }

    /// Point the scene at (x, y), as fractions of the output. Returns whether
    /// it still has something to draw.
    pub fn aim(&mut self, x: f32, y: f32) -> bool {
        // SAFETY: `self` proves the scene is open, on this thread.
        unsafe { gb_aim(x, y) }
    }

    pub fn pace(&self) -> std::time::Duration {
        // SAFETY: as above.
        std::time::Duration::from_micros(unsafe { gb_pace() }.max(1000) as u64)
    }

    pub fn render(&mut self, slot: &mut Slot) -> Bounds {
        let mut b = [0 as c_int; 4];
        // SAFETY: the slot's pixels are valid by Slot::new's contract.
        unsafe { gb_render(slot.raw, b.as_mut_ptr()) };
        Bounds {
            x: b[0],
            y: b[1],
            w: b[2],
            h: b[3],
        }
    }
}

/// Save a pixel buffer (w*h XRGB8888) as a PNG.
pub fn write_png(pixels: &mut [u32], w: i32, h: i32, path: &Path) -> Result<()> {
    assert_eq!(pixels.len(), w as usize * h as usize, "buffer is not w*h");
    let c = CString::new(path.as_os_str().as_bytes())?;
    // SAFETY: the buffer is w*h pixels and the path is NUL-terminated.
    if unsafe { gb_write_png(pixels.as_mut_ptr(), w, h, c.as_ptr()) } != 0 {
        bail!("could not write {}", path.display());
    }
    Ok(())
}

/// Render a scene off screen after `ticks` frames and save it as a PNG.
pub fn snapshot(name: &str, w: i32, h: i32, ticks: u32, at: (f32, f32), path: &Path) -> Result<()> {
    if !(16..=16384).contains(&w) || !(16..=16384).contains(&h) {
        bail!("size must be between 16 and 16384");
    }
    let path = CString::new(path.as_os_str().as_bytes())?;
    let mut scene = Scene::open(name)?;
    let mut pixels = vec![0u32; w as usize * h as usize];
    // SAFETY: `pixels` is the right size, is not resized, and outlives the slot.
    let mut slot = unsafe { Slot::new(pixels.as_mut_ptr(), w, h)? };
    scene.render(&mut slot);
    for _ in 0..ticks {
        scene.aim(at.0, at.1);
        scene.render(&mut slot);
    }
    drop(slot);
    // SAFETY: the buffer is w*h pixels and the path is NUL-terminated.
    if unsafe { gb_write_png(pixels.as_mut_ptr(), w, h, path.as_ptr()) } != 0 {
        bail!("could not write the PNG");
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn scene_names_are_unique_and_plain() {
        let mut all = names();
        assert!(all.len() > 50);
        assert!(all.iter().all(|n| n.bytes().all(|b| b.is_ascii_lowercase())));
        all.sort_unstable();
        let before = all.len();
        all.dedup();
        assert_eq!(before, all.len());
    }

    #[test]
    fn unknown_scene_is_an_error() {
        assert!(Scene::open("nope").is_err());
    }
}
