//! Linux test host only. No graph, compiler, instruction encoding, or fallback.
//! Only execute our own closed fixtures. Not an untrusted-code sandbox.
#![cfg(test)]
use std::ptr::{self, NonNull};

unsafe extern "C" {
    fn jrBytes(count: usize) -> usize;
    fn jrInit(ctx: *mut u64, len: usize, count: usize, image: *mut u8, cap: usize) -> usize;
    fn jrApply(ctx: *mut u64, base: u64, edits: *const Edit, n: usize) -> usize;
    fn jrIndexBytes(count: usize) -> usize;
    fn jrIndexInit(ctx: *mut u64, names: *mut u64, bytes: usize) -> usize;
    fn jrRefresh(names: *mut u64, expected: u64, src: *const u8, len: usize, reuse: usize)
    -> usize;
    fn jrLookup(names: *const u64, src: *const u8, len: usize) -> usize;
    fn jrBuild(ctx: *mut u64, expected: u64) -> usize;
    fn jrEntry(ctx: *const u64, expected: u64, id: usize) -> *const u8;
    fn mmap(addr: *mut u8, len: usize, prot: i32, flags: i32, fd: i32, off: i64) -> *mut u8;
    fn mprotect(addr: *mut u8, len: usize, prot: i32) -> i32;
    fn munmap(addr: *mut u8, len: usize) -> i32;
}

#[repr(C)]
struct Edit {
    id: usize,
    src: *const u8,
    len: usize,
}

// Form retains interior pointers (and the index points into the session).
// Keep one raw allocation for its entire lifetime, even when the owner moves.
// Do not create fresh unique slice borrows between FFI calls.
struct Storage(NonNull<[u64]>);

impl Storage {
    fn zeroed(bytes: usize) -> Self {
        assert!(bytes > 0 && bytes.is_multiple_of(8));
        let words = vec![0u64; bytes / 8].into_boxed_slice();
        Self(NonNull::new(Box::into_raw(words)).unwrap())
    }
    fn ptr(&self) -> *mut u64 {
        self.0.as_ptr().cast::<u64>()
    }
    fn get(&self, index: usize) -> u64 {
        assert!(index < self.0.len());
        // SAFETY: initialized and in bounds, with no active Form call.
        unsafe { self.ptr().add(index).read() }
    }
}

impl Drop for Storage {
    fn drop(&mut self) {
        // SAFETY: the sole owner recovers the original allocation once, after
        // the last use of any pointers saved in Form's arena and index.
        unsafe { drop(Box::from_raw(self.0.as_ptr())) }
    }
}

// Memory is never writable and executable at the same time. The host holds
// exclusive ownership. No entry pointer escapes a call, even on an edit.
struct Pilot {
    arena: Storage,
    image: NonNull<u8>,
    bytes: usize,
    executable: bool,
}

const RW: i32 = 1 | 2;
const RX: i32 = 1 | 4;
const PRIVATE_ANONYMOUS: i32 = 2 | 0x20;

impl Pilot {
    fn new(capacity: usize) -> Self {
        // SAFETY: fresh zero-filled storage, allocated once and never relocated.
        // jrBytes returns the exact byte count for a supported capacity.
        unsafe {
            let size = jrBytes(capacity);
            let arena = Storage::zeroed(size);
            let bytes = 32 * capacity;
            let raw = mmap(ptr::null_mut(), bytes, RW, PRIVATE_ANONYMOUS, -1, 0);
            assert_ne!(
                raw as usize,
                usize::MAX,
                "{}",
                std::io::Error::last_os_error()
            );
            let image = NonNull::new(raw).unwrap();
            assert_eq!(jrInit(arena.ptr(), size, capacity, raw, bytes), 0);
            Self {
                arena,
                image,
                bytes,
                executable: false,
            }
        }
    }

    fn generation(&self) -> u64 {
        self.arena.get(1)
    }
    fn pending(&self) -> u64 {
        self.arena.get(3)
    }
    fn checked(&self) -> u64 {
        self.arena.get(4)
    }
    fn shaped(&self) -> u64 {
        self.arena.get(5)
    }
    fn emitted(&self) -> u64 {
        self.arena.get(6)
    }
    fn error(&self) -> (u64, u64) {
        (self.arena.get(7), self.arena.get(8))
    }

    fn check_at(&mut self, base: u64, delta: &[(usize, Option<&str>)]) -> usize {
        let edits: Vec<_> = delta
            .iter()
            .map(|&(id, src)| Edit {
                id,
                src: src.map_or(ptr::null(), str::as_ptr),
                len: src.map_or(0, str::len),
            })
            .collect();
        // SAFETY: all borrowed text and the edit vector outlive the call.
        // No text pointers are retained, and check never writes the image.
        unsafe { jrApply(self.arena.ptr(), base, edits.as_ptr(), edits.len()) }
    }

    fn check(&mut self, delta: &[(usize, Option<&str>)]) -> usize {
        self.check_at(self.generation(), delta)
    }

