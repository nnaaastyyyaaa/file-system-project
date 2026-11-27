use std::{collections::{HashMap, HashSet, VecDeque}};

use crate::{bitmap::{BITS_PER_BLOCK, count_zero_bits, get_bit}, codec::get_u32, directory, error::{FsError, FsResult}, indirection::POINTERS_PER_BLOCK, inode::Type, inode_table,mem::BufferPooll, raw_device::{BLOCK_SIZE, RawDevice}, superblock::{ROOT_INODE, Superblock}};

fn check_logical(problems: &mut Vec<String>, inode_id: u32, block: u32, logical: u64, max_blocks: u64) {
    if logical >= max_blocks {
        problems.push(format!(
            "inode {}: block {} (logical index {}) lies beyond size", inode_id, block, logical
        ));
    }
}

pub fn fsck<D: RawDevice>(device: &mut D, superblock: &mut Superblock, pool: &BufferPooll) -> FsResult<Vec<String>>{
    let mut visited:HashSet<u32> = HashSet::new();
    let mut inode_queue:VecDeque<u32> = VecDeque::new();
    let mut inode_nlink_counters:HashMap<u32, u32> = HashMap::new();
    let mut inode_blocks: HashMap<u32, u32> = HashMap::new();
    let mut problems:Vec<String>  = Vec::new();

    inode_queue.push_front(ROOT_INODE);

    while inode_queue.len() != 0 {
        let curr_inode_id = inode_queue.pop_front().ok_or(FsError::CORRUPT)?;
        if !visited.insert(curr_inode_id){
            continue;
        }
        let mut curr_inode = inode_table::read(curr_inode_id, device, superblock, &pool)?;
        let max_blocks = (curr_inode.size as u64).div_ceil(BLOCK_SIZE as u64);

        if curr_inode.inode_type == Type::Dir {
            let entries = directory::list(device, superblock, &mut curr_inode, &pool)?;
            for entry in entries {
                *inode_nlink_counters.entry(entry.0).or_insert(0) += 1;
                inode_queue.push_front(entry.0);
            }
        }

        for n in 0..12 {
            if curr_inode.direct[n] == 0{
                continue;
            }

            if inode_blocks.contains_key(&curr_inode.direct[n]) {
                problems.push(format!("block {} has already belonged to another inode", &curr_inode.direct[n]));
            }
            inode_blocks.insert(curr_inode.direct[n], curr_inode_id);
            check_logical(&mut problems, curr_inode_id, curr_inode.direct[n], n as u64, max_blocks);
        }

        if curr_inode.single_indirect != 0 {
            if inode_blocks.contains_key(&curr_inode.single_indirect) {
                problems.push(format!("block {} has already belonged to another inode", &curr_inode.single_indirect));
            }
            inode_blocks.insert(curr_inode.single_indirect, curr_inode_id);

            let mut single_pointers_block = [0u8; BLOCK_SIZE];
            device.read(curr_inode.single_indirect, &mut single_pointers_block)?;
            for n in 0..POINTERS_PER_BLOCK{
                let data_block = get_u32(&single_pointers_block, n as usize * 4);
                if data_block == 0 {
                    continue;
                }
                if inode_blocks.contains_key(&data_block) {
                    problems.push(format!("block {} has already belonged to another inode", &data_block));
                }
                inode_blocks.insert(data_block, curr_inode_id);
                check_logical(&mut problems, curr_inode_id, data_block, 12 + n as u64, max_blocks);
            }
        }

        if curr_inode.double_indirect != 0 {
            if inode_blocks.contains_key(&curr_inode.double_indirect) {
                problems.push(format!("block {} has already belonged to another inode", &curr_inode.double_indirect));
            }
            inode_blocks.insert(curr_inode.double_indirect, curr_inode_id);
    
            let mut single_pointers_buff = [0u8; BLOCK_SIZE];
            device.read(curr_inode.double_indirect, &mut single_pointers_buff)?;
            for n in 0..POINTERS_PER_BLOCK{
                let single_pointer_block_num = get_u32(&single_pointers_buff, n as usize * 4);
                if single_pointer_block_num == 0 {
                    continue;
                }
                if inode_blocks.contains_key(&single_pointer_block_num) {
                    problems.push(format!("block {} has already belonged to another inode", &single_pointer_block_num));
                }
                inode_blocks.insert(single_pointer_block_num, curr_inode_id);
    
                let mut buff = [0u8; BLOCK_SIZE];
                device.read(single_pointer_block_num, &mut buff)?;
                for x in 0..POINTERS_PER_BLOCK{
                    let data_block = get_u32(&buff, x as usize * 4);
                    if data_block == 0 {
                        continue;
                    }
                    if inode_blocks.contains_key(&data_block) {
                        problems.push(format!("block {} has already belonged to another inode", &data_block));
                    }
                    inode_blocks.insert(data_block, curr_inode_id);
                    let logical = 12 + POINTERS_PER_BLOCK as u64 + n as u64 * POINTERS_PER_BLOCK as u64 + x as u64;
                    check_logical(&mut problems, curr_inode_id, data_block, logical, max_blocks);
                }
            }
        }

        let block_in_bitmap = superblock.inode_bitmap_blocks_start + ( (curr_inode_id - 1)/ BITS_PER_BLOCK as u32);
        let mut block = [0u8; BLOCK_SIZE];
        device.read(block_in_bitmap, &mut block)?;
        let bit = get_bit(&block, (curr_inode_id as usize - 1) % BITS_PER_BLOCK);
        if !bit {
            problems.push(format!("inode {} is reachable but its bitmap bit is 0", curr_inode_id));
        }
    }

    for (&b, &owner) in inode_blocks.iter() {
    if b < superblock.data_table_start || b >= superblock.data_table_start + superblock.data_table_blocks
        {
            problems.push(format!("inode {} points to block {} outside data area", owner, b));
        }
    }

    let mut zero_inodes = 0;
    for n in 0..superblock.total_inodes.div_ceil(BITS_PER_BLOCK as u32) {
        let mut bitmap_block = [0u8; BLOCK_SIZE];
        device.read(superblock.inode_bitmap_blocks_start + n, &mut bitmap_block)?;
        zero_inodes += count_zero_bits(&bitmap_block);

        for bit in 0..BITS_PER_BLOCK {
            let id = n as usize * BITS_PER_BLOCK + bit + 1;
            if id > superblock.total_inodes as usize { break; }
            if get_bit(&bitmap_block, bit) && !visited.contains(&(id as u32)) {
                problems.push(format!("inode {} is marked used in bitmap but unreachable", id));
            }
        }
    }

    if superblock.free_inodes != zero_inodes as u32{
        problems.push(format!("free_inodes is {} but bitmap has {} zero bits", superblock.free_inodes, zero_inodes));
    }

    let mut zero_blocks = 0;
    for n in 0..superblock.data_table_blocks.div_ceil(BITS_PER_BLOCK as u32) {
        let mut bitmap_block = [0u8; BLOCK_SIZE];
        device.read(superblock.data_bitmap_blocks_start + n, &mut bitmap_block)?;
        zero_blocks += count_zero_bits(&bitmap_block);

        for bit in 0..BITS_PER_BLOCK {
            let idx = n as usize * BITS_PER_BLOCK + bit; 
            if idx as u32 >= superblock.data_table_blocks  { break; } 
            let blk = superblock.data_table_start + idx as u32;
            let set = get_bit(&bitmap_block, bit);
            let owned = inode_blocks.contains_key(&blk);
            if owned && !set {
                problems.push(format!("block {} is used but bitmap says free", blk));
            }
            if set && !owned {
                problems.push(format!("block {} is marked used but nobody owns it", blk));
            }
        }
    }

    if superblock.free_blocks != zero_blocks as u32 {
        problems.push(format!("free_blocks is {} but bitmap has {} zero bits", superblock.free_blocks, zero_blocks));
    }

    for item in inode_nlink_counters {
        let inode = inode_table::read(item.0, device, superblock, &pool)?;
        if inode.nlink != item.1 {
            problems.push(format!("inode {}: nlink is {} but {} directory entries point to it", item.0, inode.nlink, item.1));
        }
    }
    Ok(problems)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{
        directory::{add_entry, replace_in_entry},
        fs::Fs,
        inode::Inode,
        perm::{R, W},
        raw_device::FileDevice,
        test_utils::{MIB, temp_image},
    };

    fn new_fs_sized(name: &str, size: u64) -> Fs<FileDevice> {
        let image = temp_image(name);
        let device = FileDevice::create(image.to_str().unwrap(), size).unwrap();
        Fs::format_fs(device, BufferPooll::new(), Some(128)).unwrap()
    }

    fn new_fs(name: &str) -> Fs<FileDevice> {
        new_fs_sized(name, 4 * MIB)
    }

    fn run(fs: &mut Fs<FileDevice>) -> Vec<String> {
        let problems = fsck(&mut fs.device, &mut fs.superblock, &fs.pool).unwrap();
        assert_eq!(fs.pool.in_use(), 0, "fsck leaked buffers from the pool");
        problems
    }

    fn assert_clean(fs: &mut Fs<FileDevice>) {
        let problems = run(fs);
        assert!(problems.is_empty(), "{:?}", problems);
    }

    fn has(problems: &[String], needle: &str) -> bool {
        problems.iter().any(|s| s.contains(needle))
    }

    fn read_inode(fs: &mut Fs<FileDevice>, id: u32) -> Inode {
        inode_table::read(id, &mut fs.device, &fs.superblock, &fs.pool).unwrap()
    }

    fn write_inode(fs: &mut Fs<FileDevice>, inode: &Inode) {
        inode_table::write(inode, &mut fs.device, &fs.superblock, &fs.pool).unwrap();
    }

    fn write_data(fs: &mut Fs<FileDevice>, path: &str, data: &[u8]) {
        let fd = fs.open(path, R | W).unwrap();
        let n = fs.write(fd, data).unwrap();
        assert_eq!(n, data.len() as u64);
        fs.close(fd).unwrap();
    }

    // Перевертає біт у bitmap. Сама перевіряє, що порядок бітів збігається з get_bit.
    fn flip_bit<D: RawDevice>(device: &mut D, bitmap_start: u32, bit_index: usize) {
        let blk = bitmap_start + (bit_index / BITS_PER_BLOCK) as u32;
        let mut buf = [0u8; BLOCK_SIZE];
        device.read(blk, &mut buf).unwrap();
        let i = bit_index % BITS_PER_BLOCK;
        let before = get_bit(&buf, i);
        buf[i / 8] ^= 1 << (i % 8);
        assert_ne!(get_bit(&buf, i), before, "flip_bit: порядок бітів не збігається з get_bit");
        device.write(blk, &buf).unwrap();
    }

    // ---------- коректні ФС: список має бути порожнім ----------

    #[test]
    fn fresh_fs_is_clean() {
        let mut fs = new_fs("fsck_fresh");
        assert_clean(&mut fs);
    }

    #[test]
    fn fs_after_operations_is_clean() {
        let mut fs = new_fs("fsck_ops");
        fs.mkdir("a", 0o755).unwrap();
        fs.mkdir("a/b", 0o755).unwrap();
        fs.create_file("f", 0o644).unwrap();
        fs.create_file("a/b/g", 0o644).unwrap();
        fs.link("f", "a/b/f_link").unwrap();
        fs.symlink("/a/b", "sl").unwrap();
        write_data(&mut fs, "a/b/g", &vec![7u8; 3 * BLOCK_SIZE]);
        assert_clean(&mut fs);
    }

    #[test]
    fn fs_with_big_file_is_clean() {
        // single + double indirect; потрібен більший образ
        let mut fs = new_fs_sized("fsck_big", 16 * MIB);
        fs.create_file("big", 0o644).unwrap();
        let blocks = 12 + POINTERS_PER_BLOCK as usize + 5;
        write_data(&mut fs, "big", &vec![1u8; blocks * BLOCK_SIZE]);
        assert_clean(&mut fs);
    }

    #[test]
    fn fs_with_holes_is_clean() {
        let mut fs = new_fs("fsck_holes");
        fs.create_file("trunc", 0o644).unwrap();
        fs.truncate("trunc", 10 * BLOCK_SIZE as u64).unwrap();

        fs.create_file("seek", 0o644).unwrap();
        let fd = fs.open("seek", R | W).unwrap();
        fs.seek(fd, 5 * BLOCK_SIZE as u64).unwrap();
        fs.write(fd, b"x").unwrap();
        fs.close(fd).unwrap();

        assert_clean(&mut fs);
    }

    #[test]
    fn fs_after_unlink_rmdir_truncate_is_clean() {
        let mut fs = new_fs("fsck_cleanup");
        fs.mkdir("d", 0o755).unwrap();
        fs.mkdir("d/sub", 0o755).unwrap();
        fs.create_file("d/f", 0o644).unwrap();
        write_data(&mut fs, "d/f", &vec![1u8; 20 * BLOCK_SIZE]);
        fs.truncate("d/f", 3 * BLOCK_SIZE as u64).unwrap();
        fs.link("d/f", "d/f2").unwrap();
        fs.unlink("d/f").unwrap();
        fs.unlink("d/f2").unwrap();
        fs.rmdir("d/sub").unwrap();
        assert_clean(&mut fs);
    }

    #[test]
    fn fs_after_move_dir_between_parents_is_clean() {
        let mut fs = new_fs("fsck_move");
        fs.mkdir("a", 0o755).unwrap();
        fs.mkdir("b", 0o755).unwrap();
        fs.mkdir("a/c", 0o755).unwrap();
        fs.create_file("a/c/f", 0o644).unwrap();
        fs.move_file("b/c", "a/c").unwrap(); // (new_path, old_path)
        assert_clean(&mut fs);
    }

    #[test]
    fn open_unlinked_file_is_reported_until_closed() {
        // fsck треба запускати, коли все закрито: відкритий, але видалений файл виглядає як витік
        let mut fs = new_fs("fsck_open_unlinked");
        fs.create_file("f", 0o644).unwrap();
        let fd = fs.open("f", R).unwrap();
        fs.unlink("f").unwrap();
        assert!(has(&run(&mut fs), "unreachable"));

        fs.close(fd).unwrap();
        assert_clean(&mut fs);
    }

    // ---------- зіпсований образ: fsck має це побачити ----------

    #[test]
    fn detects_wrong_nlink() {
        let mut fs = new_fs("fsck_nlink");
        let f = fs.create_file("f", 0o644).unwrap();
        let mut inode = read_inode(&mut fs, f);
        inode.nlink += 5;
        write_inode(&mut fs, &inode);

        let problems = run(&mut fs);
        assert!(has(&problems, "nlink"), "{:?}", problems);
    }

    #[test]
    fn detects_cleared_inode_bit() {
        let mut fs = new_fs("fsck_inode_bit");
        let f = fs.create_file("f", 0o644).unwrap();
        flip_bit(&mut fs.device, fs.superblock.inode_bitmap_blocks_start, (f - 1) as usize);

        let problems = run(&mut fs);
        assert!(has(&problems, "bitmap bit is 0"), "{:?}", problems);
    }

    #[test]
    fn detects_leaked_inode() {
        let mut fs = new_fs("fsck_leak_inode");
        let last = (fs.superblock.total_inodes - 1) as usize;
        flip_bit(&mut fs.device, fs.superblock.inode_bitmap_blocks_start, last);

        let problems = run(&mut fs);
        assert!(has(&problems, "unreachable"), "{:?}", problems);
    }

    #[test]
    fn detects_cleared_block_bit() {
        let mut fs = new_fs("fsck_block_bit");
        let f = fs.create_file("f", 0o644).unwrap();
        write_data(&mut fs, "f", &vec![1u8; BLOCK_SIZE]);
        let blk = read_inode(&mut fs, f).direct[0];
        let idx = (blk - fs.superblock.data_table_start) as usize;
        flip_bit(&mut fs.device, fs.superblock.data_bitmap_blocks_start, idx);

        let problems = run(&mut fs);
        assert!(has(&problems, "bitmap says free"), "{:?}", problems);
    }

    #[test]
    fn detects_leaked_block() {
        let mut fs = new_fs("fsck_leak_block");
        let last = (fs.superblock.data_table_blocks - 1) as usize;
        flip_bit(&mut fs.device, fs.superblock.data_bitmap_blocks_start, last);

        let problems = run(&mut fs);
        assert!(has(&problems, "nobody owns it"), "{:?}", problems);
    }

    #[test]
    fn detects_wrong_free_counters() {
        let mut fs = new_fs("fsck_counters");
        fs.superblock.free_inodes += 1;
        fs.superblock.free_blocks += 1;

        let problems = run(&mut fs);
        assert!(has(&problems, "free_inodes"), "{:?}", problems);
        assert!(has(&problems, "free_blocks"), "{:?}", problems);
    }

    #[test]
    fn detects_block_shared_by_two_inodes() {
        let mut fs = new_fs("fsck_shared");
        let f1 = fs.create_file("f1", 0o644).unwrap();
        let f2 = fs.create_file("f2", 0o644).unwrap();
        write_data(&mut fs, "f1", &vec![1u8; BLOCK_SIZE]);
        write_data(&mut fs, "f2", &vec![2u8; BLOCK_SIZE]);

        let i1 = read_inode(&mut fs, f1);
        let mut i2 = read_inode(&mut fs, f2);
        i2.direct[0] = i1.direct[0];
        write_inode(&mut fs, &i2);

        let problems = run(&mut fs);
        assert!(has(&problems, "already belonged"), "{:?}", problems);
    }

    #[test]
    fn detects_block_beyond_size() {
        let mut fs = new_fs("fsck_beyond");
        let f = fs.create_file("f", 0o644).unwrap();
        write_data(&mut fs, "f", &vec![1u8; 2 * BLOCK_SIZE]);
        let mut inode = read_inode(&mut fs, f);
        inode.size = 1; // другий блок тепер за межею size
        write_inode(&mut fs, &inode);

        let problems = run(&mut fs);
        assert!(has(&problems, "beyond size"), "{:?}", problems);
    }

    #[test]
    fn detects_block_outside_data_area() {
        let mut fs = new_fs("fsck_outside");
        let f = fs.create_file("f", 0o644).unwrap();
        write_data(&mut fs, "f", &vec![1u8; BLOCK_SIZE]);
        let mut inode = read_inode(&mut fs, f);
        inode.direct[0] = 1; // службовий блок
        write_inode(&mut fs, &inode);

        let problems = run(&mut fs);
        assert!(has(&problems, "outside data area"), "{:?}", problems);
    }

    #[test]
    fn terminates_and_detects_broken_dotdot() {
        // ".." у b веде на саму b: fsck має завершитися і побачити розбіжність nlink
        let mut fs = new_fs("fsck_dotdot");
        fs.mkdir("a", 0o755).unwrap();
        let b = fs.mkdir("a/b", 0o755).unwrap();
        let mut ib = read_inode(&mut fs, b);
        replace_in_entry(&mut fs.device, &mut fs.superblock, &mut ib, &fs.pool, "..", b).unwrap();

        let problems = run(&mut fs);
        assert!(has(&problems, "nlink"), "{:?}", problems);
    }

    #[test]
    fn terminates_on_directory_cycle() {
        // у b з'являється запис "loop" -> a, тож утворюється цикл a -> b -> a
        let mut fs = new_fs("fsck_cycle");
        let a = fs.mkdir("a", 0o755).unwrap();
        let b = fs.mkdir("a/b", 0o755).unwrap();
        let mut ib = read_inode(&mut fs, b);
        add_entry(&mut fs.device, &mut fs.superblock, &mut ib, &fs.pool, a, "loop").unwrap();

        let problems = run(&mut fs);
        assert!(has(&problems, "nlink"), "{:?}", problems);
    }
}