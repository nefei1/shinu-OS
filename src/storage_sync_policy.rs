//! Pure policy for deciding whether a power transition must flush the block device.

/// A writable mounted root always requires a durability flush. A read-only or
/// absent root may skip the flush only when the block layer has no dirty writes.
pub const fn must_flush(
    mounted: bool,
    read_only: bool,
    has_unflushed_writes: bool,
) -> bool {
    has_unflushed_writes || (mounted && !read_only)
}
