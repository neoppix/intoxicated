//! Menus. Studio and Qt draw their own; the only native one they touch is
//! the system menu, which belongs to the window manager here.

use crate::api;

api! { exports "user32.dll";
    [optional "the window manager has its own window menu"] fn GetSystemMenu(_h: usize, _r: i32) -> usize { 0 }
    [optional "there is no native menu"] fn GetMenu(_h: usize) -> usize { 0 }
    [optional "there is no native menu"] fn EnableMenuItem(_m: usize, _i: u32, _f: u32) -> i32 { -1 }
    [optional "there is no native menu"] fn DrawMenuBar(_h: usize) -> i32 { 1 }
}
