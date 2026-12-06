use crate::{bitmap::{BITS_PER_BLOCK, find_zero_bit, get_bit, set_bit}, error::{FsError, FsResult}, mem::BufferPooll, raw_device::{ RawDevice}, superblock::{ Superblock}};

fn alloc_bit<D: RawDevice>(bitmap_start: u32, bitmap_blocks:u32, cursor: &mut u32, pool: &BufferPooll, device: &mut D) -> FsResult<u32>{
    if bitmap_blocks <= 0 { 
        return Err(FsError::EINVAL)
    };

    let first_block = *cursor % bitmap_blocks;
    let mut buff = pool.take()?;
    for n in 0..bitmap_blocks{
        let current_block = (first_block + n) % bitmap_blocks;
        device.read(bitmap_start + current_block, &mut buff)?;
        match find_zero_bit(&buff, 0){
            Some(bit) => {
                set_bit(&mut buff, bit, true);
                device.write(bitmap_start + current_block, &buff)?;
                *cursor = current_block;
                return Ok(current_block * BITS_PER_BLOCK as u32 + bit as u32 )
            },
            None => continue,
        }
    }
    drop(buff);
    Err(FsError::ENOSPC)
}

fn free_bit<D: RawDevice>(bitmap_start: u32, bitmap_blocks:u32, bit: u32, pool: &BufferPooll, device: &mut D) -> FsResult<()>{
    let block = (bit / BITS_PER_BLOCK as u32) as u32;
    if block >= bitmap_blocks { 
        return Err(FsError::EINVAL) 
    };

    let shift = (bit % BITS_PER_BLOCK as u32) as usize;

    let mut buff = pool.take()?;
    device.read(bitmap_start + block, &mut buff)?;
    let is_free = get_bit(&buff, shift);
    if !is_free { 
        return Err(FsError::CORRUPT) 
    };

    set_bit(&mut buff, shift, false);
    device.write(bitmap_start + block, &buff)?;

    drop(buff);
    Ok(())
}

pub fn alloc_inode<D: RawDevice>(superblock: &mut Superblock, pool: &BufferPooll, device: &mut D)-> FsResult<u32>{
    let bit = alloc_bit(superblock.inode_bitmap_blocks_start, superblock.inode_bitmap_blocks, &mut superblock.inode_cursor, pool, device)?;
    superblock.free_inodes = superblock.free_inodes.checked_sub(1).ok_or(FsError::CORRUPT)?;
    
    let mut buff = pool.take()?;
    superblock.encode(&mut buff);

    device.write(0, &buff)?;
    drop(buff);

    Ok(bit + 1)
}

pub fn alloc_block<D: RawDevice>(superblock: &mut Superblock, pool: &BufferPooll, device: &mut D)-> FsResult<u32>{
    if superblock.free_blocks == 0 { 
        return Err(FsError::ENOSPC) 
    }
    let bit = alloc_bit(superblock.data_bitmap_blocks_start, superblock.data_bitmap_blocks, &mut superblock.block_cursor, pool, device)?;
    superblock.free_blocks = superblock.free_blocks.checked_sub(1).ok_or(FsError::CORRUPT)?;

    let shift = bit + superblock.data_table_start;
    
    let mut zeroed = pool.take()?;
    zeroed.fill(0);
    device.write_data(shift as u32, &zeroed)?;
    drop(zeroed);

    let mut buff = pool.take()?;
    superblock.encode(&mut buff);
    device.write(0, &buff)?;
    drop(buff);

    Ok(shift)
}

pub fn free_inode<D: RawDevice>(superblock: &mut Superblock, bit: u32, pool:&BufferPooll, device: &mut D) -> FsResult<()>{
    if bit < 1 || bit > superblock.total_inodes { 
        return Err(FsError::EINVAL) 
    };
    free_bit(superblock.inode_bitmap_blocks_start, superblock.inode_bitmap_blocks, bit - 1, pool, device)?;
    superblock.free_inodes += 1;

    let mut buff = pool.take()?;
    superblock.encode(&mut buff);
    device.write(0, & mut buff)?;
    drop(buff);
    Ok(())
}

pub fn free_block<D: RawDevice>(superblock: &mut Superblock, bit: u32, pool:&BufferPooll, device: &mut D) -> FsResult<()>{
    if bit < superblock.data_table_start || bit >= superblock.total_blocks { 
        return Err(FsError::EINVAL) 
    };

    free_bit(superblock.data_bitmap_blocks_start, superblock.data_bitmap_blocks, bit - superblock.data_table_start, pool, device)?;
    superblock.free_blocks += 1;

    let mut buff = pool.take()?;
    superblock.encode(&mut buff);
    device.write(0, & mut buff)?;
    drop(buff);
    Ok(())
}


#[cfg(test)]
mod test{
    use crate::{raw_device::BLOCK_SIZE, test_utils::{MIB, full_image}};
    use super::*;

