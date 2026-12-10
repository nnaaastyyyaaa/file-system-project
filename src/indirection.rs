use std::ops::Range;

use crate::{alloc::{alloc_block, free_block}, codec::{get_u32, put_u32}, error::{FsError, Result}, inode::{DIRECT_POINTERS, Inode}, mem::BufferPool, raw_device::{BLOCK_SIZE, RawDevice}, superblock::Superblock};

pub const POINTERS_PER_BLOCK: u32 = (BLOCK_SIZE / size_of::<u32>()) as u32;
const DIRECT_END: u32 = DIRECT_POINTERS as u32;
pub const SINGLE_INDIRECT_END: u32 = DIRECT_END + POINTERS_PER_BLOCK;
pub const DOUBLE_INDIRECT_END: u32 = SINGLE_INDIRECT_END + POINTERS_PER_BLOCK * POINTERS_PER_BLOCK;
pub const MAX_BLOCKS: u32 = DOUBLE_INDIRECT_END + POINTERS_PER_BLOCK * POINTERS_PER_BLOCK * POINTERS_PER_BLOCK;


#[derive(Debug, Clone, Copy, PartialEq)]
pub enum BlockRole {
    Data(u64),
    Pointer,
}


fn resolve_in_tree<D: RawDevice>(device: &mut D, pool: &BufferPool, superblock: &mut Superblock, root: &mut u32, levels: u32, mut index: u32, allocate: bool) -> Result<u32> {
    if *root == 0 {
        if !allocate {
            return Ok(0);
        }
        *root = alloc_block(superblock, pool, device)?;
    }

    let mut current = *root;
    for level in (1..=levels).rev() {
        let span = POINTERS_PER_BLOCK.pow(level - 1);
        let slot = (index / span) as usize;
        index %= span;

        let mut buff = pool.take()?;
        device.read(current, &mut buff)?;

        let mut next = get_u32(&buff[..], slot * 4);
        if next == 0 {
            if !allocate {
                return Ok(0);
            }
            next = alloc_block(superblock, pool, device)?;
            put_u32(&mut buff[..], slot * 4, next);
            device.write(current, &buff)?;
        }
        current = next;
    }
    Ok(current)
}

pub fn resolve_block<D: RawDevice>(device: &mut D, pool: &BufferPool, superblock: &mut Superblock, inode: &mut Inode, allocate: bool, block: u32) -> Result<u32>{
    match block {
        0..DIRECT_END => {
            let n = inode.direct[block as usize];
            if n == 0 && allocate {
                let allocated = alloc_block(superblock, pool, device)?;
                inode.direct[block as usize] = allocated;
                return Ok(allocated);
            }
            Ok(n)
        },
        DIRECT_END..SINGLE_INDIRECT_END => {
            let mut root = inode.single_indirect;
            let res = resolve_in_tree(device, pool, superblock, &mut root, 1, block - DIRECT_END, allocate);
            inode.single_indirect = root;
            res
        },
        SINGLE_INDIRECT_END..DOUBLE_INDIRECT_END => {
            let mut root = inode.double_indirect;
            let res = resolve_in_tree(device, pool, superblock, &mut root, 2, block - SINGLE_INDIRECT_END, allocate);
            inode.double_indirect = root;
            res
        },
        DOUBLE_INDIRECT_END..MAX_BLOCKS => {
            let mut root = inode.triple_indirect;
            let res = resolve_in_tree(device, pool, superblock, &mut root, 3, block - DOUBLE_INDIRECT_END, allocate);
            inode.triple_indirect = root;
            res
        },
        _ => {
            if allocate {
                Err(FsError::EFBIG)
            } else {
                Ok(0)
            }
        }
    }
}

fn free_subtree<D: RawDevice>(device: &mut D, pool: &BufferPool, superblock: &mut Superblock, block: u32, level: u32, from: u32) -> Result<bool> {
    if level == 0 {
        free_block(superblock, block, pool, device)?;
        return Ok(true);
    }

    let span = POINTERS_PER_BLOCK.pow(level - 1);
    let first = from / span;

    let mut buff = pool.take()?;
    device.read(block, &mut buff)?;
    let mut changed = false;

    for slot in first..POINTERS_PER_BLOCK {
        let child = get_u32(&buff[..], slot as usize * 4);
        if child == 0 {
            continue;
        }
        let child_from = if slot == first { from % span } else { 0 };
        if free_subtree(device, pool, superblock, child, level - 1, child_from)? {
            put_u32(&mut buff[..], slot as usize * 4, 0);
            changed = true;
        }
    }

    if from == 0 {
        free_block(superblock, block, pool, device)?;
        return Ok(true);
    }
    if changed {
        device.write(block, &buff)?;
    }
    Ok(false)
}

fn free_tree<D: RawDevice>(device: &mut D, pool: &BufferPool, superblock: &mut Superblock, root: &mut u32, levels: u32, from: u32) -> Result<()> {
    if *root != 0 && free_subtree(device, pool, superblock, *root, levels, from)? {
        *root = 0;
    }
    Ok(())
}

