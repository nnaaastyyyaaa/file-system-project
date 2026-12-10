use crate::{alloc::{alloc_block, alloc_inode, persist_superblock}, bitmap::{BITS_PER_BLOCK, mark_tail_used}, dirent::{ENTRY_SIZE, encode_entry}, error::{FsError, Result}, inode::{Inode, Type, now_ms}, inode_table, journal::encode_journal_superblock, layout::Layout, mem::BufferPool, raw_device::{BLOCK_SIZE, RawDevice}, superblock::{ROOT_INODE, Superblock}};

fn init_bitmap<D: RawDevice>(start: u32, blocks: u32, valid_bits: usize, pool: &BufferPool, device: &mut D) -> Result<()>{
    let full_blocks = valid_bits / BITS_PER_BLOCK ;
    let bits_in_not_full = valid_bits % BITS_PER_BLOCK;
    for n in 0..blocks{
        let mut buff = pool.take()?;
        if  n < full_blocks as u32 {
        }else if n == full_blocks as u32{
            mark_tail_used(&mut buff, bits_in_not_full);
        }else{
            mark_tail_used(&mut buff, 0);
        }
        device.write(start + n, &buff)?;
    }
    Ok(())
}

pub fn mkfs<D: RawDevice>(pool: &BufferPool, device: &mut D, inode_count: Option<u32>) -> Result<Superblock>{
    let size = device.total_blocks() as u64 * BLOCK_SIZE as u64;
    let layout = Layout::compute(size, inode_count)?;
    let mut superblock = Superblock::new(&layout);

    let buff = pool.take()?;
    for n in 1..superblock.data_table_start{
        device.write(n, &buff)?;
    }
    drop(buff);

    device.write(superblock.journal_start, &encode_journal_superblock(1, 0))?;

    init_bitmap(superblock.inode_bitmap_blocks_start, superblock.inode_bitmap_blocks, superblock.total_inodes as usize, pool, device)?;
    init_bitmap(superblock.data_bitmap_blocks_start, superblock.data_bitmap_blocks, superblock.data_table_blocks as usize, pool, device)?;

    persist_superblock(device, pool, &superblock)?;

    let bit = alloc_inode(&mut superblock, pool, device)?;
    if bit != ROOT_INODE { 
        return Err(FsError::CORRUPT) 
    }

    let block = alloc_block(&mut superblock, pool, device)?;
    let mut buff = pool.take()?;

    encode_entry(&mut buff[0..ENTRY_SIZE], bit, ".")?;
    encode_entry(&mut buff[ENTRY_SIZE..2 * ENTRY_SIZE], bit, "..")?;

    device.write(block, &buff)?;

    let mut first_inode = Inode::empty(bit);
    first_inode.inode_type = Type::Dir;
    first_inode.nlink = 2;
    first_inode.mode = 0o777;
    first_inode.ctime = now_ms();
    first_inode.mtime = now_ms();
    first_inode.size = 2 * ENTRY_SIZE as u64;
    first_inode.direct[0] = block;

    inode_table::write(&first_inode, device, &superblock, pool)?;


    Ok(superblock)
}

#[cfg(test)]
mod tests {
    use crate::{bitmap::{count_zero_bits, get_bit}, dirent::decode_entry, raw_device::FileDevice, test_utils::{MIB, temp_image}};
    use super::*;

    #[test]
    fn superblock_returned_as_valid_after_mkfs(){
        let image = temp_image("superblock_returned_as_valid_after_mkfs");
        let mut file_device = FileDevice::create(image.to_str().unwrap(), 64 * MIB).unwrap();
        let pool = BufferPool::new();
        let superblock = mkfs(&pool, &mut file_device, None).unwrap();

        assert_eq!(superblock.free_inodes , superblock.total_inodes - 1);
        assert_eq!(superblock.free_blocks, superblock.data_table_blocks - 1);
        assert_eq!(superblock.clean_unmount, 1);
        assert_eq!(pool.in_use(), 0)
    }

    #[test]
    fn root_dir_has_dot_and_dotdot(){
        let image = temp_image("root_dir_has_dot_and_dotdot");
        let mut file_device = FileDevice::create(image.to_str().unwrap(), 64 * MIB).unwrap();
        let pool = BufferPool::new();
        let superblock = mkfs(&pool, &mut file_device, None).unwrap();
        let inode = inode_table::read(1, &mut file_device, &superblock, &pool).unwrap();

        let mut buff = pool.take().unwrap();
        file_device.read(inode.direct[0], &mut buff).unwrap();

        let first_slot = decode_entry(&buff[0..ENTRY_SIZE]).unwrap();
        let second_slot = decode_entry(&buff[ENTRY_SIZE..ENTRY_SIZE * 2]).unwrap();

        drop(buff);
        assert_eq!(first_slot, Some((1, ".".to_string())));
        assert_eq!(second_slot, Some((1, "..".to_string())));
        assert_eq!(pool.in_use(), 0);
    }