    #[test]
    fn first_inode_returned_correctly() {
        let (mut img, pool, mut sb) = full_image("alloc_first_inode", 4 * MIB);

        assert_eq!(alloc_inode(&mut sb, &pool, &mut img), Ok(2));
        assert_eq!(pool.in_use(), 0);
    }

    #[test]
    fn first_block_returned_correctly() {
        let (mut img, pool, mut sb) = full_image("alloc_first_block", 4 * MIB);

        assert_eq!(alloc_block(&mut sb, &pool, &mut img), Ok(sb.data_table_start + 1));
        assert_eq!(pool.in_use(), 0);
    }

    #[test]
    fn alloc_return_released_block() {
        let (mut img, pool, mut sb) = full_image("released_block", 4 * MIB);
        let bit = alloc_block(&mut sb, &pool, &mut img).unwrap();
        free_block(&mut sb, bit, &pool, &mut img).unwrap();

        assert_eq!(alloc_block(&mut sb, &pool, &mut img).unwrap(), bit);
        assert_eq!(pool.in_use(), 0);
    }

    #[test]
    fn alloc_return_released_inode() {
        let (mut img, pool, mut sb) = full_image("released_inode", 4 * MIB);
        let bit = alloc_inode(&mut sb, &pool, &mut img).unwrap();
        free_inode(&mut sb, bit, &pool, &mut img).unwrap();

        assert_eq!(alloc_inode(&mut sb, &pool, &mut img).unwrap(), bit);
        assert_eq!(pool.in_use(), 0);
    }

    #[test]
    fn full_inode_bitmap_returns_enospc() {
        let (mut img, pool, mut sb) = full_image("inode_bitmap_returns_enospc", 4 * MIB);
        for _ in 0..sb.total_inodes - 1{
            alloc_inode(&mut sb, &pool, &mut img).unwrap();
        }
        assert_eq!(alloc_inode(&mut sb, &pool, &mut img), Err(FsError::ENOSPC));
        assert_eq!(pool.in_use(), 0);
    }

    #[test]
    fn full_block_bitmap_returns_enospc() {
        let (mut img, pool, mut sb) = full_image("block_bitmap_returns_enospc", 4 * MIB);
        let free_blocks = sb.free_blocks;
        for _ in 0..free_blocks {
            alloc_block(&mut sb, &pool, &mut img).unwrap();
        }
        assert_eq!(alloc_block(&mut sb, &pool, &mut img), Err(FsError::ENOSPC));
        assert_eq!(pool.in_use(), 0);
    }

    #[test]
    fn block_zeroed_when_allocated() {
        let (mut img, pool, mut sb) = full_image("zeroed_when_allocated", 4 * MIB);
        let mut bit = alloc_block(&mut sb, &pool, &mut img).unwrap();
        free_block(&mut sb, bit, &pool, &mut img).unwrap();
        let mut buff = pool.take().unwrap();
        buff.fill(0xff);
        img.write(bit, &buff).unwrap();
        bit = alloc_block(&mut sb, &pool, &mut img).unwrap();

        buff = pool.take().unwrap();
        img.read(bit, &mut buff).unwrap();

        assert!(buff.iter().all(|&b| b == 0));
        drop(buff);
        assert_eq!(pool.in_use(), 0);
    }


    #[test]
    fn double_block_free_returns_corrupt() {
        let (mut img, pool, mut sb) = full_image("double_block_free", 4 * MIB);
        let bit = alloc_block(&mut sb, &pool, &mut img).unwrap();
        free_block(&mut sb, bit, &pool, &mut img).unwrap();

        assert_eq!(free_block(&mut sb, bit, &pool, &mut img), Err(FsError::CORRUPT));
        assert_eq!(pool.in_use(), 0);
    }

    #[test]
    fn double_inode_free_returns_corrupt() {
        let (mut img, pool, mut sb) = full_image("double_inode_free", 4 * MIB);
        let bit = alloc_inode(&mut sb, &pool, &mut img).unwrap();
        free_inode(&mut sb, bit, &pool, &mut img).unwrap();

        assert_eq!(free_inode(&mut sb, bit, &pool, &mut img), Err(FsError::CORRUPT));
        assert_eq!(pool.in_use(), 0);
    }

    #[test]
    fn alloc_bit_starts_from_cursor_block_and_writes_where_it_reads() {
        let (mut img, pool, _sb) = full_image("alloc_bit_cursor", 4 * MIB);
        let start = 200;

        let mut buf = [0u8; BLOCK_SIZE] ;
        for bit in 0..3 { set_bit(&mut buf, bit, true); }
        img.write(start + 1, &buf).unwrap();

        let mut cursor = 1;
        let got = alloc_bit(start, 3, &mut cursor, &pool, &mut img).unwrap();
        assert_eq!(got, BITS_PER_BLOCK as u32 + 3);
        assert_eq!(cursor, 1);

        img.read(start + 1, &mut buf).unwrap();
        for bit in 0..4 { assert!(get_bit(&buf, bit), "bit {bit}"); }
        assert!(!get_bit(&buf, 4));
        for n in [start - 1, start, start + 2] {
            img.read(n, &mut buf).unwrap();
            assert_eq!(buf, [0u8; BLOCK_SIZE] , "block {n} was touched");
        }
    }

