# ADR 0018: Kernel-owned display composition and synchronous surface commits

- **Status:** accepted
- **Date:** 2026-12-19
- **Depends on:** ADR 0001 — Bounded private anonymous user mappings; ADR 0007 — SMP user-process execution; ADR 0012 — Canonical TTY line editing and history; Brief 031 — Userland display and rendering foundation

> This record captures the proposed DESK-01 contract. It is not an accepted implementation claim. The decision must be reconciled with the code and verification evidence before its status changes to accepted.

## Context

The current framebuffer path is validated in `src/graphics.rs`, but the terminal owns a `Graphics` instance that also owns the private scanout pointer. The terminal is stored in a global `TerminalSlot` and performs drawing in serialized process context. Ring-3 applications currently have no display API.

Exposing the physical framebuffer mapping to applications would cross the kernel's device-ownership boundary, bypass validation and composition, and allow one process to corrupt the recovery console or another application's output. A display service also needs deterministic resource ownership when an application exits or faults.

The existing kernel model provides isolated user address spaces, validated syscall copy-in, monotonic process identity, bounded dynamic memory, and serialized process-context kernel services. IRQ/NMI paths must remain non-blocking and must not allocate or acquire the global kernel lock.

## Proposed decision

### Single display owner

Introduce one kernel-owned display coordinator as the sole owner of:

- validated display metadata and the selected display mode;
- the private scanout/output backend and physical framebuffer pointer;
- the final composition buffer;
- the console base layer;
- the bounded registry of application surfaces and their committed pixel storage;
- the selected rendering backend and its lifecycle.

The terminal becomes a client of the console base surface. It must preserve its existing cursor, glyph, clear/scroll, serial-mirroring, and framebuffer-unavailable behavior. No second component may retain an independent GOP scanout owner.

The initial output backend uses the already validated UEFI GOP framebuffer path. The initial rendering backend is a complete CPU software compositor. The userland contract does not expose either backend's implementation details.

### Surface contract and pixel format

Applications use opaque, generation-tagged surface handles bound to the creating process. Handles are not transferable. Each surface has immutable dimensions and initial signed screen origin, tightly packed row-major pixels, kernel-owned committed storage, a creation sequence, and bounded damage state.

The initial pixel format is opaque little-endian XRGB8888. Alpha, scaling, rotation, arbitrary formats, dynamic mode changes, and mutable window positioning are excluded. Surface bounds may extend beyond the display; clipping must be overflow-safe and deterministic.

The display-info query returns only logical width, height, pixel-format identifier, ABI version, and advertised limits. It must never return a physical framebuffer address, scanout pointer, pitch usable for direct writes, or firmware-owned pointer.

### Synchronous copy-in presentation

The application owns its client-side pixel buffer. A present request includes a versioned fixed-width structure, opaque surface handle, client pointer and expected byte length, and one damage rectangle.

The kernel must:

1. copy and validate the request structure into kernel memory;
2. validate version, structure size, handle ownership, dimensions, expected buffer length, damage bounds, and all arithmetic;
3. validate the complete client buffer range before mutating committed pixels;
4. copy the damaged rows into the kernel-owned surface storage;
5. recompose the corresponding clipped screen region from the console layer and intersecting application surfaces in creation order;
6. update only the affected scanout region and return after composition completes.

No user pointer is retained after the syscall returns. Invalid input or a failed copy leaves the last committed frame unchanged. The existing process-context serialization boundary protects registry mutation, copy-in, composition, and process teardown. Display work is forbidden in IRQ/NMI/exception context.

### ABI and lifecycle

Add versioned fixed-width ABI structures and four syscalls in the currently unused range 44–47:

- display-info query;
- surface create;
- surface present;
- surface destroy.

Preserve syscall numbers 0–43 and their behavior. Pointer-bearing requests are copied into kernel locals and size/version checked. Errors use the existing errno convention and distinguish unavailable display, malformed input, invalid/foreign handles, inaccessible user memory, and resource exhaustion.

Surface storage is charged against explicit limits before allocation: 4 MiB per surface, 8 MiB per process, four surfaces per process, 32 surfaces system-wide, and 16 MiB of committed application-surface storage system-wide. Allocation must be fallible and transactional. Quota charges and registry reservations are published only after successful allocation; rollback must release each reservation exactly once.

Destroy and process teardown remove owned surfaces, release accounting exactly once, and recompose their previous bounds so lower surfaces or the console become visible. Handles are generation-tagged and fail closed on generation wrap or registry exhaustion. Process-exit cleanup is authoritative; Rust destructors are not relied upon after faults or forced termination.

### Composition and backend separation

For each damaged screen region, the software renderer redraws the console base layer, then every intersecting application surface in stable creation order, clipping at the display edge. New surfaces damage their bounds; presents damage the submitted region; destruction damages the old bounds.

Keep three layers distinct:

1. the stable userland Graphics API and client-side rasterization;
2. an internal rendering-backend contract for registration, updates, removal, damage composition, capabilities, and shutdown;
3. an output/scanout backend that exclusively owns device access.

Backend selection is capability-driven and occurs during initialization. The software renderer is mandatory and remains a complete fallback. Absence or initialization failure of an optional backend must fall back to software rendering without losing surface ownership, serial diagnostics, or the recovery console. No GPU driver, GPU renderer, hardware overlay, DMA-BUF, page flipping, VSync guarantee, or multiple-output support is part of this decision.

### Unavailable display and recovery

When no supported framebuffer is active, graphical queries and operations return the established no-device error. Serial output and the kernel recovery console remain usable. Renderer or scanout failure must not make an unvalidated memory access or strand the system without serial/recovery output.

## Alternatives considered

1. **Map the physical framebuffer into ring-3.** Rejected because it exposes device memory and scanout ownership, bypasses validation and composition, and allows applications to corrupt shared/recovery output.
2. **Retain mapped shared-memory buffers for presentation.** Rejected for the initial ABI because it requires pinning, mapping lifetime, revocation, and acquire/commit/release synchronization across process termination. Synchronous copy-in gives a clear ownership boundary and no retained user pointer. Reconsider only if QEMU measurements demonstrate material copy or lock-hold cost.
3. **Use a standalone userland compositor/display server.** Rejected for DESK-01 because it adds IPC, server supervision, and recovery dependencies before a trusted kernel display primitive exists. The kernel coordinator is the minimal authority for scanout and console recovery; later desktop policy can build above it.
4. **Use a GPU-only renderer.** Rejected because no GPU driver or validated GPU resource lifecycle exists and the desktop must remain functional on the software path.
5. **Keep the terminal as scanout owner and add application overlays separately.** Rejected because it creates competing physical-output owners and complicates damage restoration and recovery.
6. **Synchronous copy-in to kernel-owned surfaces with software composition.** Accepted because it reuses the current validated GOP path, preserves process isolation, bounds memory and CPU work, and makes cleanup deterministic without a new asynchronous buffer protocol.

## Consequences

- Applications receive a stable, backend-neutral pixel-surface contract without access to physical scanout.
- The kernel retains exclusive output ownership and can restore the console after application teardown.
- The initial design pays a bounded copy cost and performs composition in serialized process context. These are deliberate trade-offs, not measured performance claims.
- The proposed quotas cap committed application storage but do not by themselves prove the total kernel heap can sustain the cap alongside the framebuffer backbuffer. The implementation must verify the supported QEMU memory profile and use fallible allocation.
- DESK-02/DESK-03 can add session, window, and input policy without introducing another scanout owner or changing the initial surface ownership contract.
- GPU acceleration remains optional and may accelerate upload/composition later without changing the application-facing surface semantics. Any asynchronous presentation, shared-memory buffer, alpha, or new pixel-format contract requires a separately versioned design.

## Verification required before acceptance

- Host tests for ABI layout/version/size checks, checked arithmetic, clipping, pixel packing, damage composition, deterministic stacking, and restoration of lower layers.
- Fault-injection tests for invalid pointers, malformed requests, allocation failure, quota rollback, stale/foreign handles, generation exhaustion, and exact-once cleanup.
- QEMU/OVMF ring-3 tests for overlapping surfaces, disjoint and overlapping damage, destroy/restore behavior, process fault/forced termination, framebuffer absence, and 1/2/4-vCPU execution.
- Deterministic framebuffer capture assertions against actual composed output, not only syscall return values or registry state.
- Regression coverage for terminal output, clear/scroll, serial mirroring, recovery, and serial-only boot.
- QEMU measurements of presentation latency and kernel-lock hold time before considering a different buffer ownership protocol.

The decision was accepted on 2026-12-19 after the implementation merged in [PR #53](https://github.com/nefei1/shinu-OS/pull/53) as [commit 902f1c3d2f7c679c3115a94f10fb6d18515d1b57](https://github.com/nefei1/shinu-OS/commit/902f1c3d2f7c679c3115a94f10fb6d18515d1b57). PR-head CI run [#50528498853](https://github.com/nefei1/shinu-OS/actions/runs/50528498853) passed the host, userland, QEMU, display/Ring-3, and 1/2/4-vCPU OVMF acceptance matrix. The unchanged shared CI-image job was skipped. The post-merge main run [#50531323627](https://github.com/nefei1/shinu-OS/actions/runs/50531323627) was queued at acceptance time and is not represented as passing. PR #53 had no formal review submissions or comments; independent review remains pending. If later evidence requires a material contract change, create a superseding ADR rather than silently changing this accepted decision.

## References

- Brief 031 — Userland display and rendering foundation
- `src/graphics.rs`
- `src/terminal.rs`
- `src/syscall.rs`
- `userland/src/lib.rs`
- `abi/`
- ADR 0001 — Bounded private anonymous user mappings
- ADR 0007 — SMP user-process execution
- ADR 0012 — Canonical TTY line editing and history
