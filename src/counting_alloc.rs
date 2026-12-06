use std::alloc::{GlobalAlloc, Layout, System};
use std::cell::Cell;

thread_local! {
    static LIVE: Cell<isize> = const { Cell::new(0) };
    static PEAK: Cell<isize> = const { Cell::new(0) };
}

pub fn peak_bytes() -> isize {
    PEAK.with(|c| c.get())
}

pub fn reset_peak() {
    PEAK.with(|p| p.set(live_bytes()));
}

pub fn live_bytes() -> isize {
    LIVE.with(|c| c.get())
}

fn add(delta: isize) {
    let live = LIVE.with(|c| {
        c.set(c.get() + delta);
        c.get()
    });
    PEAK.with(|p| {
        if live > p.get() {
            p.set(live);
        }
    });
}

pub struct CountingAlloc;

unsafe impl GlobalAlloc for CountingAlloc {
    unsafe fn alloc(&self, layout: Layout) -> *mut u8 {
        let ptr = unsafe { System.alloc(layout) };
        if !ptr.is_null() {
            add(layout.size() as isize);
        }
        ptr
    }

    unsafe fn dealloc(&self, ptr: *mut u8, layout: Layout) {
        unsafe { System.dealloc(ptr, layout) };
        add(-(layout.size() as isize));
    }

    unsafe fn realloc(&self, ptr: *mut u8, layout: Layout, new_size: usize) -> *mut u8 {
        let new_ptr = unsafe { System.realloc(ptr, layout, new_size) };
        if !new_ptr.is_null() {
            add(new_size as isize - layout.size() as isize);
        }
        new_ptr
    }
}