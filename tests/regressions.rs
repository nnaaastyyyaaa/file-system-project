use file_system_project::{
    bitmap::{get_bit, set_bit},
    directory::{add_entry, remove_entry, replace_in_entry},
    file_system_check::fsck,
    fs::Fs,
    inode::Type,
    inode_table,
    mem::BufferPool,
    perm::R,
    raw_device::{BLOCK_SIZE, FileDevice, RawDevice},
    test_utils::{MIB, assert_clean, temp_image},
};

fn setup(name: &str) -> Fs<FileDevice> {
    let image = temp_image(name);
    let device = FileDevice::create(image.to_str().unwrap(), 4 * MIB).unwrap();
    Fs::format_fs(device, BufferPool::new(), None).unwrap()
}

fn problems(fs: &mut Fs<FileDevice>) -> Vec<String> {
    fsck(&mut fs.device, &mut fs.superblock, &fs.pool).unwrap()
}

fn repaired(fs: &mut Fs<FileDevice>) -> file_system_project::repair::RepairReport {
    let report = fs.repair().unwrap();
    assert!(report.is_clean(), "{report:?}");
    assert_clean(fs);
    assert_eq!(fs.pool.in_use(), 0);
    report
}

fn id_of(fs: &mut Fs<FileDevice>, path: &str) -> u32 {
    fs.stat_file(path).unwrap().id
}

fn flip(fs: &mut Fs<FileDevice>, bitmap_block: u32, bit: usize) {
    let block = bitmap_block + (bit / (BLOCK_SIZE * 8)) as u32;
    let mut buf = [0u8; BLOCK_SIZE];
    fs.device.read(block, &mut buf).unwrap();
    let i = bit % (BLOCK_SIZE * 8);
    let now = get_bit(&buf, i);
    set_bit(&mut buf, i, !now);
    fs.device.write(block, &buf).unwrap();
}

fn data_file(fs: &mut Fs<FileDevice>, path: &str, blocks: usize, byte: u8) {
    fs.create_file(path, 0o644).unwrap();
    assert_eq!(fs.write(path, 0, &vec![byte; blocks * BLOCK_SIZE]).unwrap(), (blocks * BLOCK_SIZE) as u64);
}

fn remove_root_entry(fs: &mut Fs<FileDevice>, name: &str) {
    let mut root = inode_table::read(1, &mut fs.device, &fs.superblock, &fs.pool).unwrap();
    remove_entry(&mut fs.device, &mut fs.superblock, &mut root, &fs.pool, name).unwrap();
}

#[test]
fn repair_of_healthy_fs_changes_nothing() {
    let mut fs = setup("rep_healthy");
    fs.mkdir("d", 0o755).unwrap();
    data_file(&mut fs, "d/f", 3, 4);
    fs.symlink("d/f", "s").unwrap();
    let before = fs.superblock;

    let report = repaired(&mut fs);
    assert!(report.actions.is_empty(), "{:?}", report.actions);
    assert_eq!(fs.superblock, before);
    assert_eq!(fs.read("d/f", 0, 4).unwrap(), vec![4u8; 4]);
}

#[test]
fn wrong_nlink_is_corrected() {
    let mut fs = setup("rep_nlink");
    data_file(&mut fs, "f", 1, 1);
    fs.link("f", "g").unwrap();
    fs.mkdir("d", 0o755).unwrap();
    let (f, d) = (id_of(&mut fs, "f"), id_of(&mut fs, "d"));
    for (id, bad) in [(f, 9), (d, 0)] {
        let mut inode = inode_table::read(id, &mut fs.device, &fs.superblock, &fs.pool).unwrap();
        inode.nlink = bad;
        inode_table::write(&inode, &mut fs.device, &fs.superblock, &fs.pool).unwrap();
    }
    assert!(!problems(&mut fs).is_empty());

    repaired(&mut fs);
    assert_eq!(fs.stat_file("f").unwrap().nlink, 2);
    assert_eq!(fs.stat_file("d").unwrap().nlink, 2);
}

