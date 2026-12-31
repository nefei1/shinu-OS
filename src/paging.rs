use core::{arch::asm, mem::size_of, ptr::NonNull};

use crate::{
    memory::{self, PAGE_SIZE},
    user_layout::{SHARED_ARENA_BASE, SHARED_ARENA_SIZE, USER_CANONICAL_LIMIT},
};

const PAGE_PRESENT: u64 = 1 << 0;
const PAGE_WRITABLE: u64 = 1 << 1;
const PAGE_USER: u64 = 1 << 2;
const PAGE_WRITE_THROUGH: u64 = 1 << 3;
const PAGE_CACHE_DISABLE: u64 = 1 << 4;
const PAGE_LARGE: u64 = 1 << 7;
const PAGE_PAT_4K: u64 = 1 << 7;
const PAGE_PAT_LARGE: u64 = 1 << 12;
const PAGE_ACCESSED: u64 = 1 << 5;
const PAGE_DIRTY: u64 = 1 << 6;
const PAGE_GLOBAL: u64 = 1 << 8;
const PAGE_NO_EXECUTE: u64 = 1 << 63;
// Page-table ownership must cover the complete DESK-03 virtual-memory policy:
// 16 GiB heap (8,192 PT leaves), 8 GiB shared arena (4,096), fragmented
// private mappings (640), plus bounded ELF/stack and upper-level tables.
// The derived 13,056-table budget is rounded up to 16,384. Tables are still
// allocated only as pages are committed; this is metadata capacity, not RAM
// reservation. The root PML4 is owned separately by AddressSpace.
const MAX_ADDRESS_SPACE_TABLES: usize = 16_384;
const SHARED_MAPPING_ALIGNMENT: u64 = 2 * 1024 * 1024;

const CR4_LA57: u64 = 1 << 12;
const PHYSICAL_ADDRESS_MASK: u64 = 0x000F_FFFF_FFFF_F000;
const PAGE_1G_ADDRESS_MASK: u64 = 0x000F_FFFF_C000_0000;
const PAGE_2M_ADDRESS_MASK: u64 = 0x000F_FFFF_FFE0_0000;
const PAGE_1G_OFFSET_MASK: u64 = (1 << 30) - 1;
const PAGE_2M_OFFSET_MASK: u64 = (1 << 21) - 1;

#[repr(C, align(4096))]
struct PageTable {
    entries: [u64; 512],
}

const OWNED_TABLES_PER_PAGE: usize = 510;

#[repr(C, align(4096))]
struct OwnedTablePage {
    next: *mut OwnedTablePage,
    count: usize,
    entries: [u64; OWNED_TABLES_PER_PAGE],
}

