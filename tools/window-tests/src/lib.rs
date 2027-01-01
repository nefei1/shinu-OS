extern crate alloc;

#[path = "../../../abi/window.rs"]
mod window_abi;

#[path = "../../../abi/input.rs"]
mod input_abi;

pub mod display_abi {
    pub const DISPLAY_PIXEL_FORMAT_XRGB8888: u32 = 1;
    pub const MAX_DAMAGE_RECTS: usize = 16;

    #[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
    #[repr(C)]
    pub struct SurfaceDamageRect {
        pub x: u32,
        pub y: u32,
        pub width: u32,
        pub height: u32,
    }
}

#[derive(Clone, Copy)]
pub struct DisplayInfo {
    pub pixel_format: u32,
    pub max_surface_bytes: u32,
}

pub fn performance_counter_micros() -> u64 {
    0
}

pub fn display_info() -> Result<DisplayInfo, i64> {
    Ok(DisplayInfo {
        pixel_format: display_abi::DISPLAY_PIXEL_FORMAT_XRGB8888,
        max_surface_bytes: 256 * 1024 * 1024,
    })
}
pub fn display_surface_create(_width: u32, _height: u32, _x: i32, _y: i32) -> Result<u64, i64> {
    Ok(1)
}
pub fn display_surface_present(
    _handle: u64,
    _pixels: &[u32],
    _damages: &[display_abi::SurfaceDamageRect],
) -> i64 {
    0
}
pub fn display_surface_destroy(_handle: u64) -> i64 {
    0
}

#[path = "../../../userland/src/graphics.rs"]
pub mod graphics;

#[path = "../../../userland/src/window.rs"]
pub mod window;

#[path = "../../../userland/src/keyboard_layout.rs"]
pub mod keyboard_layout;

#[path = "../../../userland/src/terminal.rs"]
pub mod terminal;

#[cfg(test)]
mod damage_strategy_bench;
