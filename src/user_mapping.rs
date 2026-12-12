//! Failure-safe transactions for private user-page ownership.
//!
//! The kernel and host-side fault-injection tests share these routines so that
//! rollback and quarantine behavior is tested against the same implementation.

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum OwnerRangeError {
    InvalidRange,
    Occupied,
    MissingOwner,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum MapOperation {
    Map,
    Unmap,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum MapFailure<E> {
    Allocation(E),
    Mapping(E),
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct MapOutcome<E> {
    pub failure: Option<MapFailure<E>>,
    pub allocated_pages: usize,
    pub mapped_pages: usize,
    pub released_pages: usize,
    pub retained_pages: usize,
    pub quarantined: bool,
}

/// Allocates and maps a complete owner range, rolling back a failed prefix.
///
/// The map callback must return an error only when the requested PTE was not
/// installed. A rollback-unmap error retains that page's owner and quarantines
/// the range. A failed frame release likewise restores the owner in its slot.
pub fn map_transaction<T, E, A, O, R>(
    owners: &mut [Option<T>],
    owner_start: usize,
    page_count: usize,
    mut allocate: A,
    mut operate: O,
    mut release: R,
) -> Result<MapOutcome<E>, OwnerRangeError>
where
    A: FnMut() -> Result<T, E>,
    O: FnMut(MapOperation, usize, Option<&T>) -> Result<(), E>,
    R: FnMut(T) -> Result<(), T>,
{
    let owner_end = owner_start
        .checked_add(page_count)
        .filter(|end| page_count != 0 && *end <= owners.len())
        .ok_or(OwnerRangeError::InvalidRange)?;
    if owners[owner_start..owner_end].iter().any(Option::is_some) {
        return Err(OwnerRangeError::Occupied);
    }

    let mut outcome = MapOutcome {
        failure: None,
        allocated_pages: 0,
        mapped_pages: 0,
        released_pages: 0,
        retained_pages: 0,
        quarantined: false,
    };

    while outcome.allocated_pages < page_count {
        let owner = match allocate() {
            Ok(owner) => owner,
            Err(error) => {
                outcome.failure = Some(MapFailure::Allocation(error));
                break;
            }
        };
        let offset = outcome.allocated_pages;
        owners[owner_start + offset] = Some(owner);
        outcome.allocated_pages += 1;

        let result = operate(
            MapOperation::Map,
            offset,
            owners[owner_start + offset].as_ref(),
        );
        if let Err(error) = result {
            outcome.failure = Some(MapFailure::Mapping(error));
            break;
        }
        outcome.mapped_pages += 1;
    }

    if outcome.failure.is_some() {
        for offset in 0..outcome.allocated_pages {
            if offset < outcome.mapped_pages
                && operate(MapOperation::Unmap, offset, None).is_err()
            {
                outcome.retained_pages += 1;
                outcome.quarantined = true;
                continue;
            }

            if let Some(owner) = owners[owner_start + offset].take() {
                match release(owner) {
                    Ok(()) => outcome.released_pages += 1,
                    Err(owner) => {
                        owners[owner_start + offset] = Some(owner);
                        outcome.retained_pages += 1;
                        outcome.quarantined = true;
                    }
                }
            } else {
                outcome.quarantined = true;
            }
        }
    }

    Ok(outcome)
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum UnmapFailure<E> {
    PageTable(E),
    FrameRelease,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct UnmapOutcome<E> {
    pub failure: Option<UnmapFailure<E>>,
    pub unmapped_pages: usize,
    pub released_pages: usize,
    pub retained_pages: usize,
    pub quarantined: bool,
}

/// Removes all PTEs before releasing any frame owner.
///
/// If one PTE removal fails, no frame is released and every owner is retained.
/// After all PTEs are removed, individual release failures retain only their
/// corresponding owners and quarantine the mapping.
pub fn unmap_transaction<T, E, O, R>(
    owners: &mut [Option<T>],
    owner_start: usize,
    page_count: usize,
    mut unmap: O,
    mut release: R,
) -> Result<UnmapOutcome<E>, OwnerRangeError>
where
    O: FnMut(usize) -> Result<(), E>,
    R: FnMut(T) -> Result<(), T>,
{
    let owner_end = owner_start
        .checked_add(page_count)
        .filter(|end| page_count != 0 && *end <= owners.len())
        .ok_or(OwnerRangeError::InvalidRange)?;
    if owners[owner_start..owner_end].iter().any(Option::is_none) {
        return Err(OwnerRangeError::MissingOwner);
    }

    let mut outcome = UnmapOutcome {
        failure: None,
        unmapped_pages: 0,
        released_pages: 0,
        retained_pages: 0,
        quarantined: false,
    };

    for offset in 0..page_count {
        if let Err(error) = unmap(offset) {
            outcome.failure = Some(UnmapFailure::PageTable(error));
            outcome.retained_pages = page_count;
            outcome.quarantined = true;
            return Ok(outcome);
        }
        outcome.unmapped_pages += 1;
    }

    for offset in 0..page_count {
        if let Some(owner) = owners[owner_start + offset].take() {
            match release(owner) {
                Ok(()) => outcome.released_pages += 1,
                Err(owner) => {
                    owners[owner_start + offset] = Some(owner);
                    outcome.retained_pages += 1;
                    outcome.failure = Some(UnmapFailure::FrameRelease);
                    outcome.quarantined = true;
                }
            }
        } else {
            // This can only happen if the owner array was mutated unexpectedly.
            outcome.retained_pages += 1;
            outcome.failure = Some(UnmapFailure::FrameRelease);
            outcome.quarantined = true;
        }
    }

    Ok(outcome)
}
