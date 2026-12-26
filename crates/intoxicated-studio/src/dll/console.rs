//! There is no Windows console. A program without one gets exactly these
//! failures on Windows too; standard output still works through WriteFile.

use super::fail;
use crate::api;

const WHY: u32 = 6;

api! { exports "kernel32.dll";
    [optional "there is no console"] fn GetConsoleScreenBufferInfo(_h: usize, _p: usize) -> i32 { fail(WHY) }
    [optional "there is no console"] fn SetConsoleTextAttribute(_h: usize, _a: u16) -> i32 { fail(WHY) }
    [optional "there is no console"] fn GetConsoleCursorInfo(_h: usize, _p: usize) -> i32 { fail(WHY) }
    [optional "there is no console"] fn SetConsoleCursorInfo(_h: usize, _p: usize) -> i32 { fail(WHY) }
    [optional "there is no console"] fn SetConsoleCursorPosition(_h: usize, _p: u32) -> i32 { fail(WHY) }
    [optional "there is no console"] fn FillConsoleOutputAttribute(_h: usize, _a: u16, _n: u32, _at: u32, _o: usize) -> i32 { fail(WHY) }
    [optional "there is no console"] fn FillConsoleOutputCharacterW(_h: usize, _c: u16, _n: u32, _at: u32, _o: usize) -> i32 { fail(WHY) }
    [optional "there is no console"] fn GetNumberOfConsoleInputEvents(_h: usize, _n: usize) -> i32 { fail(WHY) }
    [optional "there is no console"] fn PeekConsoleInputA(_h: usize, _p: usize, _n: u32, _o: usize) -> i32 { fail(WHY) }
    [optional "there is no console"] fn ReadConsoleInputW(_h: usize, _p: usize, _n: u32, _o: usize) -> i32 { fail(WHY) }
    [optional "there is no console"] fn WriteConsoleInputW(_h: usize, _p: usize, _n: u32, _o: usize) -> i32 { fail(WHY) }
    [optional "there is no console"] fn ReadConsoleA(_h: usize, _p: usize, _n: u32, _o: usize, _c: usize) -> i32 { fail(WHY) }
    [optional "there is no console"] fn ReadConsoleW(_h: usize, _p: usize, _n: u32, _o: usize, _c: usize) -> i32 { fail(WHY) }
    [optional "there is no console"] fn WriteConsoleA(_h: usize, _p: usize, _n: u32, _o: usize, _r: usize) -> i32 { fail(WHY) }
    [optional "there is no console"] fn WriteConsoleW(_h: usize, _p: usize, _n: u32, _o: usize, _r: usize) -> i32 { fail(WHY) }
    [full] fn GetConsoleCP() -> u32 { 65001 }
}