    #[test]
    fn bitmap_tails_are_marked_used(){
        let image = temp_image("bitmap_tails_are_marked_used");
        let mut file_device = FileDevice::create(image.to_str().unwrap(), 4 * MIB).unwrap();
        let pool = BufferPool::new();
        let superblock = mkfs(&pool, &mut file_device, Some(100)).unwrap();

        let mut buff = pool.take().unwrap();
        file_device.read(superblock.inode_bitmap_blocks_start, &mut buff).unwrap();

        assert_eq!(count_zero_bits(&buff) as u32, superblock.total_inodes - 1);
        assert!(!get_bit(&buff, (superblock.total_inodes - 1 )as usize));
        assert!(get_bit(&buff, BITS_PER_BLOCK - 1));
        assert!(get_bit(&buff, (superblock.total_inodes )as usize));
        
        drop(buff);
        assert_eq!(pool.in_use(), 0);
    }

    #[test]
    fn mkfs_resets_old(){
        let image = temp_image("mkfs_resets_old");
        let path = image.to_str().unwrap();
        let (dirty, inode_bitmap) = {
            let mut file_device = FileDevice::create(path, 4 * MIB).unwrap();
            let pool = BufferPool::new();
            let superblock = mkfs(&pool, &mut file_device, Some(100)).unwrap();
            let dirty = superblock.inode_table_start + superblock.inode_table_blocks - 1;
            let mut buff = pool.take().unwrap();
            buff.fill(0xff);
            file_device.write(dirty, &buff).unwrap();
            file_device.write(superblock.inode_bitmap_blocks_start, &buff).unwrap();
            (dirty, superblock.inode_bitmap_blocks_start)
        };

        let mut file_device = FileDevice::open(path).unwrap();
        let pool = BufferPool::new();
        let superblock = mkfs(&pool, &mut file_device, Some(100)).unwrap();
        assert_eq!(superblock.inode_table_start + superblock.inode_table_blocks - 1, dirty);

        let mut buff = pool.take().unwrap();
        file_device.read(dirty, &mut buff).unwrap();
        assert!(buff.iter().all(|&b| b == 0), "old inode-table block must be zeroed");
        file_device.read(inode_bitmap, &mut buff).unwrap();
        assert_eq!(count_zero_bits(&buff) as u32, superblock.total_inodes - 1, "only the root inode is used");
    }

    #[test]
    fn too_small_image_returns_err(){
        let image = temp_image("too_small_image_returns_err");
        let mut file_device = FileDevice::create(image.to_str().unwrap(), MIB).unwrap();
        let pool = BufferPool::new();
        assert_eq!(mkfs(&pool, &mut file_device, Some(100)), Err(FsError::EINVAL));
    }

    #[test]
    fn root_inode_is_described_correctly(){
        let image = temp_image("root_inode_is_described_correctly");
        let mut device = FileDevice::create(image.to_str().unwrap(), 4 * MIB).unwrap();
        let pool = BufferPool::new();
        let superblock = mkfs(&pool, &mut device, None).unwrap();

        let root = inode_table::read(ROOT_INODE, &mut device, &superblock, &pool).unwrap();
        assert_eq!(root.inode_type, Type::Dir);
        assert_eq!(root.nlink, 2);
        assert_eq!(root.mode, 0o777);
        assert_eq!(root.size, 2 * ENTRY_SIZE as u64);
        assert_eq!(root.direct[0], superblock.data_table_start);
        std::fs::remove_file(image).unwrap();
    }

    #[test]
    fn init_bitmap_fills_every_block_at_the_right_place(){
        let image = temp_image("init_bitmap_fills_every_block");
        let mut device = FileDevice::create(image.to_str().unwrap(), MIB).unwrap();
        let pool = BufferPool::new();

        init_bitmap(4, 3, 10, &pool, &mut device).unwrap();

        let mut buff = [0u8; BLOCK_SIZE];
        device.read(4, &mut buff).unwrap();
        for bit in 0..10 {
            assert!(!get_bit(&buff, bit), "bit {bit}");
        }
        for bit in 10..BITS_PER_BLOCK {
            assert!(get_bit(&buff, bit), "bit {bit}");
        }
        for n in [5, 6] {
            device.read(n, &mut buff).unwrap();
            assert_eq!(count_zero_bits(&buff), 0, "block {n}");
        }
        for n in [3, 7] {
            device.read(n, &mut buff).unwrap();
            assert_eq!(count_zero_bits(&buff), BITS_PER_BLOCK, "block {n}");
        }
        std::fs::remove_file(image).unwrap();
    }
}