const _: () = assert!(size_of::<OwnedTablePage>() == PAGE_SIZE as usize);

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum PagingError {
    UnsupportedFiveLevelPaging,
    InvalidAddress,
    UnalignedAddress,
    PhysicalAddressOutOfRange,
    AddressOverflow,
    OutOfMemory,
    AlreadyMapped,
    NotMapped,
    HugePageConflict,
    ReadOnlyIntermediate,
    UserAccessConflict,
    NoVirtualRegion,
    VerificationFailed,
    AddressSpaceCreationFailed,
    AddressSpaceKernelMappingFailed,
    AddressSpaceUserMappingFailed,
    AddressSpaceUnmapFailed,
    AddressSpaceCleanupFailed,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct PagingSummary {
    pub virtual_address: u64,
    pub physical_address: u64,
    pub user_virtual_address: u64,
    pub supervisor_virtual_address: u64,
    pub address_space_root: u64,
    pub isolated_user_address: u64,
}

#[derive(Clone, Copy)]
struct PageMapper {
    root_physical: u64,
    hhdm_offset: u64,
}

impl PageMapper {
    fn current() -> Result<Self, PagingError> {
        let cr4: u64;
        let cr3: u64;

        unsafe {
            asm!(
                "mov {}, cr4",
                out(reg) cr4,
                options(nomem, nostack, preserves_flags),
            );
            asm!(
                "mov {}, cr3",
                out(reg) cr3,
                options(nomem, nostack, preserves_flags),
            );
        }

        if cr4 & CR4_LA57 != 0 {
            return Err(PagingError::UnsupportedFiveLevelPaging);
        }

        let root_physical = cr3 & PHYSICAL_ADDRESS_MASK;
        if root_physical == 0 {
            return Err(PagingError::InvalidAddress);
        }

        Ok(Self {
            root_physical,
            hhdm_offset: memory::hhdm_offset(),
        })
    }

    fn table_pointer(&self, physical_address: u64) -> Result<*mut PageTable, PagingError> {
        if physical_address & (PAGE_SIZE - 1) != 0 {
            return Err(PagingError::UnalignedAddress);
        }

        let virtual_address = self
            .hhdm_offset
            .checked_add(physical_address)
            .ok_or(PagingError::AddressOverflow)?;

        if !is_canonical(virtual_address) {
            return Err(PagingError::InvalidAddress);
        }

        Ok(virtual_address as *mut PageTable)
    }

    fn allocate_table(&self) -> Result<(*mut PageTable, u64), PagingError> {
        let page = memory::allocate_zeroed_page().ok_or(PagingError::OutOfMemory)?;
        let virtual_address = page.as_ptr() as u64;
        let physical_address = virtual_address
            .checked_sub(self.hhdm_offset)
            .ok_or(PagingError::AddressOverflow)?;

        if physical_address & (PAGE_SIZE - 1) != 0 {
            return Err(PagingError::UnalignedAddress);
        }
        if physical_address & !PHYSICAL_ADDRESS_MASK != 0 {
            return Err(PagingError::PhysicalAddressOutOfRange);
        }

        Ok((page.as_ptr().cast::<PageTable>(), physical_address))
    }

    fn read_entry(table: *mut PageTable, index: usize) -> u64 {
        unsafe { table.cast::<u64>().add(index).read_volatile() }
    }

    fn write_entry(table: *mut PageTable, index: usize, value: u64) {
        unsafe {
            table.cast::<u64>().add(index).write_volatile(value);
        }
    }

    fn ensure_child(
        &self,
        parent: *mut PageTable,
        index: usize,
        user_accessible: bool,
    ) -> Result<*mut PageTable, PagingError> {
        let entry = Self::read_entry(parent, index);
        let user_flag = if user_accessible { PAGE_USER } else { 0 };

        if entry & PAGE_PRESENT == 0 {
            let (new_table, physical_address) = self.allocate_table()?;
            Self::write_entry(
                parent,
                index,
                physical_address | PAGE_PRESENT | PAGE_WRITABLE | user_flag,
            );
            return Ok(new_table);
        }

        if entry & PAGE_LARGE != 0 {
            return Err(PagingError::HugePageConflict);
        }

        if entry & PAGE_WRITABLE == 0 {
            return Err(PagingError::ReadOnlyIntermediate);
        }

        // Never widen an existing supervisor-only branch: it may contain
        // dormant user leaves that must remain inaccessible from ring 3.
        if user_accessible && entry & PAGE_USER == 0 {
            return Err(PagingError::UserAccessConflict);
        }

        self.table_pointer(entry & PHYSICAL_ADDRESS_MASK)
    }

    fn split_1g_page(
        &self,
        pdpt: *mut PageTable,
        index: usize,
        entry: u64,
    ) -> Result<*mut PageTable, PagingError> {
        if entry & (PAGE_PRESENT | PAGE_LARGE) != (PAGE_PRESENT | PAGE_LARGE)
            || entry & PAGE_USER != 0
        {
            return Err(PagingError::VerificationFailed);
        }

        let (pd, pd_physical) = self.allocate_table()?;
        let physical_base = entry & PAGE_1G_ADDRESS_MASK;
        let leaf_flags = entry
            & (PAGE_PRESENT
                | PAGE_WRITABLE
                | PAGE_USER
                | PAGE_WRITE_THROUGH
                | PAGE_CACHE_DISABLE
                | PAGE_ACCESSED
                | PAGE_DIRTY
                | PAGE_LARGE
                | PAGE_GLOBAL
                | PAGE_PAT_LARGE
                | PAGE_NO_EXECUTE);

        for child in 0..512usize {
            let physical = physical_base + (child as u64) * (1 << 21);
            Self::write_entry(pd, child, (physical & PAGE_2M_ADDRESS_MASK) | leaf_flags);
        }

        Self::write_entry(pdpt, index, pd_physical | PAGE_PRESENT | PAGE_WRITABLE);
        Ok(pd)
    }

    fn split_2m_page(
        &self,
        pd: *mut PageTable,
        index: usize,
        entry: u64,
    ) -> Result<*mut PageTable, PagingError> {
        if entry & (PAGE_PRESENT | PAGE_LARGE) != (PAGE_PRESENT | PAGE_LARGE)
            || entry & PAGE_USER != 0
        {
            return Err(PagingError::VerificationFailed);
        }

        let (pt, pt_physical) = self.allocate_table()?;
        let physical_base = entry & PAGE_2M_ADDRESS_MASK;
        let mut leaf_flags = entry
            & (PAGE_PRESENT
                | PAGE_WRITABLE
                | PAGE_WRITE_THROUGH
                | PAGE_CACHE_DISABLE
                | PAGE_ACCESSED
                | PAGE_DIRTY
                | PAGE_GLOBAL
                | PAGE_NO_EXECUTE);
        if entry & PAGE_PAT_LARGE != 0 {
            leaf_flags |= PAGE_PAT_4K;
        }

        for child in 0..512usize {
            let physical = physical_base + (child as u64) * PAGE_SIZE;
            Self::write_entry(pt, child, (physical & PHYSICAL_ADDRESS_MASK) | leaf_flags);
        }

        Self::write_entry(pd, index, pt_physical | PAGE_PRESENT | PAGE_WRITABLE);
        Ok(pt)
    }

    /// Re-protects one existing HHDM page without creating a physical alias.
    /// Huge pages are split while preserving the original permissions and
    /// memory type of every unaffected page.
    fn protect_page(
        &self,
        virtual_address: u64,
        physical_address: u64,
        flags: u64,
    ) -> Result<(), PagingError> {
        if !is_canonical(virtual_address) {
            return Err(PagingError::InvalidAddress);
        }
        if virtual_address & (PAGE_SIZE - 1) != 0 || physical_address & (PAGE_SIZE - 1) != 0 {
            return Err(PagingError::UnalignedAddress);
        }

        let allowed_flags = PAGE_PRESENT
            | PAGE_WRITABLE
            | PAGE_WRITE_THROUGH
            | PAGE_CACHE_DISABLE
            | PAGE_PAT_4K
            | PAGE_GLOBAL
            | PAGE_NO_EXECUTE;
        if flags & !allowed_flags != 0 || flags & PAGE_PRESENT == 0 {
            return Err(PagingError::InvalidAddress);
        }
        if self.translate(virtual_address)? != Some(physical_address) {
            return Err(PagingError::VerificationFailed);
        }

        let executable = flags & PAGE_NO_EXECUTE == 0;
        let writable = flags & PAGE_WRITABLE != 0;
        let root = self.table_pointer(self.root_physical)?;
        let pml4_index = ((virtual_address >> 39) & 0x1FF) as usize;
        let pdpt_index = ((virtual_address >> 30) & 0x1FF) as usize;
        let pd_index = ((virtual_address >> 21) & 0x1FF) as usize;
        let pt_index = ((virtual_address >> 12) & 0x1FF) as usize;

        let pml4e = Self::read_entry(root, pml4_index);
        if pml4e & PAGE_PRESENT == 0 {
            return Err(PagingError::NotMapped);
        }
        // A user-enabled ancestor does not grant access when the leaf is
        // supervisor-only. Preserve ancestor bits so sibling user mappings
        // remain usable; the leaf U/S bit is checked below.
        if writable && pml4e & PAGE_WRITABLE == 0 {
            return Err(PagingError::ReadOnlyIntermediate);
        }
        if executable && pml4e & PAGE_NO_EXECUTE != 0 {
            return Err(PagingError::VerificationFailed);
        }

        let pdpt = self.table_pointer(pml4e & PHYSICAL_ADDRESS_MASK)?;
        let mut pdpte = Self::read_entry(pdpt, pdpt_index);
        if pdpte & PAGE_PRESENT == 0 {
            return Err(PagingError::NotMapped);
        }
        if pdpte & PAGE_LARGE != 0 {
            self.split_1g_page(pdpt, pdpt_index, pdpte)?;
            pdpte = Self::read_entry(pdpt, pdpt_index);
        } else {
            if writable && pdpte & PAGE_WRITABLE == 0 {
                return Err(PagingError::ReadOnlyIntermediate);
            }
            if executable && pdpte & PAGE_NO_EXECUTE != 0 {
                return Err(PagingError::VerificationFailed);
            }
        }

        let pd = self.table_pointer(pdpte & PHYSICAL_ADDRESS_MASK)?;
        let mut pde = Self::read_entry(pd, pd_index);
        if pde & PAGE_PRESENT == 0 {
            return Err(PagingError::NotMapped);
        }
        if pde & PAGE_LARGE != 0 {
            self.split_2m_page(pd, pd_index, pde)?;
            pde = Self::read_entry(pd, pd_index);
        } else {
            if writable && pde & PAGE_WRITABLE == 0 {
                return Err(PagingError::ReadOnlyIntermediate);
            }
            if executable && pde & PAGE_NO_EXECUTE != 0 {
                return Err(PagingError::VerificationFailed);
            }
        }

        let pt = self.table_pointer(pde & PHYSICAL_ADDRESS_MASK)?;
        let old_pte = Self::read_entry(pt, pt_index);
        if old_pte & PAGE_PRESENT == 0 {
            return Err(PagingError::NotMapped);
        }
        if old_pte & PAGE_USER != 0 {
            return Err(PagingError::UserAccessConflict);
        }

        let preserved = old_pte & (PAGE_ACCESSED | PAGE_DIRTY);
        Self::write_entry(
            pt,
            pt_index,
            (physical_address & PHYSICAL_ADDRESS_MASK) | flags | preserved,
        );
        unsafe {
            asm!(
                "invlpg [{}]",
                in(reg) virtual_address,
                options(nostack, preserves_flags),
            );
        }
        Ok(())
    }

    fn is_user_writable(&self, virtual_address: u64) -> Result<bool, PagingError> {
        if !is_canonical(virtual_address) {
            return Err(PagingError::InvalidAddress);
        }

        let root = self.table_pointer(self.root_physical)?;
        let pml4e = Self::read_entry(root, ((virtual_address >> 39) & 0x1FF) as usize);
        if pml4e & (PAGE_PRESENT | PAGE_USER | PAGE_WRITABLE)
            != (PAGE_PRESENT | PAGE_USER | PAGE_WRITABLE)
        {
            return Ok(false);
        }
        if pml4e & PAGE_LARGE != 0 {
            return Err(PagingError::HugePageConflict);
        }

        let pdpt = self.table_pointer(pml4e & PHYSICAL_ADDRESS_MASK)?;
        let pdpte = Self::read_entry(pdpt, ((virtual_address >> 30) & 0x1FF) as usize);
        if pdpte & (PAGE_PRESENT | PAGE_USER | PAGE_WRITABLE)
            != (PAGE_PRESENT | PAGE_USER | PAGE_WRITABLE)
        {
            return Ok(false);
        }
        if pdpte & PAGE_LARGE != 0 {
            return Ok(true);
        }

        let pd = self.table_pointer(pdpte & PHYSICAL_ADDRESS_MASK)?;
        let pde = Self::read_entry(pd, ((virtual_address >> 21) & 0x1FF) as usize);
        if pde & (PAGE_PRESENT | PAGE_USER | PAGE_WRITABLE)
            != (PAGE_PRESENT | PAGE_USER | PAGE_WRITABLE)
        {
            return Ok(false);
        }
        if pde & PAGE_LARGE != 0 {
            return Ok(true);
        }

        let pt = self.table_pointer(pde & PHYSICAL_ADDRESS_MASK)?;
        let pte = Self::read_entry(pt, ((virtual_address >> 12) & 0x1FF) as usize);
        Ok(pte & (PAGE_PRESENT | PAGE_USER | PAGE_WRITABLE)
            == (PAGE_PRESENT | PAGE_USER | PAGE_WRITABLE))
    }

    fn is_user_executable(&self, virtual_address: u64) -> Result<bool, PagingError> {
        if !is_canonical(virtual_address) {
            return Err(PagingError::InvalidAddress);
        }
        let root = self.table_pointer(self.root_physical)?;
        let pml4e = Self::read_entry(root, ((virtual_address >> 39) & 0x1FF) as usize);
        if pml4e & (PAGE_PRESENT | PAGE_USER) != (PAGE_PRESENT | PAGE_USER)
            || pml4e & PAGE_NO_EXECUTE != 0
        {
            return Ok(false);
        }
        if pml4e & PAGE_LARGE != 0 {
            return Err(PagingError::HugePageConflict);
        }
        let pdpt = self.table_pointer(pml4e & PHYSICAL_ADDRESS_MASK)?;
        let pdpte = Self::read_entry(pdpt, ((virtual_address >> 30) & 0x1FF) as usize);
        if pdpte & (PAGE_PRESENT | PAGE_USER) != (PAGE_PRESENT | PAGE_USER)
            || pdpte & PAGE_NO_EXECUTE != 0
        {
            return Ok(false);
        }
        if pdpte & PAGE_LARGE != 0 {
            return Ok(true);
        }
        let pd = self.table_pointer(pdpte & PHYSICAL_ADDRESS_MASK)?;
        let pde = Self::read_entry(pd, ((virtual_address >> 21) & 0x1FF) as usize);
        if pde & (PAGE_PRESENT | PAGE_USER) != (PAGE_PRESENT | PAGE_USER)
            || pde & PAGE_NO_EXECUTE != 0
        {
            return Ok(false);
        }
        if pde & PAGE_LARGE != 0 {
            return Ok(true);
        }
        let pt = self.table_pointer(pde & PHYSICAL_ADDRESS_MASK)?;
        let pte = Self::read_entry(pt, ((virtual_address >> 12) & 0x1FF) as usize);
        Ok(
            pte & (PAGE_PRESENT | PAGE_USER) == (PAGE_PRESENT | PAGE_USER)
                && pte & PAGE_NO_EXECUTE == 0,
        )
    }

    fn is_user_accessible(&self, virtual_address: u64) -> Result<bool, PagingError> {
        if !is_canonical(virtual_address) {
            return Err(PagingError::InvalidAddress);
        }
        let root = self.table_pointer(self.root_physical)?;
        let pml4e = Self::read_entry(root, ((virtual_address >> 39) & 0x1FF) as usize);
        if pml4e & PAGE_PRESENT == 0 || pml4e & PAGE_USER == 0 {
            return Ok(false);
        }
        if pml4e & PAGE_LARGE != 0 {
            return Err(PagingError::HugePageConflict);
        }

        let pdpt = self.table_pointer(pml4e & PHYSICAL_ADDRESS_MASK)?;
        let pdpte = Self::read_entry(pdpt, ((virtual_address >> 30) & 0x1FF) as usize);
        if pdpte & PAGE_PRESENT == 0 || pdpte & PAGE_USER == 0 {
            return Ok(false);
        }
        if pdpte & PAGE_LARGE != 0 {
            return Ok(true);
        }

        let pd = self.table_pointer(pdpte & PHYSICAL_ADDRESS_MASK)?;
        let pde = Self::read_entry(pd, ((virtual_address >> 21) & 0x1FF) as usize);
        if pde & PAGE_PRESENT == 0 || pde & PAGE_USER == 0 {
            return Ok(false);
        }
        if pde & PAGE_LARGE != 0 {
            return Ok(true);
        }

        let pt = self.table_pointer(pde & PHYSICAL_ADDRESS_MASK)?;
        let pte = Self::read_entry(pt, ((virtual_address >> 12) & 0x1FF) as usize);
        Ok(pte & PAGE_PRESENT != 0 && pte & PAGE_USER != 0)
    }

    fn translate(&self, virtual_address: u64) -> Result<Option<u64>, PagingError> {
        if !is_canonical(virtual_address) {
            return Err(PagingError::InvalidAddress);
        }

        let pml4 = self.table_pointer(self.root_physical)?;
        let pml4_index = ((virtual_address >> 39) & 0x1FF) as usize;
        let pml4e = Self::read_entry(pml4, pml4_index);
        if pml4e & PAGE_PRESENT == 0 {
            return Ok(None);
        }
        if pml4e & PAGE_LARGE != 0 {
            return Err(PagingError::HugePageConflict);
        }

        let pdpt = self.table_pointer(pml4e & PHYSICAL_ADDRESS_MASK)?;
        let pdpt_index = ((virtual_address >> 30) & 0x1FF) as usize;
        let pdpte = Self::read_entry(pdpt, pdpt_index);
        if pdpte & PAGE_PRESENT == 0 {
            return Ok(None);
        }
        if pdpte & PAGE_LARGE != 0 {
            let physical = (pdpte & PAGE_1G_ADDRESS_MASK) | (virtual_address & PAGE_1G_OFFSET_MASK);
            return Ok(Some(physical));
        }

        let pd = self.table_pointer(pdpte & PHYSICAL_ADDRESS_MASK)?;
        let pd_index = ((virtual_address >> 21) & 0x1FF) as usize;
        let pde = Self::read_entry(pd, pd_index);
        if pde & PAGE_PRESENT == 0 {
            return Ok(None);
        }
        if pde & PAGE_LARGE != 0 {
            let physical = (pde & PAGE_2M_ADDRESS_MASK) | (virtual_address & PAGE_2M_OFFSET_MASK);
            return Ok(Some(physical));
        }

        let pt = self.table_pointer(pde & PHYSICAL_ADDRESS_MASK)?;
        let pt_index = ((virtual_address >> 12) & 0x1FF) as usize;
        let pte = Self::read_entry(pt, pt_index);
        if pte & PAGE_PRESENT == 0 {
            return Ok(None);
        }

        Ok(Some(
            (pte & PHYSICAL_ADDRESS_MASK) | (virtual_address & (PAGE_SIZE - 1)),
        ))
    }

    fn map_page(
        &self,
        virtual_address: u64,
        physical_address: u64,
        flags: u64,
    ) -> Result<(), PagingError> {
        if !is_canonical(virtual_address) {
            return Err(PagingError::InvalidAddress);
        }
        if virtual_address & (PAGE_SIZE - 1) != 0 || physical_address & (PAGE_SIZE - 1) != 0 {
            return Err(PagingError::UnalignedAddress);
        }
        if physical_address & !PHYSICAL_ADDRESS_MASK != 0 {
            return Err(PagingError::PhysicalAddressOutOfRange);
        }

        let user_accessible = flags & PAGE_USER != 0;
        // Ring 3 can address only the lower canonical half of the address space.
        if user_accessible && virtual_address & (1 << 47) != 0 {
            return Err(PagingError::InvalidAddress);
        }

        let allowed_flags = PAGE_PRESENT
            | PAGE_WRITABLE
            | PAGE_USER
            | PAGE_WRITE_THROUGH
            | PAGE_CACHE_DISABLE
            | PAGE_GLOBAL
            | PAGE_NO_EXECUTE;
        if flags & !allowed_flags != 0 {
            return Err(PagingError::InvalidAddress);
        }

        let root = self.table_pointer(self.root_physical)?;
        let pml4_index = ((virtual_address >> 39) & 0x1FF) as usize;
        let pdpt_index = ((virtual_address >> 30) & 0x1FF) as usize;
        let pd_index = ((virtual_address >> 21) & 0x1FF) as usize;
        let pt_index = ((virtual_address >> 12) & 0x1FF) as usize;

        let pdpt = self.ensure_child(root, pml4_index, user_accessible)?;
        let pd = self.ensure_child(pdpt, pdpt_index, user_accessible)?;
        let pt = self.ensure_child(pd, pd_index, user_accessible)?;

        if Self::read_entry(pt, pt_index) & PAGE_PRESENT != 0 {
            return Err(PagingError::AlreadyMapped);
        }

        Self::write_entry(pt, pt_index, physical_address | flags | PAGE_PRESENT);

        invalidate_page(virtual_address);
        Ok(())
    }

    fn unmap_page(&self, virtual_address: u64) -> Result<(), PagingError> {
        if !is_canonical(virtual_address) {
            return Err(PagingError::InvalidAddress);
        }
        if virtual_address & (PAGE_SIZE - 1) != 0 {
            return Err(PagingError::UnalignedAddress);
        }

        let root = self.table_pointer(self.root_physical)?;
        let pml4_index = ((virtual_address >> 39) & 0x1FF) as usize;
        let pdpt_index = ((virtual_address >> 30) & 0x1FF) as usize;
        let pd_index = ((virtual_address >> 21) & 0x1FF) as usize;
        let pt_index = ((virtual_address >> 12) & 0x1FF) as usize;

        let pml4e = Self::read_entry(root, pml4_index);
        if pml4e & PAGE_PRESENT == 0 {
            return Err(PagingError::NotMapped);
        }
        if pml4e & PAGE_LARGE != 0 {
            return Err(PagingError::HugePageConflict);
        }

        let pdpt = self.table_pointer(pml4e & PHYSICAL_ADDRESS_MASK)?;
        let pdpte = Self::read_entry(pdpt, pdpt_index);
        if pdpte & PAGE_PRESENT == 0 {
            return Err(PagingError::NotMapped);
        }
        if pdpte & PAGE_LARGE != 0 {
            return Err(PagingError::HugePageConflict);
        }

        let pd = self.table_pointer(pdpte & PHYSICAL_ADDRESS_MASK)?;
        let pde = Self::read_entry(pd, pd_index);
        if pde & PAGE_PRESENT == 0 {
            return Err(PagingError::NotMapped);
        }
        if pde & PAGE_LARGE != 0 {
            return Err(PagingError::HugePageConflict);
        }

        let pt = self.table_pointer(pde & PHYSICAL_ADDRESS_MASK)?;
        let pte = Self::read_entry(pt, pt_index);
        if pte & PAGE_PRESENT == 0 {
            return Err(PagingError::NotMapped);
        }

        Self::write_entry(pt, pt_index, 0);
        invalidate_page(virtual_address);
        Ok(())
    }

    fn find_unused_user_address(&self) -> Result<u64, PagingError> {
        let root = self.table_pointer(self.root_physical)?;

        // Keep user mappings below the canonical split and avoid PML4[0],
        // where firmware or bootloader identity mappings may reside.
        for index in 1usize..256usize {
            if Self::read_entry(root, index) == 0 {
                let virtual_address = (index as u64) << 39;
                if is_canonical(virtual_address) && virtual_address & (1 << 47) == 0 {
                    return Ok(virtual_address);
                }
            }
        }

        Err(PagingError::NoVirtualRegion)
    }

    fn find_unused_test_address(&self) -> Result<u64, PagingError> {
        let root = self.table_pointer(self.root_physical)?;

        // Search unused kernel-half PML4 slots. 256–383 are typically used by
        // the HHDM; 511 contains the higher-half kernel image.
        for index in 384usize..=510usize {
            if Self::read_entry(root, index) == 0 {
                let virtual_address = 0xFFFF_0000_0000_0000 | ((index as u64) << 39);
                if is_canonical(virtual_address) {
                    return Ok(virtual_address);
                }
            }
        }

        Err(PagingError::NoVirtualRegion)
    }
}

/// A dedicated supervisor-only virtual region for firmware runtime pages.
///
/// Runtime code must be executable without relaxing the HHDM's NX policy.
/// The region reserves one otherwise-unused kernel-half PML4 slot and keeps
/// permissions on individual 4 KiB leaves.
const MAX_FIRMWARE_MAPPING_SIZE: u64 = 4 * 1024 * 1024 * 1024;

pub struct FirmwareMapping {
    mapper: PageMapper,
    base: u64,
}

impl FirmwareMapping {
    pub fn new() -> Result<Self, PagingError> {
        let mapper = PageMapper::current()?;
        let base = mapper.find_unused_test_address()?;
        let root = mapper.table_pointer(mapper.root_physical)?;
        let pml4_index = ((base >> 39) & 0x1FF) as usize;

        // Reserve the PML4 slot before any leaf is installed so another
        // temporary mapping window cannot select the same virtual region.
        let _pdpt = mapper.ensure_child(root, pml4_index, false)?;
        Ok(Self { mapper, base })
    }

    pub const fn base(&self) -> u64 {
        self.base
    }

    pub fn map_page(
        &self,
        virtual_address: u64,
        physical_address: u64,
        writable: bool,
        executable: bool,
        uncacheable: bool,
        write_through: bool,
    ) -> Result<(), PagingError> {
        let end = self
            .base
            .checked_add(MAX_FIRMWARE_MAPPING_SIZE)
            .ok_or(PagingError::AddressOverflow)?;
        if virtual_address < self.base || virtual_address >= end {
            return Err(PagingError::InvalidAddress);
        }

        let mut flags = PAGE_PRESENT;
        if writable {
            flags |= PAGE_WRITABLE;
        }
        if !executable {
            flags |= PAGE_NO_EXECUTE;
        }
        if uncacheable {
            flags |= PAGE_CACHE_DISABLE | PAGE_WRITE_THROUGH;
        } else if write_through {
            flags |= PAGE_WRITE_THROUGH;
        }
        self.mapper
            .map_page(virtual_address, physical_address, flags)
    }
}

/// Inspects a mapping using the current HHDM but a specified PML4 root.
pub fn inspect_kernel_mapping_from_root(root_physical: u64, virtual_address: u64) -> [u64; 4] {
    let Ok(mapper) = PageMapper::current() else {
        return [0; 4];
    };
    if !is_canonical(virtual_address) || root_physical == 0 {
        return [0; 4];
    }
    let Ok(root) = mapper.table_pointer(root_physical) else {
        return [0; 4];
    };
    let indexes = [
        ((virtual_address >> 39) & 0x1FF) as usize,
        ((virtual_address >> 30) & 0x1FF) as usize,
        ((virtual_address >> 21) & 0x1FF) as usize,
        ((virtual_address >> 12) & 0x1FF) as usize,
    ];
    let mut entries = [0u64; 4];
    let mut table = root;
    for level in 0..4 {
        let entry = PageMapper::read_entry(table, indexes[level]);
        entries[level] = entry;
        if entry & PAGE_PRESENT == 0 || (level < 3 && entry & PAGE_LARGE != 0) {
            break;
        }
        if level < 3 {
            let Ok(next_table) = mapper.table_pointer(entry & PHYSICAL_ADDRESS_MASK) else {
                break;
            };
            table = next_table;
        }
    }
    entries
}

/// Returns the PAT index selected by the leaf mapping for a virtual address.
/// The result accounts for the distinct PAT bit position in 4 KiB and large pages.
fn mapping_pat_index(entries: [u64; 4]) -> Option<u8> {
    if entries[0] & PAGE_PRESENT == 0 {
        return None;
    }

    let (leaf, pat_mask) = if entries[1] & (PAGE_PRESENT | PAGE_LARGE)
        == (PAGE_PRESENT | PAGE_LARGE)
    {
        (entries[1], PAGE_PAT_LARGE)
    } else if entries[2] & (PAGE_PRESENT | PAGE_LARGE) == (PAGE_PRESENT | PAGE_LARGE) {
        (entries[2], PAGE_PAT_LARGE)
    } else if entries[3] & PAGE_PRESENT != 0 {
        (entries[3], PAGE_PAT_4K)
    } else {
        return None;
    };

    let pat = u8::from(leaf & pat_mask != 0);
    let pcd = u8::from(leaf & PAGE_CACHE_DISABLE != 0);
    let pwt = u8::from(leaf & PAGE_WRITE_THROUGH != 0);
    Some((pat << 2) | (pcd << 1) | pwt)
}

/// Inspects the active page-table leaf and returns its IA32_PAT selector.
pub fn current_mapping_pat_index(virtual_address: u64) -> Option<u8> {
    mapping_pat_index(inspect_current_mapping(virtual_address))
}

/// Returns the physical translation for a virtual address in the active root.
pub fn current_translation(virtual_address: u64) -> Result<Option<u64>, PagingError> {
    PageMapper::current()?.translate(virtual_address)
}

/// Applies firmware-compatible page permissions to an existing HHDM alias.
/// The caller must pass the exact physical page already mapped at that address.
pub fn protect_firmware_page(
    virtual_address: u64,
    physical_address: u64,
    writable: bool,
    executable: bool,
    uncacheable: bool,
    write_through: bool,
) -> Result<(), PagingError> {
    let mut flags = PAGE_PRESENT;
    if writable {
        flags |= PAGE_WRITABLE;
    }
    if !executable {
        flags |= PAGE_NO_EXECUTE;
    }
    if uncacheable {
        flags |= PAGE_CACHE_DISABLE | PAGE_WRITE_THROUGH;
    } else if write_through {
        flags |= PAGE_WRITE_THROUGH;
    }
    PageMapper::current()?.protect_page(virtual_address, physical_address, flags)
}

/// Maps one supervisor-only page with firmware-compatible permissions and cache policy.
pub fn map_firmware_page(
    virtual_address: u64,
    physical_address: u64,
    writable: bool,
    executable: bool,
    uncacheable: bool,
    write_through: bool,
) -> Result<(), PagingError> {
    let mut flags = PAGE_PRESENT;
    if writable {
        flags |= PAGE_WRITABLE;
    }
    if !executable {
        flags |= PAGE_NO_EXECUTE;
    }
    if uncacheable {
        flags |= PAGE_CACHE_DISABLE | PAGE_WRITE_THROUGH;
    } else if write_through {
        flags |= PAGE_WRITE_THROUGH;
    }
    PageMapper::current()?.map_page(virtual_address, physical_address, flags)
}

/// Removes one supervisor-only firmware mapping after a physical-mode transition.
pub fn unmap_firmware_page(virtual_address: u64) -> Result<(), PagingError> {
    PageMapper::current()?.unmap_page(virtual_address)
}

/// Returns the current address-space entries for a virtual address, from PML4
/// through PTE. Missing lower levels are reported as zero entries. This
/// read-only diagnostic is used by the fatal page-fault path.
pub fn inspect_current_mapping(virtual_address: u64) -> [u64; 4] {
    let Ok(mapper) = PageMapper::current() else {
        return [0; 4];
    };
    if !is_canonical(virtual_address) {
        return [0; 4];
    }
    let Ok(root) = mapper.table_pointer(mapper.root_physical) else {
        return [0; 4];
    };

    let indexes = [
        ((virtual_address >> 39) & 0x1FF) as usize,
        ((virtual_address >> 30) & 0x1FF) as usize,
        ((virtual_address >> 21) & 0x1FF) as usize,
        ((virtual_address >> 12) & 0x1FF) as usize,
    ];
    let mut entries = [0u64; 4];
    let mut table = root;

    for level in 0..4 {
        let entry = PageMapper::read_entry(table, indexes[level]);
        entries[level] = entry;
        if entry & PAGE_PRESENT == 0 || (level < 3 && entry & PAGE_LARGE != 0) {
            break;
        }
        if level < 3 {
            let Ok(next_table) = mapper.table_pointer(entry & PHYSICAL_ADDRESS_MASK) else {
                break;
            };
            table = next_table;
        }
    }

    entries
}

struct TemporaryPage(NonNull<u8>);

impl TemporaryPage {
    fn allocate() -> Result<Self, PagingError> {
        memory::allocate_zeroed_page()
            .map(Self)
            .ok_or(PagingError::OutOfMemory)
    }

    fn as_ptr(&self) -> *mut u8 {
        self.0.as_ptr()
    }
}

impl Drop for TemporaryPage {
    fn drop(&mut self) {
        unsafe {
            let _ = memory::free_page(self.0);
        }
    }
}

/// An inactive, independently rooted user address space.
///
/// The upper canonical half is shared with the active kernel page tables so
/// kernel code, stacks, and the HHDM remain mapped. The lower half starts empty
/// and is owned by this object. This stage deliberately does not load CR3.
pub struct AddressSpace {
    root_page: NonNull<u8>,
    root_physical: u64,
    hhdm_offset: u64,
    owned_table_head: Option<NonNull<OwnedTablePage>>,
    owned_table_tail: Option<NonNull<OwnedTablePage>>,
    owned_table_count: usize,
}

impl AddressSpace {
    /// Creates a fresh four-level root with the active kernel-half mappings.
    pub fn new() -> Result<Self, PagingError> {
        let active = PageMapper::current()?;
        let root_page = memory::allocate_zeroed_page().ok_or(PagingError::OutOfMemory)?;
        let root_virtual = root_page.as_ptr() as u64;
        let Some(root_physical) = root_virtual.checked_sub(active.hhdm_offset) else {
            unsafe {
                let _ = memory::free_page(root_page);
            }
            return Err(PagingError::AddressOverflow);
        };

        if root_physical == 0
            || root_physical & (PAGE_SIZE - 1) != 0
            || root_physical & !PHYSICAL_ADDRESS_MASK != 0
        {
            unsafe {
                let _ = memory::free_page(root_page);
            }
            return Err(PagingError::PhysicalAddressOutOfRange);
        }

        let active_root = match active.table_pointer(active.root_physical) {
            Ok(root) => root,
            Err(error) => {
                unsafe {
                    let _ = memory::free_page(root_page);
                }
                return Err(error);
            }
        };
        let new_root = root_page.as_ptr().cast::<PageTable>();

        // PML4[256..512] contains the kernel half on the current four-level
        // layout. Preserve it exactly; never copy lower-half identity mappings
        // from the bootloader into an address space intended for ring 3.
        for index in 256..512 {
            let entry = PageMapper::read_entry(active_root, index);
            // Enforce supervisor access at the highest level in the new root,
            // even if the bootloader left U/S set on an intermediate entry.
            PageMapper::write_entry(new_root, index, entry & !PAGE_USER);
        }

        Ok(Self {
            root_page,
            root_physical,
            hhdm_offset: active.hhdm_offset,
            owned_table_head: None,
            owned_table_tail: None,
            owned_table_count: 0,
        })
    }

    fn table_pointer(&self, physical_address: u64) -> Result<*mut PageTable, PagingError> {
        if physical_address & (PAGE_SIZE - 1) != 0 {
            return Err(PagingError::UnalignedAddress);
        }
        let virtual_address = self
            .hhdm_offset
            .checked_add(physical_address)
            .ok_or(PagingError::AddressOverflow)?;
        if !is_canonical(virtual_address) {
            return Err(PagingError::InvalidAddress);
        }
        Ok(virtual_address as *mut PageTable)
    }

    fn allocate_table(&mut self) -> Result<(*mut PageTable, u64), PagingError> {
        if self.owned_table_count >= MAX_ADDRESS_SPACE_TABLES {
            return Err(PagingError::OutOfMemory);
        }

        let needs_owner_page = match self.owned_table_tail {
            Some(tail) => unsafe { tail.as_ref().count >= OWNED_TABLES_PER_PAGE },
            None => true,
        };
        if needs_owner_page {
            let page = memory::allocate_zeroed_page().ok_or(PagingError::OutOfMemory)?;
            let owner_page = page.cast::<OwnedTablePage>();
            if let Some(mut tail) = self.owned_table_tail {
                unsafe {
                    tail.as_mut().next = owner_page.as_ptr();
                }
            } else {
                self.owned_table_head = Some(owner_page);
            }
            self.owned_table_tail = Some(owner_page);
        }

        let page = memory::allocate_zeroed_page().ok_or(PagingError::OutOfMemory)?;
        let virtual_address = page.as_ptr() as u64;
        let Some(physical_address) = virtual_address.checked_sub(self.hhdm_offset) else {
            unsafe {
                let _ = memory::free_page(page);
            }
            return Err(PagingError::AddressOverflow);
        };
        if physical_address == 0
            || physical_address & (PAGE_SIZE - 1) != 0
            || physical_address & !PHYSICAL_ADDRESS_MASK != 0
        {
            unsafe {
                let _ = memory::free_page(page);
            }
            return Err(PagingError::PhysicalAddressOutOfRange);
        }

        let Some(mut owner_page) = self.owned_table_tail else {
            unsafe {
                let _ = memory::free_page(page);
            }
            return Err(PagingError::OutOfMemory);
        };
        unsafe {
            let owner = owner_page.as_mut();
            let index = owner.count;
            if index >= OWNED_TABLES_PER_PAGE {
                let _ = memory::free_page(page);
                return Err(PagingError::OutOfMemory);
            }
            owner.entries[index] = page.as_ptr() as u64;
            owner.count += 1;
        }
        self.owned_table_count += 1;
        Ok((page.as_ptr().cast::<PageTable>(), physical_address))
    }

    fn ensure_user_child(
        &mut self,
        parent: *mut PageTable,
        index: usize,
    ) -> Result<*mut PageTable, PagingError> {
        let entry = PageMapper::read_entry(parent, index);
        if entry & PAGE_PRESENT == 0 {
            let (child, physical_address) = self.allocate_table()?;
            PageMapper::write_entry(
                parent,
                index,
                physical_address | PAGE_PRESENT | PAGE_WRITABLE | PAGE_USER,
            );
            return Ok(child);
        }

        if entry & PAGE_LARGE != 0 {
            return Err(PagingError::HugePageConflict);
        }
        if entry & PAGE_USER == 0 {
            return Err(PagingError::UserAccessConflict);
        }
        if entry & PAGE_WRITABLE == 0 {
            return Err(PagingError::ReadOnlyIntermediate);
        }

        self.table_pointer(entry & PHYSICAL_ADDRESS_MASK)
    }

    /// Maps one user-readable, user-writable, non-executable 4 KiB page.
    /// The physical frame remains owned by the caller.
    pub fn map_user_page(
        &mut self,
        virtual_address: u64,
        physical_address: u64,
    ) -> Result<(), PagingError> {
        self.map_user_page_with_permissions(virtual_address, physical_address, true, false)
    }

    /// Maps one user-readable, read-only, executable 4 KiB page.
    /// The physical frame remains owned by the caller.
    pub fn map_user_code_page(
        &mut self,
        virtual_address: u64,
        physical_address: u64,
    ) -> Result<(), PagingError> {
        self.map_user_page_with_permissions(virtual_address, physical_address, false, true)
    }

    pub fn map_user_page_with_permissions(
        &mut self,
        virtual_address: u64,
        physical_address: u64,
        writable: bool,
        executable: bool,
    ) -> Result<(), PagingError> {
        if !is_canonical(virtual_address)
            || virtual_address & (1 << 47) != 0
            || virtual_address == 0
        {
            return Err(PagingError::InvalidAddress);
        }
        if virtual_address & (PAGE_SIZE - 1) != 0 || physical_address & (PAGE_SIZE - 1) != 0 {
            return Err(PagingError::UnalignedAddress);
        }
        if physical_address == 0 || physical_address & !PHYSICAL_ADDRESS_MASK != 0 {
            return Err(PagingError::PhysicalAddressOutOfRange);
        }

        let root = self.root_page.as_ptr().cast::<PageTable>();
        let pml4_index = ((virtual_address >> 39) & 0x1FF) as usize;
        let pdpt_index = ((virtual_address >> 30) & 0x1FF) as usize;
        let pd_index = ((virtual_address >> 21) & 0x1FF) as usize;
        let pt_index = ((virtual_address >> 12) & 0x1FF) as usize;

        let pdpt = self.ensure_user_child(root, pml4_index)?;
        let pd = self.ensure_user_child(pdpt, pdpt_index)?;
        let pt = self.ensure_user_child(pd, pd_index)?;

        if PageMapper::read_entry(pt, pt_index) & PAGE_PRESENT != 0 {
            return Err(PagingError::AlreadyMapped);
        }

        let mut flags = PAGE_PRESENT | PAGE_USER;
        if writable {
            flags |= PAGE_WRITABLE;
        }
        if !executable {
            flags |= PAGE_NO_EXECUTE;
        }
        PageMapper::write_entry(pt, pt_index, physical_address | flags);
        Ok(())
    }

    /// Removes a user leaf mapping. Intermediate tables stay owned until drop.
    pub fn unmap_user_page(&mut self, virtual_address: u64) -> Result<(), PagingError> {
        if !is_canonical(virtual_address)
            || virtual_address & (1 << 47) != 0
            || virtual_address == 0
        {
            return Err(PagingError::InvalidAddress);
        }
        if virtual_address & (PAGE_SIZE - 1) != 0 {
            return Err(PagingError::UnalignedAddress);
        }

        let root = self.root_page.as_ptr().cast::<PageTable>();
        let pml4e = PageMapper::read_entry(root, ((virtual_address >> 39) & 0x1FF) as usize);
        if pml4e & PAGE_PRESENT == 0 {
            return Err(PagingError::NotMapped);
        }
        if pml4e & PAGE_USER == 0 || pml4e & PAGE_LARGE != 0 {
            return Err(PagingError::UserAccessConflict);
        }

        let pdpt = self.table_pointer(pml4e & PHYSICAL_ADDRESS_MASK)?;
        let pdpte = PageMapper::read_entry(pdpt, ((virtual_address >> 30) & 0x1FF) as usize);
        if pdpte & PAGE_PRESENT == 0 {
            return Err(PagingError::NotMapped);
        }
        if pdpte & PAGE_USER == 0 || pdpte & PAGE_LARGE != 0 {
            return Err(PagingError::UserAccessConflict);
        }

        let pd = self.table_pointer(pdpte & PHYSICAL_ADDRESS_MASK)?;
        let pde = PageMapper::read_entry(pd, ((virtual_address >> 21) & 0x1FF) as usize);
        if pde & PAGE_PRESENT == 0 {
            return Err(PagingError::NotMapped);
        }
        if pde & PAGE_USER == 0 || pde & PAGE_LARGE != 0 {
            return Err(PagingError::UserAccessConflict);
        }

        let pt = self.table_pointer(pde & PHYSICAL_ADDRESS_MASK)?;
        let index = ((virtual_address >> 12) & 0x1FF) as usize;
        let pte = PageMapper::read_entry(pt, index);
        if pte & PAGE_PRESENT == 0 {
            return Err(PagingError::NotMapped);
        }
        if pte & PAGE_USER == 0 {
            return Err(PagingError::UserAccessConflict);
        }

        // Read CR3 before mutating the PTE. If the active root cannot be
        // validated, leave the mapping intact rather than risk a stale TLB entry.
        let active_root = PageMapper::current()?.root_physical;
        PageMapper::write_entry(pt, index, 0);
        // An inactive address space is flushed by the scheduler's CR3 reload
        // before it can run again; PCID is disabled in this kernel.
        if active_root == self.root_physical {
            unsafe {
                asm!("invlpg [{}]", in(reg) virtual_address, options(nostack, preserves_flags));
            }
        }
        Ok(())
    }

    /// Finds a free contiguous range in the reserved shared-memory arena.
    pub fn find_shared_mapping_range(&self, byte_length: usize) -> Result<u64, PagingError> {
        if byte_length == 0 {
            return Err(PagingError::InvalidAddress);
        }
        let rounded = (byte_length as u64)
            .checked_add(PAGE_SIZE - 1)
            .ok_or(PagingError::AddressOverflow)?
            & !(PAGE_SIZE - 1);
        let arena_end = SHARED_ARENA_BASE
            .checked_add(SHARED_ARENA_SIZE)
            .filter(|end| *end <= USER_CANONICAL_LIMIT)
            .ok_or(PagingError::AddressOverflow)?;
        let mut candidate = SHARED_ARENA_BASE;
        while candidate
            .checked_add(rounded)
            .is_some_and(|end| end <= arena_end)
        {
            let mut offset = 0;
            let mut free = true;
            while offset < rounded {
                let address = candidate
                    .checked_add(offset)
                    .ok_or(PagingError::AddressOverflow)?;
                if self.translate(address)?.is_some() {
                    free = false;
                    break;
                }
                offset += PAGE_SIZE;
            }
            if free {
                return Ok(candidate);
            }
            candidate = candidate
                .checked_add(SHARED_MAPPING_ALIGNMENT)
                .ok_or(PagingError::AddressOverflow)?;
        }
        Err(PagingError::NoVirtualRegion)
    }

    /// Maps HHDM virtual frame addresses as shared user pages. The caller retains
    /// ownership of every frame; a partial mapping is rolled back before error.
    pub fn map_user_shared_frames(
        &mut self,
        virtual_base: u64,
        frames: &[u64],
        writable: bool,
    ) -> Result<(), PagingError> {
        if frames.is_empty()
            || virtual_base < SHARED_ARENA_BASE
            || virtual_base & (SHARED_MAPPING_ALIGNMENT - 1) != 0
        {
            return Err(PagingError::InvalidAddress);
        }
        let byte_length = (frames.len() as u64)
            .checked_mul(PAGE_SIZE)
            .ok_or(PagingError::AddressOverflow)?;
        let end = virtual_base
            .checked_add(byte_length)
            .ok_or(PagingError::AddressOverflow)?;
        if end > SHARED_ARENA_BASE + SHARED_ARENA_SIZE || end > USER_CANONICAL_LIMIT {
            return Err(PagingError::NoVirtualRegion);
        }
        for (index, frame_virtual) in frames.iter().copied().enumerate() {
            if frame_virtual == 0 || frame_virtual & (PAGE_SIZE - 1) != 0 {
                if self.unmap_user_pages(virtual_base, index).is_err() {
                    return Err(PagingError::AddressSpaceCleanupFailed);
                }
                return Err(PagingError::UnalignedAddress);
            }
            let physical = match frame_virtual.checked_sub(self.hhdm_offset) {
                Some(value) if value != 0 && value & !PHYSICAL_ADDRESS_MASK == 0 => value,
                _ => {
                    if self.unmap_user_pages(virtual_base, index).is_err() {
                        return Err(PagingError::AddressSpaceCleanupFailed);
                    }
                    return Err(PagingError::PhysicalAddressOutOfRange);
                }
            };
            let address = virtual_base
                .checked_add((index as u64) * PAGE_SIZE)
                .ok_or(PagingError::AddressOverflow)?;
            if let Err(error) =
                self.map_user_page_with_permissions(address, physical, writable, false)
            {
                if self.unmap_user_pages(virtual_base, index).is_err() {
                    return Err(PagingError::AddressSpaceCleanupFailed);
                }
                return Err(error);
            }
            let permissions_match = matches!(self.is_user_accessible(address), Ok(true))
                && matches!(self.is_user_writable(address), Ok(value) if value == writable)
                && matches!(self.is_user_executable(address), Ok(false));
            if !permissions_match {
                if self.unmap_user_pages(virtual_base, index + 1).is_err() {
                    return Err(PagingError::AddressSpaceCleanupFailed);
                }
                return Err(PagingError::VerificationFailed);
            }
        }
        Ok(())
    }

    /// Removes a complete shared mapping. Frames remain owned by the object.
    pub fn unmap_user_pages(
        &mut self,
        virtual_base: u64,
        page_count: usize,
    ) -> Result<(), PagingError> {
        if virtual_base & (PAGE_SIZE - 1) != 0 {
            return Err(PagingError::UnalignedAddress);
        }
        for index in 0..page_count {
            let address = virtual_base
                .checked_add((index as u64) * PAGE_SIZE)
                .ok_or(PagingError::AddressOverflow)?;
            // Rollback may already have removed part of a prefix. Missing
            // leaves are safe to skip; malformed page-table paths still fail.
            if self.translate(address)?.is_some() {
                self.unmap_user_page(address)?;
            }
        }
        Ok(())
    }

    pub fn translate(&self, virtual_address: u64) -> Result<Option<u64>, PagingError> {
        PageMapper {
            root_physical: self.root_physical,
            hhdm_offset: self.hhdm_offset,
        }
        .translate(virtual_address)
    }

    pub fn is_user_executable(&self, virtual_address: u64) -> Result<bool, PagingError> {
        PageMapper {
            root_physical: self.root_physical,
            hhdm_offset: self.hhdm_offset,
        }
        .is_user_executable(virtual_address)
    }

    pub fn is_user_writable(&self, virtual_address: u64) -> Result<bool, PagingError> {
        PageMapper {
            root_physical: self.root_physical,
            hhdm_offset: self.hhdm_offset,
        }
        .is_user_writable(virtual_address)
    }

    pub fn is_user_accessible(&self, virtual_address: u64) -> Result<bool, PagingError> {
        PageMapper {
            root_physical: self.root_physical,
            hhdm_offset: self.hhdm_offset,
        }
        .is_user_accessible(virtual_address)
    }

    fn owned_table_count(&self) -> usize {
        self.owned_table_count
    }

    fn root_physical(&self) -> u64 {
        self.root_physical
    }

    /// Activates this address space by loading its validated physical PML4 into CR3.
    pub fn activate(&self) {
        let _ = activate_root_physical(self.root_physical);
    }
}

/// Returns the physical PML4 currently loaded in CR3.
pub fn current_root_physical() -> Result<u64, PagingError> {
    Ok(PageMapper::current()?.root_physical)
}

/// Switches to a page-table root previously allocated by the physical allocator.
pub fn activate_root_physical(root_physical: u64) -> Result<(), PagingError> {
    if root_physical == 0 || root_physical & (PAGE_SIZE - 1) != 0 {
        return Err(PagingError::UnalignedAddress);
    }
    if root_physical & !PHYSICAL_ADDRESS_MASK != 0 {
        return Err(PagingError::PhysicalAddressOutOfRange);
    }

    unsafe {
        asm!(
            "mov cr3, {}",
            in(reg) root_physical,
            options(nostack, preserves_flags),
        );
    }
    Ok(())
}

/// Checks that every page touched by a bounded user buffer has U/S permissions
/// in the currently active address space.
pub fn current_user_range_accessible(start: u64, length: usize) -> bool {
    current_user_range_has_permission(start, length, false)
}

fn strided_range_end_offset(
    row_stride: usize,
    row_offset: usize,
    row_length: usize,
    row_count: usize,
) -> Option<usize> {
    let row_end = row_offset.checked_add(row_length)?;
    if row_end > row_stride {
        return None;
    }
    row_stride
        .checked_mul(row_count - 1)?
        .checked_add(row_end)
}

fn strided_range_pages_accessible(
    start: u64,
    row_stride: usize,
    row_offset: usize,
    row_length: usize,
    row_count: usize,
    mut page_is_accessible: impl FnMut(u64) -> bool,
) -> bool {
    if row_count == 0 || row_length == 0 {
        return true;
    }
    if start == 0 || start & (1 << 47) != 0 {
        return false;
    }

    let Some(last_end_offset) =
        strided_range_end_offset(row_stride, row_offset, row_length, row_count)
    else {
        return false;
    };
    let Some(end) = start.checked_add(last_end_offset as u64) else {
        return false;
    };
    if end <= start || end > (1u64 << 47) {
        return false;
    }

    let mut previous_page = None;
    for row in 0..row_count {
        let Some(row_delta) = row_stride.checked_mul(row) else {
            return false;
        };
        let Some(row_start) = start
            .checked_add(row_offset as u64)
            .and_then(|address| address.checked_add(row_delta as u64))
        else {
            return false;
        };
        let Some(row_end) = row_start.checked_add(row_length as u64) else {
            return false;
        };
        let mut page = row_start & !(PAGE_SIZE - 1);
        let last_page = (row_end - 1) & !(PAGE_SIZE - 1);

        loop {
            if previous_page != Some(page) {
                if !page_is_accessible(page) {
                    return false;
                }
                previous_page = Some(page);
            }
            if page == last_page {
                break;
            }
            let Some(next_page) = page.checked_add(PAGE_SIZE) else {
                return false;
            };
            page = next_page;
        }
    }

    true
}

/// Checks only the pages touched by a sequence of equally sized user-memory rows.
///
/// Rows must be ordered and non-overlapping. Pages shared by adjacent rows are
/// checked once, so narrow damage rectangles do not require validating the
/// untouched portions of the backing surface.
pub fn current_user_strided_range_accessible(
    start: u64,
    row_stride: usize,
    row_offset: usize,
    row_length: usize,
    row_count: usize,
) -> bool {
    if row_count == 0 || row_length == 0 {
        return true;
    }
    let Some(last_end_offset) =
        strided_range_end_offset(row_stride, row_offset, row_length, row_count)
    else {
        return false;
    };
    let Some(end) = start.checked_add(last_end_offset as u64) else {
        return false;
    };
    if start == 0 || start & (1 << 47) != 0 || end <= start || end > (1u64 << 47) {
        return false;
    }

    let mapper = match PageMapper::current() {
        Ok(mapper) => mapper,
        Err(_) => return false,
    };
    strided_range_pages_accessible(
        start,
        row_stride,
        row_offset,
        row_length,
        row_count,
        |page| matches!(mapper.is_user_accessible(page), Ok(true)),
    )
}

/// Checks that every page touched by a bounded user output buffer is user-writable.
pub fn current_user_range_writable(start: u64, length: usize) -> bool {
    current_user_range_has_permission(start, length, true)
}

fn current_user_range_has_permission(start: u64, length: usize, writable: bool) -> bool {
    if length == 0 {
        return true;
    }
    if start == 0 || start & (1 << 47) != 0 {
        return false;
    }

    let Some(end) = start.checked_add(length as u64) else {
        return false;
    };
    if end <= start || end > (1u64 << 47) {
        return false;
    }

    let mapper = match PageMapper::current() {
        Ok(mapper) => mapper,
        Err(_) => return false,
    };
    let mut page = start & !(PAGE_SIZE - 1);
    let last_page = (end - 1) & !(PAGE_SIZE - 1);

    loop {
        let permitted = if writable {
            matches!(mapper.is_user_writable(page), Ok(true))
        } else {
            matches!(mapper.is_user_accessible(page), Ok(true))
        };
        if !permitted {
            return false;
        }
        if page == last_page {
            return true;
        }
        let Some(next_page) = page.checked_add(PAGE_SIZE) else {
            return false;
        };
        page = next_page;
    }
}

pub fn error_message(error: PagingError) -> &'static [u8] {
    match error {
        PagingError::UnsupportedFiveLevelPaging => b"five-level paging is unsupported",
        PagingError::InvalidAddress => b"invalid paging address",
        PagingError::UnalignedAddress => b"unaligned paging address",
        PagingError::PhysicalAddressOutOfRange => b"paging physical address out of range",
        PagingError::AddressOverflow => b"paging address overflow",
        PagingError::OutOfMemory => b"paging allocator exhausted",
        PagingError::AlreadyMapped => b"page already mapped",
        PagingError::NotMapped => b"page is not mapped",
        PagingError::HugePageConflict => b"page-table huge-page conflict",
        PagingError::ReadOnlyIntermediate => b"page-table intermediate is read-only",
        PagingError::UserAccessConflict => b"user mapping conflicts with supervisor table",
        PagingError::NoVirtualRegion => b"no virtual address region available",
        PagingError::VerificationFailed => b"paging verification failed",
        PagingError::AddressSpaceCreationFailed => b"independent address-space creation failed",
        PagingError::AddressSpaceKernelMappingFailed => {
            b"independent address-space kernel mapping check failed"
        }
        PagingError::AddressSpaceUserMappingFailed => {
            b"independent address-space user mapping check failed"
        }
        PagingError::AddressSpaceUnmapFailed => b"independent address-space unmap check failed",
        PagingError::AddressSpaceCleanupFailed => b"independent address-space cleanup check failed",
    }
}

