//! Stands in for the build tools (`build.rs`) in a client built without ray
//! tracing, which is what draws the objects.

use super::*;

pub(super) fn on() -> bool {
    false
}
pub(super) fn frames() -> Vec<Arc<Frame>> {
    Vec::new()
}
pub(super) fn tip() -> Option<Arc<Frame>> {
    None
}
pub(super) fn tick_tip(_: (u32, u32)) {}
pub(super) fn set_on(_: bool) {}
pub(super) fn motion(_: f32, _: f32, _: (u32, u32), _: bool) -> bool {
    false
}
pub(super) fn button(_: u32, _: bool, _: f32, _: f32, _: (u32, u32)) -> bool {
    false
}
pub(super) fn wheel(_: f32, _: f32, _: f32, _: (u32, u32)) -> bool {
    false
}
pub(super) fn inside() -> bool {
    false
}
pub(super) fn let_go() {}
pub(super) fn key(_: bool, _: u64, _: u32, _: bool) -> bool {
    false
}
pub(super) fn tick(_: (u32, u32)) {}
pub(super) fn list(_: (u32, u32)) -> String {
    String::new()
}