#[test]
fn damaged_bitmaps_and_counters_are_rebuilt() {
    let mut fs = setup("rep_bitmaps");
    data_file(&mut fs, "a", 4, 1);
    data_file(&mut fs, "b", 2, 2);
    let a = fs.stat_file("a").unwrap();
    let sb = fs.superblock;

    flip(&mut fs, sb.inode_bitmap_blocks_start, a.id as usize - 1);
    flip(&mut fs, sb.inode_bitmap_blocks_start, 50);
    flip(&mut fs, sb.data_bitmap_blocks_start, (a.direct[0] - sb.data_table_start) as usize);
    flip(&mut fs, sb.data_bitmap_blocks_start, 500);
    fs.superblock.free_blocks += 7;
    fs.superblock.free_inodes = 3;
    assert!(problems(&mut fs).len() >= 4);

    let report = repaired(&mut fs);
    assert!(!report.actions.is_empty());
    assert_eq!(fs.read("a", 0, 4).unwrap(), vec![1u8; 4]);
    assert_eq!(fs.read("b", 0, 4).unwrap(), vec![2u8; 4]);
    data_file(&mut fs, "c", 5, 3);
    assert_clean(&mut fs);
}

#[test]
fn lost_file_goes_to_lost_and_found() {
    let mut fs = setup("rep_lost_file");
    data_file(&mut fs, "f", 2, 6);
    let id = id_of(&mut fs, "f");
    remove_root_entry(&mut fs, "f");
    assert!(problems(&mut fs).iter().any(|p| p.contains("unreachable")));

    let report = repaired(&mut fs);
    assert!(report.actions.iter().any(|a| a.contains("lost+found")));
    let path = format!("/lost+found/#{id}");
    assert_eq!(fs.stat_file(&path).unwrap().nlink, 1);
    assert_eq!(fs.read(&path, 0, 8).unwrap(), vec![6u8; 8]);
    assert_eq!(fs.stat_file("/").unwrap().nlink, 3);
}

#[test]
fn lost_directory_is_reconnected_with_its_whole_subtree() {
    let mut fs = setup("rep_lost_dir");
    fs.mkdir("d", 0o755).unwrap();
    fs.mkdir("d/sub", 0o755).unwrap();
    data_file(&mut fs, "d/x", 1, 8);
    data_file(&mut fs, "d/sub/y", 1, 9);
    let d = id_of(&mut fs, "d");
    remove_root_entry(&mut fs, "d");

    repaired(&mut fs);
    let base = format!("/lost+found/#{d}");
    assert_eq!(fs.read(&format!("{base}/x"), 0, 1).unwrap(), vec![8u8]);
    assert_eq!(fs.read(&format!("{base}/sub/y"), 0, 1).unwrap(), vec![9u8]);
    let lf = id_of(&mut fs, "/lost+found");
    assert_eq!(id_of(&mut fs, &format!("{base}/..")), lf);
    assert_eq!(fs.ls("/lost+found").unwrap().len(), 3);
}

#[test]
fn two_lost_inodes_share_one_lost_and_found() {
    let mut fs = setup("rep_two_lost");
    data_file(&mut fs, "a", 1, 1);
    data_file(&mut fs, "b", 1, 2);
    remove_root_entry(&mut fs, "a");
    remove_root_entry(&mut fs, "b");

    repaired(&mut fs);
    assert_eq!(fs.ls("/lost+found").unwrap().len(), 4);
    assert_eq!(fs.ls("/").unwrap().iter().filter(|(_, n)| n == "lost+found").count(), 1);
}

#[test]
fn existing_lost_and_found_is_reused() {
    let mut fs = setup("rep_reuse_lf");
    fs.mkdir("lost+found", 0o700).unwrap();
    let lf = id_of(&mut fs, "lost+found");
    data_file(&mut fs, "f", 1, 1);
    remove_root_entry(&mut fs, "f");

    repaired(&mut fs);
    assert_eq!(id_of(&mut fs, "/lost+found"), lf);
    assert_eq!(fs.ls("/lost+found").unwrap().len(), 3);
}

#[test]
fn cross_linked_block_stays_with_the_first_owner() {
    let mut fs = setup("rep_crosslink");
    data_file(&mut fs, "a", 1, 0xAA);
    data_file(&mut fs, "b", 1, 0xBB);
    let a = fs.stat_file("a").unwrap();
    let mut b = fs.stat_file("b").unwrap();
    b.direct[0] = a.direct[0];
    inode_table::write(&b, &mut fs.device, &fs.superblock, &fs.pool).unwrap();
    assert!(problems(&mut fs).iter().any(|p| p.contains("already belonged")));

    repaired(&mut fs);
    assert_eq!(fs.read("a", 0, 2).unwrap(), vec![0xAA, 0xAA]);
    assert_eq!(fs.read("b", 0, 2).unwrap(), vec![0, 0]);
}