impl Drop for AddressSpace {
    fn drop(&mut self) {
        // Be defensive if CR3 switching is added later: leaking an active root is
        // safer than returning any of its paging structures to the allocator.
        let active_cr3: u64;
        unsafe {
            asm!(
                "mov {}, cr3",
                out(reg) active_cr3,
                options(nomem, nostack, preserves_flags),
            );
        }
        if active_cr3 & PHYSICAL_ADDRESS_MASK == self.root_physical {
            return;
        }

        let mut owner_page = self.owned_table_head;
        while let Some(owner) = owner_page {
            let owner_pointer = owner.as_ptr();
            let next = unsafe { NonNull::new((*owner_pointer).next) };
            let count = unsafe { (*owner_pointer).count };
            for index in 0..count {
                let page = unsafe { (*owner_pointer).entries[index] as *mut u8 };
                if let Some(page) = NonNull::new(page) {
                    unsafe {
                        let _ = memory::free_page(page);
                    }
                }
            }
            unsafe {
                let _ = memory::free_page(owner.cast::<u8>());
            }
            owner_page = next;
        }
        unsafe {
            let _ = memory::free_page(self.root_page);
        }
    }
}

fn is_canonical(address: u64) -> bool {
    let sign = (address >> 47) & 1;
    let upper = address >> 48;

    if sign == 0 {
        upper == 0
    } else {
        upper == 0xFFFF
    }
}

