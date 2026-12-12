pub mod block {
    pub const SECTOR_SIZE: usize = 512;
    #[derive(Clone, Copy, Debug, Eq, PartialEq)]
    pub enum BlockError { InvalidBufferLength, OutOfRange, ReadOnly, UnsupportedOperation, Timeout, DeviceError, NotReady }
    #[derive(Clone, Copy, Debug, Eq, PartialEq)]
    pub struct BlockDeviceInfo { pub capacity_sectors:u64, pub device_read_only:bool, pub flush_supported:bool }
    pub trait BlockDevice {
        fn info(&self)->Result<BlockDeviceInfo,BlockError>;
        fn read_sectors(&mut self, first_sector:u64, output:&mut[u8])->Result<(),BlockError>;
        fn write_sectors(&mut self, first_sector:u64, input:&[u8])->Result<(),BlockError>;
        fn flush(&mut self)->Result<(),BlockError>;
    }
}
#[path="../../../src/jfs.rs"] pub mod jfs;

#[cfg(test)]
mod tests {
    use super::{block::*,jfs::*};
    use std::vec;
    struct Disk { bytes:Vec<u8>, flushes:usize, flush_supported:bool }
    impl Disk { fn new(n:usize)->Self{Self{bytes:vec![0;n*SECTOR_SIZE],flushes:0,flush_supported:true}} }
    impl BlockDevice for Disk {
        fn info(&self)->Result<BlockDeviceInfo,BlockError>{Ok(BlockDeviceInfo{capacity_sectors:(self.bytes.len()/SECTOR_SIZE) as u64,device_read_only:false,flush_supported:self.flush_supported})}
        fn read_sectors(&mut self,lba:u64,out:&mut[u8])->Result<(),BlockError>{
            if out.len()%SECTOR_SIZE!=0{return Err(BlockError::InvalidBufferLength)}
            let s=(lba as usize).checked_mul(SECTOR_SIZE).ok_or(BlockError::OutOfRange)?;
            let e=s.checked_add(out.len()).ok_or(BlockError::OutOfRange)?;
            out.copy_from_slice(self.bytes.get(s..e).ok_or(BlockError::OutOfRange)?);Ok(())
        }
        fn write_sectors(&mut self,lba:u64,input:&[u8])->Result<(),BlockError>{
            if input.len()%SECTOR_SIZE!=0{return Err(BlockError::InvalidBufferLength)}
            let s=(lba as usize).checked_mul(SECTOR_SIZE).ok_or(BlockError::OutOfRange)?;
            let e=s.checked_add(input.len()).ok_or(BlockError::OutOfRange)?;
            self.bytes.get_mut(s..e).ok_or(BlockError::OutOfRange)?.copy_from_slice(input);Ok(())
        }
        fn flush(&mut self)->Result<(),BlockError>{if !self.flush_supported{return Err(BlockError::UnsupportedOperation)}self.flushes+=1;Ok(())}
    }

    #[test] fn geometry_is_checked_and_non_overlapping(){
        for sectors in [66_600,131_072,262_144,2_097_152,16_777_216] {
            let g=Geometry::calculate(sectors).unwrap();g.validate().unwrap();
            assert_eq!(g.data_start+g.data_blocks,g.backup_superblock);
            assert!(g.journal_blocks<=MAX_JOURNAL_BLOCKS);
        }
        assert_eq!(Geometry::calculate(66_601),Err(Error::InvalidPartition));
        assert_eq!(Geometry::calculate(512),Err(Error::TooSmall));
    }

    #[test] fn superblock_round_trip_and_checksum(){
        let g=Geometry::calculate(262_144).unwrap();
        let sb=Superblock{uuid:[0x42;16],clean:true,total_blocks:g.total_blocks,geometry:g,journal_head:0,journal_tail:0,transaction_sequence:7,generation:3,compatible_features:0,read_only_features:0,incompatible_features:0};
        let bytes=sb.encode().unwrap();assert_eq!(Superblock::decode(&bytes),Ok(sb));
        let mut bad=bytes;bad[80]^=1;assert_eq!(Superblock::decode(&bad),Err(Error::InvalidSuperblock));
    }

    #[test] fn inode_extent_bounds_are_validated(){
        let inode=Inode{number:2,generation:9,kind:1,flags:0,size:4096,allocated_blocks:1,parent:1,extent_count:1,extents:[Extent{logical_start:0,physical_start:100,block_count:1},Extent::default(),Extent::default(),Extent::default()]};
        let bytes=inode.encode().unwrap();assert_eq!(Inode::decode(&bytes,90,200),Ok(inode));
        assert_eq!(Inode::decode(&bytes,101,200),Err(Error::CorruptMetadata));
    }

    #[test] fn directory_records_validate_utf8_and_boundaries(){
        let mut b=[0u8;BLOCK_SIZE];b[0..8].copy_from_slice(&2u64.to_le_bytes());b[8..12].copy_from_slice(&1u32.to_le_bytes());
        b[13..15].copy_from_slice(&24u16.to_le_bytes());b[15]=3;b[16..19].copy_from_slice(b"abc");
        assert_eq!(parse_directory_record(&b,0).unwrap().unwrap().name,"abc");
        b[16]=0xff;assert_eq!(parse_directory_record(&b,0),Err(Error::CorruptMetadata));
        assert_eq!(parse_directory_record(&b,BLOCK_SIZE-8),Err(Error::CorruptMetadata));
    }

    #[test] fn format_mount_and_backup_superblock_recovery(){
        let mut d=Disk::new(262_144+64);
        let v=Volume::format(&mut d,8,262_144,[7;16]).unwrap();
        assert_eq!(v.info().partition_start_lba,8);assert_eq!(v.superblock().uuid,[7;16]);
        // Damage only the primary superblock; the independently checked backup remains usable.
        d.bytes[8*SECTOR_SIZE]^=0x40;
        let recovered=Volume::mount(&mut d,8,262_144).unwrap();
        assert_eq!(recovered.superblock().uuid,[7;16]);
    }

    #[test] fn formatter_requires_flush_before_any_write(){
        let mut d=Disk::new(262_144+32);d.flush_supported=false;
        assert_eq!(Volume::format(&mut d,8,262_144,[1;16]),Err(Error::FlushUnsupported));
        assert!(d.bytes.iter().all(|b|*b==0));
    }
}