#[test]
fn dangling_directory_entry_is_removed() {
    let mut fs = setup("rep_dangling");
    fs.create_file("keep", 0o644).unwrap();
    let mut root = inode_table::read(1, &mut fs.device, &fs.superblock, &fs.pool).unwrap();
    add_entry(&mut fs.device, &mut fs.superblock, &mut root, &fs.pool, 100, "ghost").unwrap();
    add_entry(&mut fs.device, &mut fs.superblock, &mut root, &fs.pool, 999_999, "far").unwrap();

    let report = repaired(&mut fs);
    assert_eq!(report.actions.iter().filter(|a| a.contains("у нікуди")).count(), 2);
    let names: Vec<String> = fs.ls("/").unwrap().into_iter().map(|(_, n)| n).collect();
    assert!(names.contains(&"keep".to_string()));
    assert!(!names.contains(&"ghost".to_string()) && !names.contains(&"far".to_string()));
}

#[test]
fn blocks_beyond_size_and_outside_data_area_are_dropped() {
    let mut fs = setup("rep_blocks");
    data_file(&mut fs, "big", 3, 5);
    data_file(&mut fs, "out", 1, 6);
    let mut big = fs.stat_file("big").unwrap();
    big.size = BLOCK_SIZE as u64;
    inode_table::write(&big, &mut fs.device, &fs.superblock, &fs.pool).unwrap();
    let mut out = fs.stat_file("out").unwrap();
    out.direct[0] = 5;
    inode_table::write(&out, &mut fs.device, &fs.superblock, &fs.pool).unwrap();
    assert!(problems(&mut fs).len() >= 2);

    repaired(&mut fs);
    assert_eq!(fs.read("big", 0, 4).unwrap(), vec![5u8; 4]);
    assert_eq!(fs.stat_file("big").unwrap().direct[1], 0);
    assert_eq!(fs.stat_file("out").unwrap().direct[0], 0);
}

#[test]
fn wrong_dot_and_dotdot_entries_are_fixed() {
    let mut fs = setup("rep_dots");
    fs.mkdir("a", 0o755).unwrap();
    fs.mkdir("a/b", 0o755).unwrap();
    let mut b = fs.stat_file("a/b").unwrap();
    replace_in_entry(&mut fs.device, &mut fs.superblock, &mut b, &fs.pool, "..", 1).unwrap();
    replace_in_entry(&mut fs.device, &mut fs.superblock, &mut b, &fs.pool, ".", 1).unwrap();

    repaired(&mut fs);
    let (a, b) = (id_of(&mut fs, "a"), id_of(&mut fs, "a/b"));
    assert_eq!(id_of(&mut fs, "a/b/.."), a);
    assert_eq!(id_of(&mut fs, "a/b/."), b);
    assert_eq!(fs.stat_file("a").unwrap().nlink, 3);
    assert_eq!(fs.stat_file("/").unwrap().nlink, 3);
}

#[test]
fn broken_block_tree_is_reset_instead_of_failing() {
    let mut fs = setup("rep_tree");
    data_file(&mut fs, "f", 20, 7);
    data_file(&mut fs, "ok", 1, 1);
    let mut f = fs.stat_file("f").unwrap();
    assert_ne!(f.single_indirect, 0);
    f.single_indirect = 4_000_000_000;
    inode_table::write(&f, &mut fs.device, &fs.superblock, &fs.pool).unwrap();

    repaired(&mut fs);
    assert_eq!(fs.read("ok", 0, 1).unwrap(), vec![1u8]);
    assert_eq!(fs.stat_file("f").unwrap().single_indirect, 0);
}

#[test]
fn broken_orphan_list_is_cut_and_valid_one_is_kept() {
    let mut fs = setup("rep_orphans");
    data_file(&mut fs, "alive", 1, 1);
    data_file(&mut fs, "gone", 2, 2);
    let _fd = fs.open_fd("gone", R).unwrap();
    fs.unlink("gone").unwrap();
    let head = fs.superblock.orphan_head;
    assert_ne!(head, 0);

    let report = repaired(&mut fs);
    assert!(report.actions.is_empty(), "{:?}", report.actions);
    assert_eq!(fs.superblock.orphan_head, head);

    let alive = id_of(&mut fs, "alive");
    fs.superblock.orphan_head = alive;
    let report = repaired(&mut fs);
    assert!(report.actions.iter().any(|a| a.contains("orphan")));
    assert_eq!(fs.superblock.orphan_head, 0);
}