fn invalidate_page(virtual_address: u64) {
    unsafe {
        asm!(
            "invlpg [{}]",
            in(reg) virtual_address,
            options(nostack, preserves_flags),
        );
    }
}

#[cfg(feature = "smp-test-hooks")]
pub fn allocation_failure_self_test() -> bool {
    use crate::user_mapping::{MapFailure, MapOperation, map_transaction};

    const TEST_VIRTUAL_BASE: u64 = 0x0000_0000_4000_0000;
    let baseline = memory::allocated_page_count();

    memory::set_allocation_failure_after_for_test(0);
    let root_result = AddressSpace::new();
    memory::set_allocation_failure_after_for_test(usize::MAX);
    if !matches!(root_result, Err(PagingError::OutOfMemory))
        || memory::allocated_page_count() != baseline
    {
        return false;
    }

    let mut address_space = match AddressSpace::new() {
        Ok(address_space) => address_space,
        Err(_) => return false,
    };
    let backing = match memory::allocate_zeroed_page() {
        Some(page) => page,
        None => return false,
    };
    let Some(backing_physical) = (backing.as_ptr() as u64).checked_sub(memory::hhdm_offset())
    else {
        unsafe {
            let _ = memory::free_page(backing);
        }
        return false;
    };

    // The first intermediate table is allocated; the next table allocation
    // fails. Dropping this inactive address space must reclaim its partial tree.
    memory::set_allocation_failure_after_for_test(2);
    let partial_table_result = address_space.map_user_page(TEST_VIRTUAL_BASE, backing_physical);
    memory::set_allocation_failure_after_for_test(usize::MAX);
    drop(address_space);
    let backing_released = unsafe { memory::free_page(backing).is_ok() };
    if !matches!(partial_table_result, Err(PagingError::OutOfMemory))
        || !backing_released
        || memory::allocated_page_count() != baseline
    {
        return false;
    }

    // Fail after one, two, and three complete page mappings. The first
    // mapping allocates three intermediate tables; subsequent adjacent pages
    // reuse that tree, so each failure lands on a distinct backing-page
    // allocation after a progressively larger partial mapping.
    for failure_after in 5..=7 {
        let mut address_space = match AddressSpace::new() {
            Ok(address_space) => address_space,
            Err(_) => return false,
        };
        let mut owners = [None; 4];
        memory::set_allocation_failure_after_for_test(failure_after);
        let mapping = map_transaction(
            &mut owners,
            0,
            4,
            || memory::allocate_zeroed_page().ok_or(PagingError::OutOfMemory),
            |operation, offset, owner| {
                let virtual_address = TEST_VIRTUAL_BASE + offset as u64 * PAGE_SIZE;
                match operation {
                    MapOperation::Map => {
                        let page = owner.ok_or(PagingError::VerificationFailed)?;
                        let physical = (page.as_ptr() as u64)
                            .checked_sub(memory::hhdm_offset())
                            .ok_or(PagingError::AddressOverflow)?;
                        address_space.map_user_page(virtual_address, physical)
                    }
                    MapOperation::Unmap => address_space.unmap_user_page(virtual_address),
                }
            },
            |page| unsafe { memory::free_page(page) }.map_err(|_| page),
        );
        memory::set_allocation_failure_after_for_test(usize::MAX);

        let Ok(mapping) = mapping else {
            return false;
        };
        let expected_mapped = failure_after - 4;
        let rollback_passed = mapping.failure
            == Some(MapFailure::Allocation(PagingError::OutOfMemory))
            && mapping.allocated_pages == expected_mapped
            && mapping.mapped_pages == expected_mapped
            && mapping.released_pages == expected_mapped
            && mapping.retained_pages == 0
            && !mapping.quarantined
            && owners.iter().all(Option::is_none);
        drop(address_space);
        if !rollback_passed || memory::allocated_page_count() != baseline {
            return false;
        }
    }

    let mut address_space = match AddressSpace::new() {
        Ok(address_space) => address_space,
        Err(_) => return false,
    };
    let mut owners = [None, None];
    memory::set_allocation_failure_after_for_test(5);
    let quarantine = map_transaction(
        &mut owners,
        0,
        2,
        || memory::allocate_zeroed_page().ok_or(PagingError::OutOfMemory),
        |operation, offset, owner| {
            let virtual_address = TEST_VIRTUAL_BASE + offset as u64 * PAGE_SIZE;
            match operation {
                MapOperation::Map => {
                    let page = owner.ok_or(PagingError::VerificationFailed)?;
                    let physical = (page.as_ptr() as u64)
                        .checked_sub(memory::hhdm_offset())
                        .ok_or(PagingError::AddressOverflow)?;
                    address_space.map_user_page(virtual_address, physical)
                }
                // Deliberately withhold rollback confirmation. The owner must
                // remain charged until the inactive address space is destroyed.
                MapOperation::Unmap => Err(PagingError::VerificationFailed),
            }
        },
        |page| unsafe { memory::free_page(page) }.map_err(|_| page),
    );
    memory::set_allocation_failure_after_for_test(usize::MAX);

    let Ok(quarantine) = quarantine else {
        return false;
    };
    let quarantine_passed = quarantine.failure
        == Some(MapFailure::Allocation(PagingError::OutOfMemory))
        && quarantine.retained_pages == 1
        && quarantine.released_pages == 0
        && quarantine.quarantined
        && owners[0]
            .is_some_and(|page| !memory::page_is_reclaimed_for_test(page.as_ptr() as usize));
    drop(address_space);
    if !quarantine_passed || memory::allocated_page_count() != baseline + 1 {
        return false;
    }

    let Some(retained) = owners[0].take() else {
        return false;
    };
    let released = unsafe { memory::free_page(retained).is_ok() };
    released && memory::allocated_page_count() == baseline
}