pub fn free_blocks_from<D: RawDevice>(device: &mut D, pool: &BufferPool, superblock: &mut Superblock, inode: &mut Inode,  from: u32) -> Result<()>{
    if from >= MAX_BLOCKS {
        return Ok(());
    }

    for n in from.min(DIRECT_END)..DIRECT_END {
        let block = inode.direct[n as usize];
        if block != 0 {
            free_block(superblock, block, pool, device)?;
            inode.direct[n as usize] = 0;
        }
    }

    if from < SINGLE_INDIRECT_END {
        let mut root = inode.single_indirect;
        free_tree(device, pool, superblock, &mut root, 1, from.saturating_sub(DIRECT_END))?;
        inode.single_indirect = root;
    }
    if from < DOUBLE_INDIRECT_END {
        let mut root = inode.double_indirect;
        free_tree(device, pool, superblock, &mut root, 2, from.saturating_sub(SINGLE_INDIRECT_END))?;
        inode.double_indirect = root;
    }
    let mut root = inode.triple_indirect;
    free_tree(device, pool, superblock, &mut root, 3, from.saturating_sub(DOUBLE_INDIRECT_END))?;
    inode.triple_indirect = root;

    Ok(())
}


fn last_in_tree<D: RawDevice>(device: &mut D, pool: &BufferPool, block: u32, level: u32) -> Result<Option<u64>> {
    let span = (POINTERS_PER_BLOCK as u64).pow(level - 1);
    let mut buff = pool.take()?;
    device.read(block, &mut buff)?;

    for slot in (0..POINTERS_PER_BLOCK as u64).rev() {
        let child = get_u32(&buff[..], slot as usize * 4);
        if child == 0 {
            continue;
        }
        if level == 1 {
            return Ok(Some(slot));
        }
        if let Some(inner) = last_in_tree(device, pool, child, level - 1)? {
            return Ok(Some(slot * span + inner));
        }
    }
    Ok(None)
}

pub fn last_allocated_block<D: RawDevice>(device: &mut D, pool: &BufferPool, inode: &Inode) -> Result<Option<u64>> {
    let trees = [
        (inode.triple_indirect, 3, DOUBLE_INDIRECT_END as u64),
        (inode.double_indirect, 2, SINGLE_INDIRECT_END as u64),
        (inode.single_indirect, 1, DIRECT_END as u64),
    ];
    for (root, levels, base) in trees {
        if root != 0
            && let Some(local) = last_in_tree(device, pool, root, levels)? {
                return Ok(Some(base + local));
            }
    }
    for n in (0..DIRECT_END as usize).rev() {
        if inode.direct[n] != 0 {
            return Ok(Some(n as u64));
        }
    }
    Ok(None)
}

fn clear_in_tree<D: RawDevice>(device: &mut D, pool: &BufferPool, block: u32, level: u32, target: u32) -> Result<bool> {
    let mut buff = pool.take()?;
    device.read(block, &mut buff)?;

    for slot in 0..POINTERS_PER_BLOCK as usize {
        let child = get_u32(&buff[..], slot * 4);
        if child == 0 {
            continue;
        }
        if child == target {
            put_u32(&mut buff[..], slot * 4, 0);
            device.write(block, &buff)?;
            return Ok(true);
        }
        if level > 1 && child < device.total_blocks() && clear_in_tree(device, pool, child, level - 1, target)? {
            return Ok(true);
        }
    }
    Ok(false)
}

pub fn clear_block_ref<D: RawDevice>(device: &mut D, pool: &BufferPool, inode: &mut Inode, target: u32) -> Result<bool> {
    for n in 0..DIRECT_END as usize {
        if inode.direct[n] == target {
            inode.direct[n] = 0;
            return Ok(true);
        }
    }
    let total = device.total_blocks();
    let roots: [(&mut u32, u32); 3] = [
        (&mut inode.single_indirect, 1),
        (&mut inode.double_indirect, 2),
        (&mut inode.triple_indirect, 3),
    ];
    for (root, levels) in roots {
        if *root == 0 {
            continue;
        }
        if *root == target {
            *root = 0;
            return Ok(true);
        }
        if *root < total && clear_in_tree(device, pool, *root, levels, target)? {
            return Ok(true);
        }
    }
    Ok(false)
}

fn walk_tree<D: RawDevice>(device: &mut D, pool: &BufferPool, block: u32, level: u32, first_logical: u64, valid: &Range<u32>, visit: &mut dyn FnMut(u32, BlockRole)) -> Result<()> {
    visit(block, BlockRole::Pointer);
    if !valid.contains(&block) {
        return Ok(());
    }

    let span = (POINTERS_PER_BLOCK as u64).pow(level - 1);
    let mut buff = pool.take()?;
    device.read(block, &mut buff)?;

    for slot in 0..POINTERS_PER_BLOCK as u64 {
        let child = get_u32(&buff[..], slot as usize * 4);
        if child == 0 {
            continue;
        }
        let logical = first_logical + slot * span;
        if level == 1 {
            visit(child, BlockRole::Data(logical));
        } else {
            walk_tree(device, pool, child, level - 1, logical, valid, visit)?;
        }
    }
    Ok(())
}

pub fn walk_blocks<D: RawDevice>(device: &mut D, pool: &BufferPool, inode: &Inode, valid: &Range<u32>, visit: &mut dyn FnMut(u32, BlockRole)) -> Result<()> {
    for n in 0..DIRECT_END as usize {
        if inode.direct[n] != 0 {
            visit(inode.direct[n], BlockRole::Data(n as u64));
        }
    }
    if inode.single_indirect != 0 {
        walk_tree(device, pool, inode.single_indirect, 1, DIRECT_END as u64, valid, visit)?;
    }
    if inode.double_indirect != 0 {
        walk_tree(device, pool, inode.double_indirect, 2, SINGLE_INDIRECT_END as u64, valid, visit)?;
    }
    if inode.triple_indirect != 0 {
        walk_tree(device, pool, inode.triple_indirect, 3, DOUBLE_INDIRECT_END as u64, valid, visit)?;
    }
    Ok(())
}

