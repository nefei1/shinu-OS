//! Stable, fixed-width userland display ABI shared by the kernel and applications.

pub const DISPLAY_ABI_VERSION: u32 = 2;
pub const MAX_DAMAGE_RECTS: usize = 16;
pub const DISPLAY_PIXEL_FORMAT_XRGB8888: u32 = 1;

pub const MAX_SURFACE_BYTES: u32 = 256 * 1024 * 1024;
pub const MAX_PROCESS_BYTES: u32 = 1024 * 1024 * 1024;
pub const MAX_SURFACES_PER_PROCESS: u32 = 16;
pub const MAX_SURFACES_SYSTEM: u32 = 128;
pub const MAX_COMMITTED_BYTES_SYSTEM: u32 = 3 * 1024 * 1024 * 1024;
pub const DISPLAY_PERF_COUNTERS_VERSION: u32 = 1;
pub const DISPLAY_PERF_COUNTERS_CLOCK_VALID: u64 = 1;

#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
#[repr(C)]
pub struct DisplayInfo {
    pub version: u32,
    pub size: u32,
    pub width: u32,
    pub height: u32,
    pub pixel_format: u32,
    pub max_surface_bytes: u32,
    pub max_process_bytes: u32,
    pub max_surfaces_per_process: u32,
    pub max_surfaces_system: u32,
    pub max_committed_bytes_system: u32,
}

#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
#[repr(C)]
pub struct DisplayPerfCounters {
    pub version: u32,
    pub size: u32,
    pub flags: u64,
    pub validation_ns: u64,
    pub surface_copy_ns: u64,
    pub composition_ns: u64,
    pub scanout_write_ns: u64,
}

#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
#[repr(C)]
pub struct SurfaceDamageRect {
    pub x: u32,
    pub y: u32,
    pub width: u32,
    pub height: u32,
}

#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
#[repr(C)]
pub struct SurfacePresentRequest {
    pub version: u32,
    pub size: u32,
    pub handle: u64,
    pub buffer_ptr: u64,
    pub buffer_length: u64,
    pub damage_count: u32,
    pub reserved: u32,
    pub damages: [SurfaceDamageRect; MAX_DAMAGE_RECTS],
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn abi_layout_is_fixed() {
        assert_eq!(core::mem::size_of::<DisplayInfo>(), 40);
        assert_eq!(core::mem::size_of::<DisplayPerfCounters>(), 48);
        assert_eq!(core::mem::align_of::<DisplayPerfCounters>(), 8);
        assert_eq!(core::mem::offset_of!(DisplayPerfCounters, version), 0);
        assert_eq!(core::mem::offset_of!(DisplayPerfCounters, size), 4);
        assert_eq!(core::mem::offset_of!(DisplayPerfCounters, flags), 8);
        assert_eq!(
            core::mem::offset_of!(DisplayPerfCounters, validation_ns),
            16
        );
        assert_eq!(
            core::mem::offset_of!(DisplayPerfCounters, scanout_write_ns),
            40
        );
        assert_eq!(core::mem::size_of::<SurfaceDamageRect>(), 16);
        assert_eq!(core::mem::size_of::<SurfacePresentRequest>(), 296);
        assert_eq!(core::mem::align_of::<SurfacePresentRequest>(), 8);
        assert_eq!(core::mem::offset_of!(DisplayInfo, width), 8);
        assert_eq!(
            core::mem::offset_of!(DisplayInfo, max_committed_bytes_system),
            36
        );
        assert_eq!(core::mem::offset_of!(SurfacePresentRequest, handle), 8);
        assert_eq!(core::mem::offset_of!(SurfacePresentRequest, buffer_ptr), 16);
        assert_eq!(
            core::mem::offset_of!(SurfacePresentRequest, damage_count),
            32
        );
        assert_eq!(core::mem::offset_of!(SurfacePresentRequest, damages), 40);
        assert_eq!(core::mem::offset_of!(SurfaceDamageRect, width), 8);
    }

    #[test]
    fn quota_constants_are_consistent() {
        assert!(MAX_SURFACE_BYTES <= MAX_PROCESS_BYTES);
        assert!(MAX_PROCESS_BYTES <= MAX_COMMITTED_BYTES_SYSTEM);
        assert!(MAX_SURFACES_PER_PROCESS <= MAX_SURFACES_SYSTEM);
    }
}