/// Uses the active Limine-provided four-level page tables for the earliest
/// virtual-memory self-test. A later VM bootstrap will own a fresh CR3 root.
pub fn initialize_and_test() -> Result<PagingSummary, PagingError> {
    let mapper = PageMapper::current()?;

    let page = memory::allocate_zeroed_page().ok_or(PagingError::OutOfMemory)?;
    let virtual_alias = page.as_ptr() as u64;
    let physical_address = virtual_alias
        .checked_sub(mapper.hhdm_offset)
        .ok_or(PagingError::AddressOverflow)?;

    if physical_address & (PAGE_SIZE - 1) != 0 {
        return Err(PagingError::UnalignedAddress);
    }

    let test_virtual = mapper.find_unused_test_address()?;
    mapper.map_page(test_virtual, physical_address, PAGE_WRITABLE)?;

    let mapped_pointer = test_virtual as *mut u64;
    unsafe {
        mapped_pointer.write_volatile(0x5348_494E_5550_4147);
        mapped_pointer
            .add(511)
            .write_volatile(0x5041_4745_5445_5354);
    }

    let first = unsafe { mapped_pointer.read_volatile() };
    let last = unsafe { mapped_pointer.add(511).read_volatile() };
    if first != 0x5348_494E_5550_4147 || last != 0x5041_4745_5445_5354 {
        return Err(PagingError::VerificationFailed);
    }

    let translated = mapper
        .translate(test_virtual + 8)?
        .ok_or(PagingError::VerificationFailed)?;
    if translated != physical_address + 8 {
        return Err(PagingError::VerificationFailed);
    }

    mapper.unmap_page(test_virtual)?;

    if mapper.translate(test_virtual)?.is_some() {
        return Err(PagingError::VerificationFailed);
    }

    // Verify that the original HHDM alias still accesses the same physical page.
    let original_pointer = page.as_ptr().cast::<u64>();
    if unsafe { original_pointer.read_volatile() } != first
        || unsafe { original_pointer.add(511).read_volatile() } != last
    {
        return Err(PagingError::VerificationFailed);
    }

    let user_region = mapper.find_unused_user_address()?;
    let user_virtual = user_region
        .checked_add(PAGE_SIZE)
        .ok_or(PagingError::AddressOverflow)?;
    let supervisor_virtual = user_region
        .checked_add(PAGE_SIZE * 2)
        .ok_or(PagingError::AddressOverflow)?;

    // Exercise both permissions under the same user-enabled ancestors. The
    // supervisor leaf must remain inaccessible from CPL 3 because its own U/S
    // bit is clear, even though its parent entries are user-accessible.
    mapper.map_page(
        user_virtual,
        physical_address,
        PAGE_USER | PAGE_WRITABLE | PAGE_NO_EXECUTE,
    )?;
    mapper.map_page(
        supervisor_virtual,
        physical_address,
        PAGE_WRITABLE | PAGE_NO_EXECUTE,
    )?;

    let user_translation = mapper
        .translate(user_virtual)?
        .ok_or(PagingError::VerificationFailed)?;
    let supervisor_translation = mapper
        .translate(supervisor_virtual)?
        .ok_or(PagingError::VerificationFailed)?;
    if user_translation != physical_address
        || supervisor_translation != physical_address
        || !mapper.is_user_accessible(user_virtual)?
        || mapper.is_user_accessible(supervisor_virtual)?
    {
        return Err(PagingError::VerificationFailed);
    }

    // Re-protecting a supervisor leaf under user-enabled ancestors must not
    // reject the safe mapping or widen the leaf's U/S permission.
    mapper.protect_page(
        supervisor_virtual,
        physical_address,
        PAGE_PRESENT | PAGE_WRITABLE | PAGE_NO_EXECUTE,
    )?;
    if !mapper.is_user_accessible(user_virtual)? || mapper.is_user_accessible(supervisor_virtual)? {
        return Err(PagingError::VerificationFailed);
    }

    mapper.unmap_page(user_virtual)?;
    mapper.unmap_page(supervisor_virtual)?;
    if mapper.translate(user_virtual)?.is_some()
        || mapper.translate(supervisor_virtual)?.is_some()
        || mapper.is_user_accessible(user_virtual)?
        || mapper.is_user_accessible(supervisor_virtual)?
    {
        return Err(PagingError::VerificationFailed);
    }

    if !matches!(
        mapper.map_page(test_virtual, physical_address, PAGE_USER | PAGE_WRITABLE),
        Err(PagingError::InvalidAddress)
    ) {
        return Err(PagingError::VerificationFailed);
    }

    // A user mapping must not promote a pre-existing supervisor-only branch.
    let protected_region = mapper.find_unused_user_address()?;
    let protected_supervisor = protected_region
        .checked_add(PAGE_SIZE)
        .ok_or(PagingError::AddressOverflow)?;
    let rejected_user = protected_region
        .checked_add(PAGE_SIZE * 2)
        .ok_or(PagingError::AddressOverflow)?;
    mapper.map_page(
        protected_supervisor,
        physical_address,
        PAGE_WRITABLE | PAGE_NO_EXECUTE,
    )?;
    if !matches!(
        mapper.map_page(
            rejected_user,
            physical_address,
            PAGE_USER | PAGE_WRITABLE | PAGE_NO_EXECUTE,
        ),
        Err(PagingError::UserAccessConflict)
    ) || mapper.is_user_accessible(protected_supervisor)?
        || mapper.is_user_accessible(rejected_user)?
        || mapper.translate(rejected_user)?.is_some()
    {
        return Err(PagingError::VerificationFailed);
    }
    mapper.unmap_page(protected_supervisor)?;

    // Exercise a separate CR3 root without ever making it active. It must
    // share supervisor kernel mappings while keeping its user half isolated.
    let reclaimed_before = memory::reclaimed_page_count();
    let backing_page = TemporaryPage::allocate()?;
    let backing_virtual = backing_page.as_ptr() as u64;
    let backing_physical = backing_virtual
        .checked_sub(mapper.hhdm_offset)
        .ok_or(PagingError::AddressOverflow)?;
    let kernel_text_virtual = initialize_and_test as *const () as usize as u64;
    let kernel_text_physical = mapper
        .translate(kernel_text_virtual)?
        .ok_or(PagingError::VerificationFailed)?;
    let isolated_region = mapper.find_unused_user_address()?;
    let isolated_user_virtual = isolated_region
        .checked_add(PAGE_SIZE)
        .ok_or(PagingError::AddressOverflow)?;

    let mut address_space =
        AddressSpace::new().map_err(|_| PagingError::AddressSpaceCreationFailed)?;
    if address_space.root_physical() == mapper.root_physical
        || address_space.translate(kernel_text_virtual)? != Some(kernel_text_physical)
        || address_space.translate(backing_virtual)? != Some(backing_physical)
        || address_space.is_user_accessible(kernel_text_virtual)?
        || address_space.is_user_accessible(backing_virtual)?
        || address_space.translate(isolated_user_virtual)?.is_some()
    {
        return Err(PagingError::AddressSpaceKernelMappingFailed);
    }

    address_space
        .map_user_page(isolated_user_virtual, backing_physical)
        .map_err(|_| PagingError::AddressSpaceUserMappingFailed)?;
    if address_space.translate(isolated_user_virtual)? != Some(backing_physical)
        || !address_space.is_user_accessible(isolated_user_virtual)?
        || mapper.translate(isolated_user_virtual)?.is_some()
        || address_space.owned_table_count() != 3
    {
        return Err(PagingError::AddressSpaceUserMappingFailed);
    }

    address_space
        .unmap_user_page(isolated_user_virtual)
        .map_err(|_| PagingError::AddressSpaceUnmapFailed)?;
    if address_space.translate(isolated_user_virtual)?.is_some()
        || address_space.is_user_accessible(isolated_user_virtual)?
    {
        return Err(PagingError::AddressSpaceUnmapFailed);
    }
    let address_space_root = address_space.root_physical();
    drop(address_space);
    drop(backing_page);

    let active_after_test = PageMapper::current()?;
    if active_after_test.root_physical != mapper.root_physical
        || active_after_test.translate(kernel_text_virtual)? != Some(kernel_text_physical)
        || active_after_test
            .translate(isolated_user_virtual)?
            .is_some()
        || memory::reclaimed_page_count() < reclaimed_before
    {
        return Err(PagingError::AddressSpaceCleanupFailed);
    }

    Ok(PagingSummary {
        virtual_address: test_virtual,
        physical_address,
        user_virtual_address: user_virtual,
        supervisor_virtual_address: supervisor_virtual,
        address_space_root,
        isolated_user_address: isolated_user_virtual,
    })
}

