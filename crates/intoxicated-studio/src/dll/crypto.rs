//! bcrypt: Studio uses it only as a source of random numbers.

use super::wide;
use crate::{api, warn_once};

const RNG: usize = 0x524e_4700;

api! { exports "bcrypt.dll";
    [partial "random numbers only"] fn BCryptOpenAlgorithmProvider(out: *mut usize, id: *const u16, _imp: usize, _f: u32) -> u32 {
        let n = wide(id);
        if n != "RNG" { warn_once!("BCrypt algorithm {n} is not implemented"); return 0xc000_0225 }
        *out = RNG;
        0
    }
    [full] fn BCryptCloseAlgorithmProvider(_h: usize, _f: u32) -> u32 { 0 }
    [full] fn BCryptGenRandom(_h: usize, p: *mut u8, n: u32, _f: u32) -> u32 { libc::arc4random_buf(p.cast(), n as usize); 0 }
}

pub mod primitives {
    use crate::api;
    api! { exports "bcryptprimitives.dll";
        [full] fn ProcessPrng(p: *mut u8, n: usize) -> i32 { libc::arc4random_buf(p.cast(), n); 1 }
    }
}