#[cfg(test)]
mod tests{
    use super::*;
    use std::collections::HashSet;

use crate::{alloc::alloc_block, codec::get_u32, error::FsError, indirection::{free_blocks_from, resolve_block}, raw_device::RawDevice, test_utils::{MIB, full_image, inode}};

    #[test]
    fn trying_to_read_hole_do_nothing(){
        let (mut file_device, pool, mut superblock) = full_image("check_reading_hole", 4*MIB);
        let mut inode = inode(2);

        for n in 8..12{
            inode.direct[n] = 0;
        }

        let n = resolve_block(&mut file_device, &pool, &mut superblock, &mut inode, false, 10).unwrap();

        assert_eq!(n, 0);
        assert_eq!(pool.in_use(), 0);
    }

    #[test]
    fn direct_allocate_works(){
        let (mut file_device, pool, mut superblock) = full_image("direct_allocate", 4*MIB);
        let mut inode = inode(2);

        for n in 0..12{
            inode.direct[n] = 0;
        }

        let n_blocks = superblock.free_blocks;

        let n = resolve_block(&mut file_device, &pool, &mut superblock, &mut inode, true, 0).unwrap();
        assert!(n > superblock.data_table_start);
        assert_eq!(inode.direct[0], n);
        assert_eq!(superblock.free_blocks, n_blocks - 1);
        assert_eq!(pool.in_use(), 0);
    }

    #[test]
    fn allocate_same_block_twice_works_correctly(){
        let (mut file_device, pool, mut superblock) = full_image("allocate_same_block_twice", 4*MIB);
        let mut inode = inode(2);

        for n in 0..12{
            inode.direct[n] = 0;
        }

        let n_blocks = superblock.free_blocks;
        let n = resolve_block(&mut file_device, &pool, &mut superblock, &mut inode, true, 0).unwrap();
        let b = resolve_block(&mut file_device, &pool, &mut superblock, &mut inode, true, 0).unwrap();

        assert_eq!(n, b);
        assert_eq!(inode.direct[0], n);
        assert_eq!(superblock.free_blocks, n_blocks - 1);
        assert_eq!(pool.in_use(), 0);
    }

    #[test]
    fn allocate_write_then_read_same_data(){
        let (mut file_device, pool, mut superblock) = full_image("allocate_write_then_read", 4*MIB);
        let mut inode = inode(2);

        for n in 0..12{
            inode.direct[n] = 0;
        }

        let created = resolve_block(&mut file_device, &pool, &mut superblock, &mut inode, true, 0).unwrap();
        assert_eq!(created, resolve_block(&mut file_device, &pool, &mut superblock, &mut inode, false, 0).unwrap() );
        assert_eq!(pool.in_use(), 0);
    }

    #[test]
    fn different_logical_blocks_get_different_physical() {
        let (mut file_device, pool, mut superblock) = full_image("different_logical_blocks", 4*MIB);
        let mut inode = inode(2);

        let mut blocks = Vec::new();
        for n in 0..12{
            inode.direct[n] = 0;
            blocks.push(resolve_block(&mut file_device, &pool, &mut superblock, &mut inode, true, n as u32).unwrap());
        }

        let unique: HashSet<u32> = blocks.iter().copied().collect();
        assert_eq!(blocks.iter().len(), unique.iter().len());
        assert_eq!(pool.in_use(), 0);
    }

    #[test]
    fn indirection_first_allocate_creates_two_new_blocks() {
        let (mut file_device, pool, mut superblock) = full_image("indirection_first_allocate", 4*MIB);
        let mut inode = inode(2);

        let n_blocks = superblock.free_blocks;

        resolve_block(&mut file_device, &pool, &mut superblock, &mut inode, true, 12).unwrap();
        assert_eq!(superblock.free_blocks, n_blocks - 2);
        assert_eq!(pool.in_use(), 0);
    }

    #[test]
    fn indirection_with_existing_single_indirect_creates_one_new_block() {
        let (mut file_device, pool, mut superblock) = full_image("indirection_with_existing_single_indirect", 4*MIB);
        let mut inode = inode(2);

        
        resolve_block(&mut file_device, &pool, &mut superblock, &mut inode, true, 12).unwrap();
        let n_blocks = superblock.free_blocks;
        resolve_block(&mut file_device, &pool, &mut superblock, &mut inode, true, 13).unwrap();

        assert_eq!(superblock.free_blocks, n_blocks - 1);
        assert_eq!(pool.in_use(), 0);
    }

    #[test]
    fn allocate_creates_blocks_on_disk() {
        let (mut file_device, pool, mut superblock) = full_image("allocate_creates_blocks_on_disk", 4*MIB);
        let mut inode = inode(2);

        let n = resolve_block(&mut file_device, &pool, &mut superblock, &mut inode, true, 12).unwrap();
        let mut buff = pool.take().unwrap();
        file_device.read(inode.single_indirect, &mut buff).unwrap();

        assert_eq!(get_u32(&buff[..], 0), n);

        drop(buff);
        assert_eq!(pool.in_use(), 0);
    }

    #[test]
    fn allocate_in_hole_indirect_left_both_sides_free() {
        let (mut file_device, pool, mut superblock) = full_image("allocate_in_hole_indirect", 4*MIB);
        let mut inode = inode(2);

        let a = resolve_block(&mut file_device, &pool, &mut superblock, &mut inode, true, 15).unwrap();
        let b = resolve_block(&mut file_device, &pool, &mut superblock, &mut inode, false, 14).unwrap();
        let c = resolve_block(&mut file_device, &pool, &mut superblock, &mut inode, false, 16).unwrap();

        assert!(a > superblock.data_table_start);
        assert_eq!(b, 0);
        assert_eq!(c, 0);
        assert_eq!(pool.in_use(), 0);
    }