    #[test]
    fn alloc_bit_moves_to_next_block_when_current_is_full() {
        let (mut img, pool, _sb) = full_image("alloc_bit_next_block", 4 * MIB);
        let start = 200;

        img.write(start + 1, &[0xFFu8; BLOCK_SIZE]).unwrap();

        let mut cursor = 1;
        let got = alloc_bit(start, 3, &mut cursor, &pool, &mut img).unwrap();
        assert_eq!(got, 2 * BITS_PER_BLOCK as u32);
        assert_eq!(cursor, 2);

        let mut buf = [0u8; BLOCK_SIZE] ;
        img.read(start + 2, &mut buf).unwrap();
        assert!(get_bit(&buf, 0));
    }

    #[test]
    fn alloc_bit_survives_huge_cursor() {
        let (mut img, pool, _sb) = full_image("alloc_bit_huge_cursor", 4 * MIB);

        let mut cursor = u32::MAX;
        let got = alloc_bit(200, 3, &mut cursor, &pool, &mut img).unwrap();
        assert_eq!(got, 0);
        assert_eq!(cursor, 0);
    }

    #[test]
    fn free_bit_clears_the_bit_in_the_right_block() {
        let (mut img, pool, _sb) = full_image("free_bit_right_block", 4 * MIB);
        let start = 200;
        let bit = BITS_PER_BLOCK as u32 + 5;

        let mut buf = [0u8; BLOCK_SIZE] ;
        set_bit(&mut buf, 5, true);
        img.write(start + 1, &buf).unwrap();

        free_bit(start, 3, bit, &pool, &mut img).unwrap();

        for n in [start - 1, start, start + 1, start + 2] {
            img.read(n, &mut buf).unwrap();
            assert_eq!(buf, [0u8; BLOCK_SIZE] , "block {n}");
        }
        assert_eq!(free_bit(start, 3, bit, &pool, &mut img), Err(FsError::CORRUPT));
        assert_eq!(free_bit(start, 3, 3 * BITS_PER_BLOCK as u32, &pool, &mut img), Err(FsError::EINVAL));
    }

    #[test]
    fn free_inode_accepts_boundaries_and_updates_counter() {
        let (mut img, pool, mut sb) = full_image("free_inode_boundaries", 4 * MIB);
        let before = sb.free_inodes;

        free_inode(&mut sb, 1, &pool, &mut img).unwrap();
        assert_eq!(sb.free_inodes, before + 1);

        let last = sb.total_inodes;
        let block = sb.inode_bitmap_blocks_start + (last - 1) / BITS_PER_BLOCK as u32;
        let mut buf = [0u8; BLOCK_SIZE] ;
        img.read(block, &mut buf).unwrap();
        set_bit(&mut buf, ((last - 1) % BITS_PER_BLOCK as u32) as usize, true);
        img.write(block, &buf).unwrap();

        free_inode(&mut sb, last, &pool, &mut img).unwrap();
        assert_eq!(sb.free_inodes, before + 2);

        assert_eq!(free_inode(&mut sb, 0, &pool, &mut img), Err(FsError::EINVAL));
        assert_eq!(free_inode(&mut sb, last + 1, &pool, &mut img), Err(FsError::EINVAL));
        assert_eq!(sb.free_inodes, before + 2);
    }

    #[test]
    fn free_block_accepts_boundaries_and_updates_counter() {
        let (mut img, pool, mut sb) = full_image("free_block_boundaries", 4 * MIB);
        let before = sb.free_blocks;
        let first = sb.data_table_start;

        free_block(&mut sb, first, &pool, &mut img).unwrap();
        assert_eq!(sb.free_blocks, before + 1);
        let mut buf = [0u8;  BLOCK_SIZE] ;
        img.read(sb.data_bitmap_blocks_start, &mut buf).unwrap();
        assert!(!get_bit(&buf, 0));

        let last = sb.total_blocks - 1;
        let index = last - first;
        let block = sb.data_bitmap_blocks_start + index / BITS_PER_BLOCK as u32;
        img.read(block, &mut buf).unwrap();
        set_bit(&mut buf, (index % BITS_PER_BLOCK as u32) as usize, true);
        img.write(block, &buf).unwrap();

        free_block(&mut sb, last, &pool, &mut img).unwrap();
        assert_eq!(sb.free_blocks, before + 2);

        let total = sb.total_blocks;
        assert_eq!(free_block(&mut sb, first - 1, &pool, &mut img), Err(FsError::EINVAL));
        assert_eq!(free_block(&mut sb, total, &pool, &mut img), Err(FsError::EINVAL));
        assert_eq!(sb.free_blocks, before + 2);
    }

}
