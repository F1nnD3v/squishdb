//! Measurement only. `keep`: large blocks never go back to the system. `trace`: counts large blocks per call site.
use std::alloc::{GlobalAlloc, Layout, System};
const MIN: usize = 32 << 10;
fn class(size: usize) -> (usize, usize) {
    let p = usize::BITS as usize - 1 - size.leading_zeros() as usize;
    let step = (1usize << p) / 8;
    let k = (size - (1 << p)).div_ceil(step);
    ((p - 15) * 8 + k, (1 << p) + k * step)
}
#[cfg(keep)]
pub mod on {
    use super::*;
    use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
    pub static KEPT: AtomicUsize = AtomicUsize::new(0);
    static LOCK: AtomicBool = AtomicBool::new(false);
    static mut LISTS: [*mut u8; 200] = [std::ptr::null_mut(); 200];
    fn locked<T>(f: impl FnOnce() -> T) -> T {
        while LOCK.swap(true, Ordering::Acquire) { std::hint::spin_loop(); }
        let r = f();
        LOCK.store(false, Ordering::Release);
        r
    }
    pub struct Keep;
    unsafe impl GlobalAlloc for Keep {
        unsafe fn alloc(&self, l: Layout) -> *mut u8 {
            if l.size() < MIN || l.align() > 16 { return System.alloc(l); }
            let (c, size) = class(l.size());
            let p = locked(|| { let p = LISTS[c]; if !p.is_null() { LISTS[c] = *(p as *mut *mut u8); } p });
            if !p.is_null() { KEPT.fetch_sub(size, Ordering::Relaxed); return p; }
            System.alloc(Layout::from_size_align_unchecked(size, l.align()))
        }
        unsafe fn alloc_zeroed(&self, l: Layout) -> *mut u8 {
            if l.size() < MIN || l.align() > 16 { return System.alloc_zeroed(l); }
            let p = self.alloc(l);
            if !p.is_null() { p.write_bytes(0, l.size()); }
            p
        }
        unsafe fn dealloc(&self, p: *mut u8, l: Layout) {
            if l.size() < MIN || l.align() > 16 { return System.dealloc(p, l); }
            let (c, size) = class(l.size());
            KEPT.fetch_add(size, Ordering::Relaxed);
            locked(|| { *(p as *mut *mut u8) = LISTS[c]; LISTS[c] = p; });
        }
        unsafe fn realloc(&self, p: *mut u8, l: Layout, new: usize) -> *mut u8 {
            if l.align() > 16 || l.size() < MIN && new < MIN { return System.realloc(p, l, new); }
            if l.size() >= MIN && new >= MIN && class(l.size()).0 == class(new).0 { return p; }
            let nl = Layout::from_size_align_unchecked(new, l.align());
            let q = self.alloc(nl);
            if !q.is_null() { std::ptr::copy_nonoverlapping(p, q, l.size().min(new)); self.dealloc(p, l); }
            q
        }
    }
    #[global_allocator]
    static A: Keep = Keep;
    #[no_mangle]
    pub extern "C" fn squishdb_kept() -> usize { KEPT.load(Ordering::Relaxed) }
}
#[cfg(trace)]
pub mod on {
    use super::*;
    use std::{cell::Cell, collections::BTreeMap, sync::Mutex};
    thread_local! { static BUSY: Cell<bool> = const { Cell::new(false) }; }
    static SEEN: Mutex<BTreeMap<String, (usize, usize)>> = Mutex::new(BTreeMap::new());
    fn note(size: usize) {
        if size < MIN || BUSY.try_with(|b| b.replace(true)).unwrap_or(true) { return; }
        let t = std::backtrace::Backtrace::force_capture().to_string();
        let lines: Vec<&str> = t.lines().collect();
        let mut at = Vec::new();
        for w in lines.windows(2) {
            if w[1].trim().starts_with("at ") && w[1].contains("src/") && !w[1].contains("keep.rs") && !w[1].contains("/rustc/") {
                let name = w[0].split_once(": ").map_or(w[0], |x| x.1).trim().replace("squishdb::", "");
                let line = w[1].rsplit('/').next().unwrap_or("");
                at.push(format!("{} ({})", name.chars().take(70).collect::<String>(), line.rsplit_once(':').map_or(line, |x| x.0)));
            }
        }
        at.truncate(4);
        let mut seen = SEEN.lock().unwrap();
        let e = seen.entry(at.join(" < ")).or_default();
        e.0 += 1; e.1 += size;
        drop(seen);
        BUSY.with(|b| b.set(false));
    }
    pub struct Trace;
    unsafe impl GlobalAlloc for Trace {
        unsafe fn alloc(&self, l: Layout) -> *mut u8 { note(l.size()); System.alloc(l) }
        unsafe fn alloc_zeroed(&self, l: Layout) -> *mut u8 { note(l.size()); System.alloc_zeroed(l) }
        unsafe fn dealloc(&self, p: *mut u8, l: Layout) { System.dealloc(p, l) }
        unsafe fn realloc(&self, p: *mut u8, l: Layout, new: usize) -> *mut u8 { if new > l.size() { note(new); } System.realloc(p, l, new) }
    }
    #[global_allocator]
    static A: Trace = Trace;
    /// Prints the counts to stderr and clears them.
    #[no_mangle]
    pub extern "C" fn squishdb_trace(print: i32) {
        BUSY.with(|b| b.set(true));
        let seen = std::mem::take(&mut *SEEN.lock().unwrap());
        let mut v: Vec<_> = seen.into_iter().collect();
        v.sort_by_key(|x| std::cmp::Reverse(x.1 .1));
        if print != 0 { for (at, (n, bytes)) in v.iter().take(12) { eprintln!("  {:8.2} MiB {n:5}x {at}", *bytes as f64 / 1048576.0); } }
        BUSY.with(|b| b.set(false));
    }
}