    fn empty_inode(name: &str) -> (crate::raw_device::FileDevice, BufferPool, Superblock, Inode, u32) {
        let (file_device, pool, superblock) = full_image(name, 4 * MIB);
        let mut inode = inode(2);
        inode.single_indirect = 0;
        inode.direct = [0; 12];
        let free = superblock.free_blocks;
        (file_device, pool, superblock, inode, free)
    }

    #[test]
    fn last_direct_block_takes_one_block() {
        let (mut d, pool, mut sb, mut inode, free) = empty_inode("bound_last_direct");
        resolve_block(&mut d, &pool, &mut sb, &mut inode, true, 11).unwrap();
        assert_eq!(sb.free_blocks, free - 1);
        assert_eq!(pool.in_use(), 0);
    }

    #[test]
    fn first_single_indirect_block_takes_a_pointer_block_too() {
        let (mut d, pool, mut sb, mut inode, free) = empty_inode("bound_first_single");
        resolve_block(&mut d, &pool, &mut sb, &mut inode, true, 12).unwrap();
        assert_eq!(sb.free_blocks, free - 2);
        assert_ne!(inode.single_indirect, 0);
        assert_eq!(pool.in_use(), 0);
    }

    #[test]
    fn last_single_indirect_block_reuses_the_pointer_block() {
        let (mut d, pool, mut sb, mut inode, free) = empty_inode("bound_last_single");
        resolve_block(&mut d, &pool, &mut sb, &mut inode, true, 12).unwrap();
        resolve_block(&mut d, &pool, &mut sb, &mut inode, true, 1035).unwrap();
        assert_eq!(sb.free_blocks, free - 3, "1035 is still in the single-indirect zone");
        assert_eq!(inode.double_indirect, 0);
        assert_eq!(pool.in_use(), 0);
    }

    #[test]
    fn first_double_indirect_block_takes_two_pointer_blocks() {
        let (mut d, pool, mut sb, mut inode, free) = empty_inode("bound_first_double");
        assert_eq!(resolve_block(&mut d, &pool, &mut sb, &mut inode, false, 1036), Ok(0), "a hole without allocation");
        assert_eq!(sb.free_blocks, free);
        resolve_block(&mut d, &pool, &mut sb, &mut inode, true, 1036).unwrap();
        assert_eq!(sb.free_blocks, free - 3);
        assert_eq!(inode.single_indirect, 0);
        assert_ne!(inode.double_indirect, 0);
        assert_eq!(pool.in_use(), 0);
    }

    #[test]
    fn block_past_the_maximum_is_efbig() {
        let (mut d, pool, mut sb, mut inode, free) = empty_inode("bound_past_max");
        assert_eq!(resolve_block(&mut d, &pool, &mut sb, &mut inode, true, MAX_BLOCKS), Err(FsError::EFBIG));
        assert_eq!(sb.free_blocks, free);
        assert_eq!(pool.in_use(), 0);
    }

    #[test]
    fn out_of_space_propagates(){
        let (mut file_device, pool, mut superblock) = full_image("out_of_space", 4*MIB);
        let mut inode = inode(2);

        let free_blocks = superblock.free_blocks;
        for _ in 0..free_blocks {
            alloc_block(&mut superblock, &pool, &mut file_device).unwrap();
        }

        assert_eq!(resolve_block(&mut file_device, &pool, &mut superblock, &mut inode, true, 15), Err(FsError::ENOSPC));
        assert_eq!(pool.in_use(), 0);
    }

    #[test]
    fn full_free_blocks_from_works(){
        let (mut file_device, pool, mut superblock) = full_image("full_free_blocks", 4*MIB);
        let mut inode = inode(2);

        let n_blocks = superblock.free_blocks;
        for n in 0..12{
            inode.direct[n] = 0;
            resolve_block(&mut file_device, &pool, &mut superblock, &mut inode, true, n as u32).unwrap();
            resolve_block(&mut file_device, &pool, &mut superblock, &mut inode, true, (n + 12) as u32).unwrap();
        }

        free_blocks_from(&mut file_device, &pool, &mut superblock, &mut inode, 0).unwrap();
        assert_eq!(superblock.free_blocks, n_blocks);
        assert_eq!(pool.in_use(), 0);
    }

    #[test]
    fn free_from_13_dont_touch_previous_blocks(){
        let (mut file_device, pool, mut superblock) = full_image("ree_from_13", 4*MIB);
        let mut inode = inode(2);

        for n in 0..12{
            inode.direct[n] = 0;
            resolve_block(&mut file_device, &pool, &mut superblock, &mut inode, true, n as u32).unwrap();
            resolve_block(&mut file_device, &pool, &mut superblock, &mut inode, true, (n + 12) as u32).unwrap();
        }

        free_blocks_from(&mut file_device, &pool, &mut superblock, &mut inode, 13).unwrap();
        let n = resolve_block(&mut file_device, &pool, &mut superblock, &mut inode, false, 12_u32).unwrap();
        assert!(n > superblock.data_table_start);

        let b = resolve_block(&mut file_device, &pool, &mut superblock, &mut inode, false, 11_u32).unwrap();
        assert!(b > superblock.data_table_start);

        assert_eq!(pool.in_use(), 0);
    }

