use crate::core::{Point, window::Id};
use iced_runtime::{
    self, Action, Task,
    platform_specific::{self, wayland},
    task,
};

/// Request that the Wayland compositor move the pointer within a surface.
///
/// `position` is in surface-local logical coordinates and should lie within
/// the surface. Requests with non-finite or out-of-bounds coordinates are
/// ignored. The request is also a no-op if the compositor does not advertise
/// the pointer-warp protocol or the Wayland backend has no pointer-enter serial.
/// A compositor is allowed to reject a valid request.
pub fn warp_pointer<Message>(surface: Id, position: Point) -> Task<Message> {
    task::effect(Action::PlatformSpecific(
        platform_specific::Action::Wayland(wayland::Action::WarpPointer {
            surface,
            position,
        }),
    ))
}