    fn accept(&mut self, delta: &[(usize, Option<&str>)]) {
        let base = self.generation();
        let status = self.check(delta);
        assert_eq!(status, 0, "diagnostic at {:?}", self.error());
        assert_eq!(self.generation(), base + 1);
    }

    fn protect(&mut self, executable: bool) {
        if self.executable != executable {
            // SAFETY: this mapping is live, page aligned, and exclusively owned.
            let mode = if executable { RX } else { RW };
            let rc = unsafe { mprotect(self.image.as_ptr(), self.bytes, mode) };
            assert_eq!(rc, 0, "{}", std::io::Error::last_os_error());
            self.executable = executable;
        }
    }

    fn build_at(&mut self, expected: u64) -> usize {
        if self.pending() != 0 {
            self.protect(false);
        }
        // SAFETY: only the private image registered at init can be updated.
        let status = unsafe { jrBuild(self.arena.ptr(), expected) };
        if status == 0 {
            self.protect(true);
        }
        status
    }

    fn build(&mut self) {
        assert_eq!(self.build_at(self.generation()), 0);
        assert_eq!(self.pending(), 0);
    }

    fn code(&self) -> &[u8] {
        // SAFETY: both modes allow reads. Mutation requires exclusive access.
        unsafe { std::slice::from_raw_parts(self.image.as_ptr(), self.bytes) }
    }

    fn available(&self, generation: u64, id: usize) -> bool {
        // SAFETY: reads the valid arena and checks the index before lookup.
        !unsafe { jrEntry(self.arena.ptr(), generation, id) }.is_null()
    }

    fn run(&self, id: usize, arg: u32) -> u32 {
        assert!(self.executable && id < self.bytes / 32);
        // SAFETY: these are closed test fixtures only. We trust Form's checked
        // implementation and the backend's SysV encoding. The code remains RX
        // for the entire call and the entry must be exactly the expected slot.
        unsafe {
            let entry = jrEntry(self.arena.ptr(), self.generation(), id);
            assert_eq!(entry, self.image.as_ptr().add(id * 32));
            let f: unsafe extern "C" fn(u32) -> u32 = std::mem::transmute(entry);
            f(arg)
        }
    }
}

impl Drop for Pilot {
    fn drop(&mut self) {
        // SAFETY: single owner, same address and length returned by mmap.
        assert_eq!(unsafe { munmap(self.image.as_ptr(), self.bytes) }, 0);
    }
}

// Single-file fixture owner. Allocation, protection and FFI only. The old
// source must outlive every attempt until a replacement commits. In
// particular, never cache a pointer to the caller's temporary input.
struct FilePilot {
    p: Pilot,
    names: Storage,
    source: Option<std::rc::Rc<str>>,
}

impl FilePilot {
    fn new(capacity: usize) -> Self {
        // SAFETY: two separate fresh zero-filled allocations, with an exclusive
        // pairing and no resizing. The index is never used after arena drop.
        unsafe {
            let bytes = jrIndexBytes(capacity);
            let p = Pilot::new(capacity);
            let names = Storage::zeroed(bytes);
            assert_eq!(jrIndexInit(p.arena.ptr(), names.ptr(), bytes), 0);
            Self {
                p,
                names,
                source: None,
            }
        }
    }

    fn update(&mut self, generation: u64, src: &str, reuse: bool) -> usize {
        let next: std::rc::Rc<str> = src.into();
        // SAFETY: both the last accepted and candidate bytes remain readable
        // throughout refresh. Only committed spans survive into the next diff.
        let status = unsafe {
            jrRefresh(
                self.names.ptr(),
                generation,
                next.as_ptr(),
                next.len(),
                usize::from(reuse),
            )
        };
        if status == 0 {
            self.source = Some(next);
        }
        status
    }

    fn check_at(&mut self, generation: u64, src: &str) -> usize {
        self.update(generation, src, true)
    }

    fn rescan(&mut self, src: &str) -> usize {
        self.update(self.p.generation(), src, false)
    }

    fn check(&mut self, src: &str) -> usize {
        self.check_at(self.p.generation(), src)
    }

    // Index.prefix + Index.suffix. These bytes were compared, not skipped
    // altogether. They were excluded only from header and boundary scanning.
    fn carried_bytes(&self) -> u64 {
        self.names.get(12) + self.names.get(13)
    }

    fn id(&self, name: &str) -> Option<usize> {
        // SAFETY: lookup borrows the string and reads only the committed index.
        let id = unsafe { jrLookup(self.names.ptr(), name.as_ptr(), name.len()) };
        (id < self.p.bytes / 32).then_some(id)
    }

    fn build(&mut self) {
        self.p.build();
    }

    fn run(&self, name: &str, arg: u32) -> u32 {
        self.p.run(self.id(name).expect("unknown function"), arg)
    }
}

mod aot;
mod cases;
mod files;
mod revisions;