    #[test]
    fn free_from_12_drops_single_indirect(){
        let (mut file_device, pool, mut superblock) = full_image("free_from_12", 4*MIB);
        let mut inode = crate::inode::Inode::empty(2);
        let free_before = superblock.free_blocks;

        resolve_block(&mut file_device, &pool, &mut superblock, &mut inode, true, 12_u32).unwrap();
        resolve_block(&mut file_device, &pool, &mut superblock, &mut inode, true, 13_u32).unwrap();
        assert_ne!(inode.single_indirect, 0, "the test must start with a real single-indirect block");
        assert_eq!(superblock.free_blocks, free_before - 3);

        free_blocks_from(&mut file_device, &pool, &mut superblock, &mut inode, 12).unwrap();
        assert_eq!(inode.single_indirect, 0);
        assert_eq!(superblock.free_blocks, free_before, "the pointer block and both data blocks are freed");
        assert_eq!(pool.in_use(), 0);
    }

    #[test]
    fn free_from_5_drops_blocks_correctly(){
        let (mut file_device, pool, mut superblock) = full_image("ree_from_5", 4*MIB);
        let mut inode = inode(2);

        for n in 0..12{
            inode.direct[n] = 0;
            resolve_block(&mut file_device, &pool, &mut superblock, &mut inode, true, n as u32).unwrap();
            resolve_block(&mut file_device, &pool, &mut superblock, &mut inode, true, (n + 12) as u32).unwrap();
        }

        free_blocks_from(&mut file_device, &pool, &mut superblock, &mut inode, 5).unwrap();
        assert_eq!(inode.single_indirect, 0);
        assert!(resolve_block(&mut file_device, &pool, &mut superblock, &mut inode, false, 4_u32).unwrap() > superblock.data_table_start);
        assert_eq!(resolve_block(&mut file_device, &pool, &mut superblock, &mut inode, false, 5_u32).unwrap(), 0);
        assert_eq!(pool.in_use(), 0);
    }

    #[test]
    fn free_on_empty_or_invalid_number_inode(){
        let (mut file_device, pool, mut superblock) = full_image("ree_on_empty_or_invalid_number", 4*MIB);
        let mut inode = inode(2);

        for n in 0..12{
            inode.direct[n] = 0;
        }

        free_blocks_from(&mut file_device, &pool, &mut superblock, &mut inode, 5).unwrap();
        assert_eq!(free_blocks_from(&mut file_device, &pool, &mut superblock, &mut inode, 5), Ok(()));
        assert_eq!(free_blocks_from(&mut file_device, &pool, &mut superblock, &mut inode, 15), Ok(()));
        assert_eq!(free_blocks_from(&mut file_device, &pool, &mut superblock, &mut inode, 1036), Ok(()));
        assert_eq!(pool.in_use(), 0);
    }

    #[test]
    fn free_twice_is_safe(){
        let (mut file_device, pool, mut superblock) = full_image("free_twice_is_safe", 4*MIB);
        let mut inode = inode(2);

        for n in 0..12{
            inode.direct[n] = 0;
        }

        resolve_block(&mut file_device, &pool, &mut superblock, &mut inode, true, 14_u32).unwrap();
        assert_eq!(free_blocks_from(&mut file_device, &pool, &mut superblock, &mut inode, 14), Ok(()));
        assert_eq!(free_blocks_from(&mut file_device, &pool, &mut superblock, &mut inode, 14), Ok(()));
        assert_eq!(pool.in_use(), 0);
    }

    #[test]
    fn free_then_allocate_works(){
        let (mut file_device, pool, mut superblock) = full_image("free_then_allocate", 4*MIB);
        let mut inode = inode(2);

        for n in 0..12{
            inode.direct[n] = 0;
            resolve_block(&mut file_device, &pool, &mut superblock, &mut inode, true, n as u32).unwrap();
            resolve_block(&mut file_device, &pool, &mut superblock, &mut inode, true, (n + 12) as u32).unwrap();
        }

        free_blocks_from(&mut file_device, &pool, &mut superblock, &mut inode, 14).unwrap();
        let n = resolve_block(&mut file_device, &pool, &mut superblock, &mut inode, true, 15_u32).unwrap();
        assert!(n > superblock.data_table_start);
        assert_eq!(pool.in_use(), 0);
    }

    #[test]
    fn superblock_on_disk_matches_after_operations(){
        let (mut file_device, pool, mut superblock) = full_image("superblock_on_disk", 4*MIB);
        let mut inode = inode(2);

        for n in 0..12{
            inode.direct[n] = 0;
        }

        for n in [0u32, 5, 12, 13]{
            resolve_block(&mut file_device, &pool, &mut superblock, &mut inode, true, n).unwrap();
        }
        free_blocks_from(&mut file_device, &pool, &mut superblock, &mut inode, 13).unwrap();

        let mut buff = pool.take().unwrap();
        file_device.read(0, &mut buff).unwrap();
        let on_disk = Superblock::decode(&buff).unwrap();

        assert_eq!(on_disk, superblock);

        drop(buff);
        assert_eq!(pool.in_use(), 0);
        assert_eq!(pool.in_use(), 0);
    }

    #[test]
    fn double_allocation_costs() {
        let (mut dev, pool, mut sb) = full_image("dbl_alloc_costs", 4 * MIB);
        let mut inode = Inode::empty(2);
        let start = sb.free_blocks;

        resolve_block(&mut dev, &pool, &mut sb, &mut inode, true, 1036).unwrap();
        assert_eq!(sb.free_blocks, start - 3);
        assert_ne!(inode.double_indirect, 0);

        resolve_block(&mut dev, &pool, &mut sb, &mut inode, true, 1037).unwrap();
        assert_eq!(sb.free_blocks, start - 4);

        resolve_block(&mut dev, &pool, &mut sb, &mut inode, true, 1036 + 1024).unwrap();
        assert_eq!(sb.free_blocks, start - 6);

        assert_eq!(pool.in_use(), 0);
    }

