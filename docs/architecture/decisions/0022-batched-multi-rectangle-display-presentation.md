# ADR 0022: Batched multi-rectangle display presentation

- **Status:** accepted
- **Date:** 2026-12-29
- **Roadmap item:** DESK-03-PERF
- **Implementation brief:** [Brief 034](https://github.com/nefei1/briefs/blob/main/shinu-os/briefs/034-desktop-compositor-correctness-and-performance.md)
- **Depends on:** ADR 0018 — Kernel-owned display composition and synchronous surface commits

## Context

The window manager retained a bounded set of disjoint damage rectangles, but the client Canvas collapsed every mutation into one bounding rectangle. The display ABI accepted only one rectangle per present request. The kernel consequently composed and copied the bounding box, including unchanged corridors between distant cursor/window damage. The performance samples showed large damage-pixel and present-byte totals despite spatially separate damage.

Calling the old present syscall once per rectangle would expose syscall-level partial updates and repeat scene/scanout work. The GOP backend does not provide a vblank/page-flip primitive, so this decision does not claim hardware-atomic presentation or scanout completion. Exposing scanout or making presentation asynchronous is not acceptable.

## Decision

Upgrade the fixed-width display ABI to version 2 and allow one SurfacePresentRequest to carry up to 16 damage rectangles.

The kernel must:
1. Validate the entire rectangle batch and all corresponding user-memory row ranges before mutating the owned surface.
2. Copy every declared rectangle into the kernel-owned surface.
3. Update renderer surface-damage state for each rectangle.
4. Clip all rectangles to output bounds.
5. Compose every visible rectangle into the existing kernel-owned output buffer.
6. Submit one synchronous scanout pass after all regions have been composed.

The userland and kernel damage trackers retain fixed-capacity region arrays. Overlapping rectangles are merged only when the bounding rectangle covers no more pixels than the sum of the input rectangle areas. If capacity is exhausted, the tracker falls back to a full-surface repaint. No damage may be silently dropped.

The physical scanout remains kernel-owned and synchronous. No new framebuffer mapping, asynchronous completion promise, GPU dependency, or DRM/KMS API is introduced.

## Alternatives considered

- **Keep one bounding rectangle:** simplest and backward-compatible, but repeatedly transfers unchanged pixels between disjoint damage areas. This is the measured inefficiency being addressed.
- **Issue one present syscall per rectangle:** avoids the large bounding rectangle but exposes syscall-level partial updates and repeats validation/composition/presentation overhead.
- **Add begin/update/commit syscalls:** offers explicit staging semantics but adds more lifecycle state and failure transitions than needed; one bounded batch request provides one syscall-level composition and scanout pass; it does not make GOP writes hardware-atomic.
- **Asynchronous/page-flip presentation:** unavailable in the current GOP path and would imply completion semantics the backend cannot provide.

## Compatibility and failure behavior

ABI version 2 is built into the kernel and bundled userland together. Version/size validation rejects mismatched clients. The batch is bounded to 16 rectangles and fixed request storage. Every rectangle is validated before any copy, preventing a malformed later rectangle from partially applying an earlier one. A zero count, excessive count, nonzero reserved field, empty/out-of-bounds rectangle, arithmetic overflow, or inaccessible user row is rejected.

The request preserves the existing process-owned surface handle, user-buffer lifetime, synchronous copy-before-return, and kernel-owned scanout contracts.

## Consequences

- Disjoint damage can be copied and scanned out without transferring the bounding-box corridor.
- All regions are composed before one synchronous scanout pass, but GOP does not expose a hardware-atomic page flip.
- Scene composition is performed for all regions before one synchronous output submission.
- ABI layout and version change together; kernel and bundled userland must be updated atomically.
- Fixed region capacity may conservatively fall back to a full-surface update.

## Reference adaptation

- **Smithay** revision `907cdaa774f9d7d62a2767a4de98bd4c6780df12`, `src/backend/renderer/damage/mod.rs`: retained the separation between scene state and output damage, and the requirement to invalidate prior/current geometry. Its dynamic collection model was not copied.
- **tiny-skia** revision `3f723f61b2553fef01a515086a013369c5e2661b`, `benches/src/fill.rs`, `benches/src/clip.rs`, and pixmap integration tests: informed primitive-level performance measurement and output-oriented regression tests. No rasterizer code or pixel format was adopted.
- **Linux DRM/KMS** revision `ec4bfec84a86f7dc056c3d44d7bf27e394e2c2d7`, `Documentation/gpu/drm-kms.rst` (Atomic Mode Setting and Plane Damage Tracking) and `drivers/gpu/drm/drm_damage_helper.c`: informed whole-batch validation before commit, bounded damage clipping/fallback, and the distinction between submission and scanout completion. No KMS API or asynchronous presentation semantics were adopted.