const MAX_TEMP_MAPPING_SIZE: usize = 1024 * 1024;

/// A reserved, temporary virtual window for reading physical firmware/MMIO
/// ranges that are not necessarily part of Limine's direct physical map.
pub struct MappingWindow {
    mapper: PageMapper,
    base: u64,
}

impl MappingWindow {
    pub fn new() -> Result<Self, PagingError> {
        let mapper = PageMapper::current()?;
        let base = mapper.find_unused_test_address()?;

        // Reserve this PML4 slot now. Creating several windows before mapping
        // their first page must not cause them to select the same address.
        let root = mapper.table_pointer(mapper.root_physical)?;
        let pml4_index = ((base >> 39) & 0x1FF) as usize;
        let pdpt = mapper.ensure_child(root, pml4_index, false)?;
        let pd = mapper.ensure_child(pdpt, 0, false)?;
        let _pt = mapper.ensure_child(pd, 0, false)?;

        Ok(Self { mapper, base })
    }

    /// Maps a physical range at the beginning of this window.
    ///
    /// The returned guard removes the temporary page mappings when dropped.
    /// The physical range itself must be validated by the caller before use.
    pub fn map(&self, physical_address: u64, length: usize) -> Result<MappedRange, PagingError> {
        self.map_with_flags(physical_address, length, PAGE_WRITABLE)
    }