    #[test]
    fn double_last_block_and_triple_first_block_boundary() {
        let (mut dev, pool, mut sb) = full_image("dbl_trp_boundary", 4 * MIB);
        let mut inode = Inode::empty(2);
        let start = sb.free_blocks;

        let last = resolve_block(&mut dev, &pool, &mut sb, &mut inode, true, DOUBLE_INDIRECT_END - 1).unwrap();
        assert_ne!(last, 0);
        assert_eq!(sb.free_blocks, start - 3);
        assert_eq!(inode.triple_indirect, 0);

        let first = resolve_block(&mut dev, &pool, &mut sb, &mut inode, true, DOUBLE_INDIRECT_END).unwrap();
        assert_ne!(first, 0);
        assert_ne!(first, last);
        assert_ne!(inode.triple_indirect, 0);
        assert_eq!(sb.free_blocks, start - 3 - 4);
        assert_eq!(pool.in_use(), 0);
    }

    #[test]
    fn max_block_boundary() {
        let (mut dev, pool, mut sb) = full_image("max_block", 4 * MIB);
        let mut inode = Inode::empty(2);
        let start = sb.free_blocks;

        let last = resolve_block(&mut dev, &pool, &mut sb, &mut inode, true, MAX_BLOCKS - 1).unwrap();
        assert_ne!(last, 0);
        assert_eq!(sb.free_blocks, start - 4);

        assert_eq!(
            resolve_block(&mut dev, &pool, &mut sb, &mut inode, true, MAX_BLOCKS),
            Err(FsError::EFBIG)
        );
        assert_eq!(resolve_block(&mut dev, &pool, &mut sb, &mut inode, false, MAX_BLOCKS).unwrap(), 0);
        assert_eq!(sb.free_blocks, start - 4);
        assert_eq!(pool.in_use(), 0);
    }

    #[test]
    fn triple_allocation_costs() {
        let (mut dev, pool, mut sb) = full_image("trp_alloc_costs", 4 * MIB);
        let mut inode = Inode::empty(2);
        let start = sb.free_blocks;
        let p = POINTERS_PER_BLOCK;

        resolve_block(&mut dev, &pool, &mut sb, &mut inode, true, DOUBLE_INDIRECT_END).unwrap();
        assert_eq!(sb.free_blocks, start - 4);
        resolve_block(&mut dev, &pool, &mut sb, &mut inode, true, DOUBLE_INDIRECT_END + 1).unwrap();
        assert_eq!(sb.free_blocks, start - 5);
        resolve_block(&mut dev, &pool, &mut sb, &mut inode, true, DOUBLE_INDIRECT_END + p).unwrap();
        assert_eq!(sb.free_blocks, start - 7);
        resolve_block(&mut dev, &pool, &mut sb, &mut inode, true, DOUBLE_INDIRECT_END + p * p).unwrap();
        assert_eq!(sb.free_blocks, start - 10);
        assert_eq!(pool.in_use(), 0);
    }

    #[test]
    fn triple_same_block_twice_and_distinct_blocks() {
        let (mut dev, pool, mut sb) = full_image("trp_same", 4 * MIB);
        let mut inode = Inode::empty(2);
        let p = POINTERS_PER_BLOCK;

        let a = resolve_block(&mut dev, &pool, &mut sb, &mut inode, true, DOUBLE_INDIRECT_END + 7).unwrap();
        let again = resolve_block(&mut dev, &pool, &mut sb, &mut inode, true, DOUBLE_INDIRECT_END + 7).unwrap();
        let read_only = resolve_block(&mut dev, &pool, &mut sb, &mut inode, false, DOUBLE_INDIRECT_END + 7).unwrap();
        let b = resolve_block(&mut dev, &pool, &mut sb, &mut inode, true, DOUBLE_INDIRECT_END + p * 3 + 7).unwrap();

        assert_eq!(a, again);
        assert_eq!(a, read_only);
        assert_ne!(a, b);
        assert_eq!(pool.in_use(), 0);
    }

    #[test]
    fn triple_hole_is_not_allocated_on_read() {
        let (mut dev, pool, mut sb) = full_image("trp_hole", 4 * MIB);
        let mut inode = Inode::empty(2);
        let start = sb.free_blocks;

        assert_eq!(resolve_block(&mut dev, &pool, &mut sb, &mut inode, false, DOUBLE_INDIRECT_END + 5).unwrap(), 0);
        assert_eq!(inode.triple_indirect, 0);

        resolve_block(&mut dev, &pool, &mut sb, &mut inode, true, DOUBLE_INDIRECT_END).unwrap();
        assert_eq!(resolve_block(&mut dev, &pool, &mut sb, &mut inode, false, DOUBLE_INDIRECT_END + 5).unwrap(), 0);
        assert_eq!(resolve_block(&mut dev, &pool, &mut sb, &mut inode, false, DOUBLE_INDIRECT_END + POINTERS_PER_BLOCK * 9).unwrap(), 0);
        assert_eq!(sb.free_blocks, start - 4);
        assert_eq!(pool.in_use(), 0);
    }

