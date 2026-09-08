//! Freestanding compiler memory intrinsics. Volatile byte accesses prevent
//! LLVM from replacing their implementation with recursive intrinsic calls.

use core::{
    ffi::{c_char, c_void},
    ptr,
};

// SAFETY contracts are the C compiler ABI: valid ranges of n bytes, writable
// destination, and no overlap for memcpy. memmove permits overlapping ranges.
#[unsafe(no_mangle)]
unsafe extern "C" fn memcpy(dst: *mut c_void, src: *const c_void, n: usize) -> *mut c_void {
    for i in 0..n {
        unsafe {
            ptr::write_volatile(
                dst.cast::<u8>().add(i),
                ptr::read_volatile(src.cast::<u8>().add(i)),
            )
        };
    }
    dst
}

#[unsafe(no_mangle)]
unsafe extern "C" fn memmove(dst: *mut c_void, src: *const c_void, n: usize) -> *mut c_void {
    if (dst as usize) <= (src as usize) {
        unsafe { memcpy(dst, src, n) }
    } else {
        for i in (0..n).rev() {
            unsafe {
                ptr::write_volatile(
                    dst.cast::<u8>().add(i),
                    ptr::read_volatile(src.cast::<u8>().add(i)),
                )
            };
        }
        dst
    }
}

#[unsafe(no_mangle)]
unsafe extern "C" fn memset(dst: *mut c_void, value: i32, n: usize) -> *mut c_void {
    for i in 0..n {
        unsafe { ptr::write_volatile(dst.cast::<u8>().add(i), value as u8) };
    }
    dst
}

#[unsafe(no_mangle)]
unsafe extern "C" fn memcmp(a: *const c_void, b: *const c_void, n: usize) -> i32 {
    for i in 0..n {
        let difference = unsafe {
            i32::from(ptr::read_volatile(a.cast::<u8>().add(i)))
                - i32::from(ptr::read_volatile(b.cast::<u8>().add(i)))
        };
        if difference != 0 {
            return difference;
        }
    }
    0
}

#[unsafe(no_mangle)]
unsafe extern "C" fn bcmp(a: *const c_void, b: *const c_void, n: usize) -> i32 {
    unsafe { memcmp(a, b, n) }
}

#[unsafe(no_mangle)]
unsafe extern "C" fn strlen(s: *const c_char) -> usize {
    let mut n = 0;
    while unsafe { ptr::read_volatile(s.add(n)) } != 0 {
        n += 1;
    }
    n
}

// A precompiled core may retain a DWARF reference to this symbol even with
// panic=abort. There is no unwinder; an unexpected call terminates the process.
#[unsafe(no_mangle)]
extern "C" fn rust_eh_personality() -> ! {
    super::exit(101)
}