    /// Maps a device register range with cache-disable and write-through
    /// attributes. On x86's reset PAT layout, PCD|PWT selects uncacheable.
    pub fn map_uncached(
        &self,
        physical_address: u64,
        length: usize,
    ) -> Result<MappedRange, PagingError> {
        self.map_with_flags(
            physical_address,
            length,
            PAGE_WRITABLE | PAGE_WRITE_THROUGH | PAGE_CACHE_DISABLE,
        )
    }

    fn map_with_flags(
        &self,
        physical_address: u64,
        length: usize,
        flags: u64,
    ) -> Result<MappedRange, PagingError> {
        if length == 0 || length > MAX_TEMP_MAPPING_SIZE {
            return Err(PagingError::InvalidAddress);
        }

        let physical_page = physical_address & !(PAGE_SIZE - 1);
        let page_offset = (physical_address - physical_page) as usize;
        let mapped_length = page_offset
            .checked_add(length)
            .ok_or(PagingError::AddressOverflow)?;
        let rounded_length = mapped_length
            .checked_add(PAGE_SIZE as usize - 1)
            .ok_or(PagingError::AddressOverflow)?;
        let page_count = rounded_length / PAGE_SIZE as usize;

        let mut mapped = 0usize;

        for index in 0..page_count {
            let page_offset = (index as u64)
                .checked_mul(PAGE_SIZE)
                .ok_or(PagingError::AddressOverflow)?;
            let virtual_page = self
                .base
                .checked_add(page_offset)
                .ok_or(PagingError::AddressOverflow)?;
            let physical_page = physical_page
                .checked_add(page_offset)
                .ok_or(PagingError::AddressOverflow)?;

            if let Err(error) = self.mapper.map_page(virtual_page, physical_page, flags) {
                for rollback in 0..mapped {
                    let rollback_address = self.base + (rollback as u64) * PAGE_SIZE;
                    let _ = self.mapper.unmap_page(rollback_address);
                }

                return Err(error);
            }

            mapped += 1;
        }

        Ok(MappedRange {
            mapper: self.mapper,
            virtual_base: self.base,
            offset: page_offset,
            page_count,
        })
    }
}