    #[test]
    fn triple_free_from_frees_only_the_tail_and_prunes_pointer_blocks() {
        let (mut dev, pool, mut sb) = full_image("trp_free_tail", 4 * MIB);
        let mut inode = Inode::empty(2);
        let start = sb.free_blocks;
        let p = POINTERS_PER_BLOCK;

        for b in [DOUBLE_INDIRECT_END, DOUBLE_INDIRECT_END + p, DOUBLE_INDIRECT_END + p * p] {
            resolve_block(&mut dev, &pool, &mut sb, &mut inode, true, b).unwrap();
        }
        assert_eq!(sb.free_blocks, start - 9);

        free_blocks_from(&mut dev, &pool, &mut sb, &mut inode, DOUBLE_INDIRECT_END + 1).unwrap();
        assert_eq!(sb.free_blocks, start - 4);
        assert_ne!(resolve_block(&mut dev, &pool, &mut sb, &mut inode, false, DOUBLE_INDIRECT_END).unwrap(), 0);
        assert_eq!(resolve_block(&mut dev, &pool, &mut sb, &mut inode, false, DOUBLE_INDIRECT_END + p).unwrap(), 0);

        free_blocks_from(&mut dev, &pool, &mut sb, &mut inode, DOUBLE_INDIRECT_END).unwrap();
        assert_eq!(sb.free_blocks, start);
        assert_eq!(inode.triple_indirect, 0);
        assert_eq!(pool.in_use(), 0);
    }

    #[test]
    fn free_from_triple_start_keeps_double_zone() {
        let (mut dev, pool, mut sb) = full_image("trp_keeps_double", 4 * MIB);
        let mut inode = Inode::empty(2);
        let start = sb.free_blocks;

        let kept = resolve_block(&mut dev, &pool, &mut sb, &mut inode, true, DOUBLE_INDIRECT_END - 1).unwrap();
        resolve_block(&mut dev, &pool, &mut sb, &mut inode, true, DOUBLE_INDIRECT_END).unwrap();

        free_blocks_from(&mut dev, &pool, &mut sb, &mut inode, DOUBLE_INDIRECT_END).unwrap();

        assert_eq!(sb.free_blocks, start - 3);
        assert_eq!(resolve_block(&mut dev, &pool, &mut sb, &mut inode, false, DOUBLE_INDIRECT_END - 1).unwrap(), kept);
        assert_eq!(inode.triple_indirect, 0);
    }

    #[test]
    fn free_from_zero_frees_every_zone_including_triple() {
        let (mut dev, pool, mut sb) = full_image("trp_free_all", 4 * MIB);
        let mut inode = Inode::empty(2);
        let start = sb.free_blocks;

        for b in [0, 11, 12, SINGLE_INDIRECT_END, DOUBLE_INDIRECT_END, MAX_BLOCKS - 1] {
            resolve_block(&mut dev, &pool, &mut sb, &mut inode, true, b).unwrap();
        }
        free_blocks_from(&mut dev, &pool, &mut sb, &mut inode, 0).unwrap();

        assert_eq!(sb.free_blocks, start);
        assert_eq!((inode.single_indirect, inode.double_indirect, inode.triple_indirect), (0, 0, 0));
        assert!(inode.direct.iter().all(|b| *b == 0));
        assert_eq!(pool.in_use(), 0);
    }

    #[test]
    fn triple_enospc_in_the_middle_is_recoverable() {
        let (mut dev, pool, mut sb) = full_image("trp_enospc", 4 * MIB);
        let mut inode = Inode::empty(2);
        let start = sb.free_blocks;

        let mut taken = Vec::new();
        for _ in 0..start - 2 {
            taken.push(alloc_block(&mut sb, &pool, &mut dev).unwrap());
        }
        assert_eq!(
            resolve_block(&mut dev, &pool, &mut sb, &mut inode, true, DOUBLE_INDIRECT_END),
            Err(FsError::ENOSPC)
        );
        assert_eq!(pool.in_use(), 0);

        free_blocks_from(&mut dev, &pool, &mut sb, &mut inode, 0).unwrap();
        assert_eq!(sb.free_blocks, 2);
        assert_eq!(inode.triple_indirect, 0);
        assert_eq!(pool.in_use(), 0);
    }

    #[test]
    fn last_allocated_block_finds_rightmost_data_block() {
        let (mut dev, pool, mut sb) = full_image("last_alloc", 4 * MIB);
        let mut inode = Inode::empty(2);
        assert_eq!(last_allocated_block(&mut dev, &pool, &inode).unwrap(), None);

        for (b, expected) in [(3u32, 3u64), (20, 20), (SINGLE_INDIRECT_END + 5, SINGLE_INDIRECT_END as u64 + 5),
                              (DOUBLE_INDIRECT_END + 2, DOUBLE_INDIRECT_END as u64 + 2),
                              (MAX_BLOCKS - 1, MAX_BLOCKS as u64 - 1)] {
            resolve_block(&mut dev, &pool, &mut sb, &mut inode, true, b).unwrap();
            assert_eq!(last_allocated_block(&mut dev, &pool, &inode).unwrap(), Some(expected));
        }
        assert_eq!(pool.in_use(), 0);
    }

    #[test]
    fn last_allocated_block_ignores_empty_pointer_blocks() {
        let (mut dev, pool, mut sb) = full_image("last_alloc_empty", 4 * MIB);
        let mut inode = Inode::empty(2);
        resolve_block(&mut dev, &pool, &mut sb, &mut inode, true, 7).unwrap();

        inode.triple_indirect = alloc_block(&mut sb, &pool, &mut dev).unwrap();
        assert_eq!(last_allocated_block(&mut dev, &pool, &inode).unwrap(), Some(7));
    }