#[test]
fn repair_is_idempotent_and_survives_remount() {
    let name = "rep_idempotent";
    let mut fs = setup(name);
    data_file(&mut fs, "a", 3, 1);
    data_file(&mut fs, "b", 3, 2);
    fs.mkdir("d", 0o755).unwrap();
    data_file(&mut fs, "d/c", 2, 3);
    remove_root_entry(&mut fs, "d");
    let mut a = fs.stat_file("a").unwrap();
    a.nlink = 5;
    inode_table::write(&a, &mut fs.device, &fs.superblock, &fs.pool).unwrap();
    fs.superblock.free_blocks = 1;

    let first = repaired(&mut fs);
    assert!(!first.actions.is_empty());
    let second = repaired(&mut fs);
    assert!(second.actions.is_empty(), "{:?}", second.actions);

    let dev = fs.unmount().unwrap();
    let mut fs = Fs::mount(dev, BufferPool::new()).unwrap();
    assert_clean(&mut fs);
    assert_eq!(fs.read("a", 0, 1).unwrap(), vec![1u8]);
    fs.unlink("b").unwrap();
    assert_clean(&mut fs);
}

#[test]
fn repair_refuses_when_root_is_not_a_directory() {
    let mut fs = setup("rep_no_root");
    let mut root = inode_table::read(1, &mut fs.device, &fs.superblock, &fs.pool).unwrap();
    root.inode_type = Type::File;
    inode_table::write(&root, &mut fs.device, &fs.superblock, &fs.pool).unwrap();

    let report = fs.repair().unwrap();
    assert_eq!(report.unrepairable.len(), 1);
    assert!(!report.is_clean());
}

#[test]
fn lost_directory_without_dot_entries_is_reconnected_and_completed() {
    use file_system_project::{alloc::alloc_inode, inode::Inode};
    let mut fs = setup("rep_lost_dir_no_dots");
    let x = alloc_inode(&mut fs.superblock, &fs.pool, &mut fs.device).unwrap();
    let mut dir = Inode::empty(x);
    dir.inode_type = Type::Dir;
    dir.mode = 0o700;
    dir.nlink = 2;
    inode_table::write(&dir, &mut fs.device, &fs.superblock, &fs.pool).unwrap();

    repaired(&mut fs);

    let path = format!("lost+found/#{x}");
    let lf = id_of(&mut fs, "lost+found");
    let entries = fs.ls(&path).unwrap();
    assert!(entries.contains(&(x, ".".to_string())), "{entries:?}");
    assert!(entries.contains(&(lf, "..".to_string())), "{entries:?}");
    assert_eq!(fs.stat_file(&path).unwrap().nlink, 2);
}

#[test]
fn orphan_list_pointing_to_itself_is_survived_by_mount_and_fixed_by_repair() {
    use file_system_project::perm::R;
    let name = "rep_orphan_self";
    let image = temp_image(name);
    let mut fs = Fs::format_fs(FileDevice::create(image.to_str().unwrap(), 4 * MIB).unwrap(), BufferPool::new(), None).unwrap();
    data_file(&mut fs, "a", 20, 1);
    data_file(&mut fs, "b", 20, 2);
    let a = id_of(&mut fs, "a");
    let b = id_of(&mut fs, "b");
    let _fa = fs.open_fd("a", R).unwrap();
    let _fb = fs.open_fd("b", R).unwrap();
    fs.unlink("a").unwrap();
    fs.unlink("b").unwrap();
    assert_eq!(fs.superblock.orphan_head, b);

    let mut inode = inode_table::read(b, &mut fs.device, &fs.superblock, &fs.pool).unwrap();
    inode.orphan_next = b;
    inode_table::write(&inode, &mut fs.device, &fs.superblock, &fs.pool).unwrap();
    fs.sync().unwrap();
    drop(fs); 

    let mut fs = Fs::mount(FileDevice::open(image.to_str().unwrap()).unwrap(), BufferPool::new()).unwrap();
    let before = problems(&mut fs);
    println!("inode a = {a}, fsck after mount: {before:?}");
    repaired(&mut fs);
}

#[test]
fn reachable_directory_without_dot_is_reported_and_fixed() {
    let mut fs = setup("rep_missing_dot");
    fs.mkdir("a", 0o755).unwrap();
    fs.create_file("a/f", 0o644).unwrap();
    let a = fs.stat_file("a").unwrap();
    let mut block = [0u8; BLOCK_SIZE];
    fs.device.read(a.direct[0], &mut block).unwrap();
    block[..64].fill(0);
    fs.device.write(a.direct[0], &block).unwrap();

    let before = problems(&mut fs);
    assert!(before.iter().any(|p| p.contains(&format!("directory {}: entries \".\"", a.id))), "{before:?}");

    repaired(&mut fs);
    assert_eq!(id_of(&mut fs, "a/."), a.id);
    assert!(fs.stat_file("a/f").is_ok());
}