/// RAII guard for a temporary physical-memory mapping.
pub struct MappedRange {
    mapper: PageMapper,
    virtual_base: u64,
    offset: usize,
    page_count: usize,
}

impl MappedRange {
    pub fn as_ptr(&self) -> *const u8 {
        (self.virtual_base + self.offset as u64) as *const u8
    }
}

impl Drop for MappedRange {
    fn drop(&mut self) {
        for index in 0..self.page_count {
            let virtual_address = self.virtual_base + (index as u64) * PAGE_SIZE;
            let _ = self.mapper.unmap_page(virtual_address);
        }
    }
}

#[cfg(test)]
mod strided_user_range_tests {
    use super::{strided_range_end_offset, strided_range_pages_accessible, PAGE_SIZE};

    #[test]
    fn extracts_pat_index_from_4k_and_large_page_leaves() {
        use super::{mapping_pat_index, PAGE_CACHE_DISABLE, PAGE_LARGE, PAGE_PAT_4K, PAGE_PAT_LARGE, PAGE_PRESENT, PAGE_WRITE_THROUGH};

        let mut entries = [PAGE_PRESENT, PAGE_PRESENT, PAGE_PRESENT, PAGE_PRESENT];
        assert_eq!(mapping_pat_index(entries), Some(0));

        entries[3] |= PAGE_PAT_4K | PAGE_CACHE_DISABLE | PAGE_WRITE_THROUGH;
        assert_eq!(mapping_pat_index(entries), Some(7));

        entries = [PAGE_PRESENT, PAGE_PRESENT | PAGE_LARGE | PAGE_PAT_LARGE | PAGE_CACHE_DISABLE, 0, 0];
        assert_eq!(mapping_pat_index(entries), Some(6));

        entries = [PAGE_PRESENT, PAGE_PRESENT, PAGE_PRESENT | PAGE_LARGE | PAGE_PAT_LARGE | PAGE_WRITE_THROUGH, 0];
        assert_eq!(mapping_pat_index(entries), Some(5));
    }

    #[test]
    fn missing_mapping_has_no_pat_index() {
        use super::{mapping_pat_index, PAGE_PRESENT};
        assert_eq!(mapping_pat_index([PAGE_PRESENT, PAGE_PRESENT, 0, 0]), None);
        assert_eq!(mapping_pat_index([0, PAGE_PRESENT, PAGE_PRESENT, PAGE_PRESENT]), None);
    }

    #[test]
    fn strided_range_end_is_bounded_to_each_row() {
        assert_eq!(strided_range_end_offset(64, 8, 16, 3), Some(152));
        assert_eq!(strided_range_end_offset(64, 48, 16, 1), Some(64));
        assert_eq!(strided_range_end_offset(64, 49, 16, 1), None);
        assert_eq!(strided_range_end_offset(64, 0, 65, 2), None);
    }

    #[test]
    fn strided_range_end_rejects_arithmetic_overflow() {
        assert_eq!(
            strided_range_end_offset(usize::MAX, 0, 1, usize::MAX),
            None
        );
        assert_eq!(
            strided_range_end_offset(usize::MAX, usize::MAX, 1, 1),
            None
        );
    }

    #[test]
    fn validates_only_pages_intersecting_damaged_rows() {
        let mut checked = alloc::vec::Vec::new();
        assert!(strided_range_pages_accessible(
            0x1000,
            0x2000,
            0,
            4,
            2,
            |page| {
                checked.push(page);
                true
            },
        ));
        assert_eq!(checked, [0x1000, 0x3000]);
    }

    #[test]
    fn checks_a_shared_page_only_once_and_rejects_an_inaccessible_page() {
        let mut checked = alloc::vec::Vec::new();
        assert!(!strided_range_pages_accessible(
            0x1FF0,
            24,
            0,
            24,
            2,
            |page| {
                checked.push(page);
                page != 0x2000
            },
        ));
        assert_eq!(checked, [0x1000, 0x2000]);
    }

    #[test]
    fn rejects_rows_that_extend_beyond_the_stride() {
        assert!(!strided_range_pages_accessible(
            0x1000,
            PAGE_SIZE as usize,
            PAGE_SIZE as usize - 4,
            8,
            2,
            |_| true,
        ));
    }
}