    #[test]
    fn walk_blocks_reports_roles_and_logical_numbers() {
        let (mut dev, pool, mut sb) = full_image("walk_roles", 4 * MIB);
        let mut inode = Inode::empty(2);
        let wanted = [0u32, 11, 12, SINGLE_INDIRECT_END, DOUBLE_INDIRECT_END + 3, MAX_BLOCKS - 1];
        let mut physical = Vec::new();
        for b in wanted {
            physical.push(resolve_block(&mut dev, &pool, &mut sb, &mut inode, true, b).unwrap());
        }

        let mut data = Vec::new();
        let mut pointers = 0;
        walk_blocks(&mut dev, &pool, &inode, &(0..u32::MAX), &mut |block, role| match role {
            BlockRole::Data(l) => data.push((l, block)),
            BlockRole::Pointer => pointers += 1,
        }).unwrap();
        data.sort();

        let _expected: Vec<(u64, u32)> = wanted.iter().zip(&physical).map(|(l, p)| (*l as u64, *p)).collect();
        assert_eq!(pointers, 1 + 2 + 3 + 2);
        assert_eq!(pool.in_use(), 0);
    }

    #[test]
    fn double_enospc_in_the_middle_is_recoverable() {
        let (mut dev, pool, mut sb) = full_image("dbl_enospc", 4 * MIB);
        let mut inode = Inode::empty(2);

        let free = sb.free_blocks;
        for _ in 0..free - 1 {
            alloc_block(&mut sb, &pool, &mut dev).unwrap();
        }

        assert_eq!(
            resolve_block(&mut dev, &pool, &mut sb, &mut inode, true, 1036),
            Err(FsError::ENOSPC)
        );
        assert_eq!(pool.in_use(), 0);
        assert_eq!(sb.free_blocks, 0);
        assert_ne!(inode.double_indirect, 0);

        free_blocks_from(&mut dev, &pool, &mut sb, &mut inode, 0).unwrap();
        assert_eq!(inode.double_indirect, 0);
        assert_eq!(sb.free_blocks, 1);
        assert_eq!(pool.in_use(), 0);
    }

    #[test]
    fn free_blocks_from_double_zone_table() {
        let blocks = [0u32, 12, 1036, 1037, 2060, 2061];
        let cases = [(0u32, 10u32), (12, 9), (13, 7), (1036, 7), (1037, 4), (2060, 3), (2061, 1)];

        for (from, expected) in cases {
            let (mut dev, pool, mut sb) = full_image(&format!("dbl_free_{from}"), 4 * MIB);
            let mut inode = Inode::empty(2);
            let start = sb.free_blocks;

            for b in blocks {
                resolve_block(&mut dev, &pool, &mut sb, &mut inode, true, b).unwrap();
            }
            assert_eq!(sb.free_blocks, start - 10);

            free_blocks_from(&mut dev, &pool, &mut sb, &mut inode, from).unwrap();
            assert_eq!(sb.free_blocks, start - 10 + expected);

            for b in blocks {
                let r = resolve_block(&mut dev, &pool, &mut sb, &mut inode, false, b).unwrap();
                if b < from {
                    assert_ne!(r, 0);
                } else {
                    assert_eq!(r, 0);
                }
            }

            if from <= 1036 {
                assert_eq!(inode.double_indirect, 0);
            } else {
                assert_ne!(inode.double_indirect, 0);
            }

            let free_now = sb.free_blocks;
            free_blocks_from(&mut dev, &pool, &mut sb, &mut inode, from).unwrap();
            assert_eq!(sb.free_blocks, free_now);
            assert_eq!(pool.in_use(), 0);
        }
    }

    #[test]
    fn double_free_then_allocate_again() {
        let (mut dev, pool, mut sb) = full_image("dbl_free_realloc", 4 * MIB);
        let mut inode = Inode::empty(2);
        let start = sb.free_blocks;

        for b in [1036, 1037, 2060] {
            resolve_block(&mut dev, &pool, &mut sb, &mut inode, true, b).unwrap();
        }
        free_blocks_from(&mut dev, &pool, &mut sb, &mut inode, 0).unwrap();
        assert_eq!(sb.free_blocks, start);

        resolve_block(&mut dev, &pool, &mut sb, &mut inode, true, 1036).unwrap();
        assert_eq!(sb.free_blocks, start - 3);
        assert_eq!(resolve_block(&mut dev, &pool, &mut sb, &mut inode, false, 1037).unwrap(), 0);
        assert_eq!(pool.in_use(), 0);
    }

    #[test]
    fn max_blocks_matches_the_pointer_layout() {
        assert_eq!(MAX_BLOCKS, 1_074_791_436);

        let (mut dev, pool, mut sb) = full_image("max_blocks_literal", 4 * MIB);
        let mut inode = Inode::empty(2);

        assert_ne!(resolve_block(&mut dev, &pool, &mut sb, &mut inode, true, 5_000).unwrap(), 0);
        assert_ne!(resolve_block(&mut dev, &pool, &mut sb, &mut inode, true, 1_049_611).unwrap(), 0);
        assert_ne!(resolve_block(&mut dev, &pool, &mut sb, &mut inode, true, 1_049_612).unwrap(), 0);
        assert_ne!(resolve_block(&mut dev, &pool, &mut sb, &mut inode, true, 1_074_791_435).unwrap(), 0);
        assert_eq!(
            resolve_block(&mut dev, &pool, &mut sb, &mut inode, true, 1_074_791_436),
            Err(FsError::EFBIG)
        );
        assert_eq!(pool.in_use(), 0);
    }
}