//! Stands in for the shader menu (`menu.rs`) in a client built without the
//! visual effects: there is nothing for it to change, and Delete goes to
//! Roblox.

pub fn load() {}

pub(crate) fn forced() -> bool {
    false
}

pub(crate) fn active() -> bool {
    false
}

pub(crate) fn is_open() -> bool {
    false
}

pub(crate) fn on_frame() -> bool {
    false
}

pub(crate) fn intercept(_down: bool, _keysym: u64, _x_state: u32, _box_focused: bool) -> bool {
    false
}

pub(crate) fn focus_changed() {}

pub(crate) fn motion(_x: f32, _y: f32, _window: (i32, i32), _game_holds: bool) -> bool {
    false
}

pub(crate) fn button(_button: u32, _down: bool, _x: f32, _y: f32, _window: (i32, i32)) -> bool {
    false
}

pub(crate) fn wheel(_x: f32, _y: f32, _detents: f32, _window: (i32, i32)) -> bool {
    false
}

pub(crate) fn over_panel() -> bool {
    false
}

pub(crate) fn tick() {}

pub fn control(_args: &[&str]) -> Result<String, String> {
    Err("not built: this client was built without visual effects".into())
}

pub(crate) mod overlay {
    use std::ffi::c_void;

    pub(crate) fn present(_queue: *mut c_void, info: *const c_void, forward: impl FnOnce(*const c_void) -> i32) -> i32 {
        forward(info)
    }

    pub(crate) fn swapchain_destroying(_swapchain: u64) {}

    pub(crate) fn device_destroying(_device: *mut c_void) {}
}
