use file_system_project::{
    directory::{list, lookup}, dirent::ENTRY_SIZE, error::{FsError, Result},
    fs::{Fs, MAX_OPEN_FILES, OpenedFile}, file_io::read_file, inode::Type, inode_table,
    journal::{Journal, image_block}, mem::BufferPool,
    perm::{CurrentUser, R, ROOT_USER, W, X}, raw_device::{Block, BLOCK_SIZE, FileDevice, RawDevice},
    superblock::{ROOT_INODE, Superblock},
    test_utils::{MIB, assert_clean, mk_node_tree, temp_image}
};

const USER: CurrentUser = CurrentUser { uid: 1000, gid: 1000 };

const OTHER: CurrentUser = CurrentUser { uid: 2000, gid: 2000 };

fn try_setup(name: &str, size: u64, inodes: Option<u32>) -> Result<Fs<FileDevice>> {
    let image = temp_image(name);
    let device = FileDevice::create(image.to_str().unwrap(), size).unwrap();
    Fs::format_fs(device, BufferPool::new(), inodes)
}

fn setup_with(name: &str, size: u64, inodes: Option<u32>) -> Fs<FileDevice> {
    try_setup(name, size, inodes).unwrap()
}

fn setup(name: &str) -> Fs<FileDevice> {
    setup_with(name, 4 * MIB, None)
}

fn counters<D: RawDevice>(fs: &Fs<D>) -> (u32, u32) {
    (fs.superblock.free_inodes, fs.superblock.free_blocks)
}

fn remount(name: &str) -> Result<Fs<FileDevice>> {
    let image = temp_image(name);
    Fs::mount(FileDevice::open(image.to_str().unwrap()).unwrap(), BufferPool::new())
}

fn raw_block(name: &str, n: u32) -> Block {
    let image = temp_image(name);
    let mut d = FileDevice::open(image.to_str().unwrap()).unwrap();
    let mut b = [0u8; BLOCK_SIZE];
    d.read(n, &mut b).unwrap();
    b
}

fn raw_sb(name: &str) -> Superblock {
    Superblock::decode(&raw_block(name, 0)).unwrap()
}

fn image_with_pending_tx(name: &str, clean: bool) -> (u32, Superblock) {
    let fs = setup(name);
    let sb = fs.superblock;
    let dev = fs.unmount().unwrap();
    let target = sb.data_table_start + 3;

    let pool = BufferPool::new();
    let mut j = Journal::new(dev, sb.journal_start, sb.journal_blocks, &pool).unwrap();
    j.begin().unwrap();
    j.write(target, &[0xABu8; BLOCK_SIZE]).unwrap();
    j.write_log(&pool).unwrap();

    if !clean {
        let mut s = sb;
        s.clean_unmount = 0;
        let mut buff = [0u8; BLOCK_SIZE];
        s.encode(&mut buff);
        j.inner.write(0, &buff).unwrap();
    }
    (target, sb)
}

fn assert_rejected(name: &str, mutate: impl FnOnce(&mut Superblock)) {
    let fs = setup(name);
    drop(fs.unmount().unwrap());

    let mut sb = raw_sb(name);
    mutate(&mut sb);
    let mut buff = [0u8; BLOCK_SIZE];
    sb.encode(&mut buff);
    let image = temp_image(name);
    FileDevice::open(image.to_str().unwrap()).unwrap().write(0, &buff).unwrap();

    let before = raw_block(name, 0);
    assert_eq!(remount(name).err(), Some(FsError::CORRUPT));
    assert_eq!(raw_block(name, 0), before, "mount не повинен писати на диск при відмові");
}

#[test]
fn test_format(){
    let fs = setup_with("test_format", 4 * MIB, Some(128));

    assert_eq!(fs.cwd, 1);
    assert_eq!(fs.superblock.total_inodes, 128);
    assert_eq!(fs.superblock.free_inodes, fs.superblock.total_inodes - 1);
    assert_eq!(fs.superblock.free_blocks, fs.superblock.data_table_blocks - 1);
    assert_eq!(fs.pool.in_use(), 0);
    assert!(fs.opened_files.is_empty());
    assert!(fs.opened_inodes.is_empty());
}

#[test]
fn format_root_inode_is_described_on_disk(){
    let mut fs = setup_with("format_root_inode_is_described_on_disk", 4 * MIB, Some(128));

    let root = inode_table::read(ROOT_INODE, &mut fs.device, &fs.superblock, &fs.pool).unwrap();

    assert_eq!(root.inode_type, Type::Dir);
    assert_eq!(root.nlink, 2);
    assert_eq!(root.size, 2 * ENTRY_SIZE as u64);
    assert_ne!(root.direct[0], 0);
    assert_eq!(fs.pool.in_use(), 0);
}

#[test]
fn format_root_contains_dot_and_dotdot(){
    let mut fs = setup_with("format_root_contains_dot_and_dotdot", 4 * MIB, Some(128));

    let mut root = inode_table::read(ROOT_INODE, &mut fs.device, &fs.superblock, &fs.pool).unwrap();
    let entries = list(&mut fs.device, &mut fs.superblock, &mut root, &fs.pool).unwrap();

    assert_eq!(entries.len(), 2);
    assert_eq!(entries[0], (1, ".".to_string()));
    assert_eq!(entries[1], (1, "..".to_string()));
    assert_eq!(fs.pool.in_use(), 0);
}

#[test]
fn format_too_small_image_returns_err(){
    assert_eq!(try_setup("format_too_small_image_returns_err", MIB, Some(100)).err(), Some(FsError::EINVAL));
}

#[test]
fn format_rounds_inode_count_up_to_full_block(){
    let fs = setup_with("format_rounds_inode_count_up_to_full_block", 4 * MIB, Some(100));

    assert_eq!(fs.superblock.total_inodes, 128);
    assert_eq!(fs.superblock.free_inodes, 127);
}

#[test]
fn format_zero_inodes_returns_err(){
    assert_eq!(try_setup("format_zero_inodes_returns_err", 4 * MIB, Some(0)).err(), Some(FsError::EINVAL));
}

#[test]
fn format_marks_fs_as_mounted(){
    let fs = setup("format_marks_fs_as_mounted");

    assert_eq!(fs.superblock.clean_unmount, 0);
    assert_eq!(raw_sb("format_marks_fs_as_mounted").clean_unmount, 0);
}

#[test]
fn create_adds_name_to_root(){
    let mut fs = setup_with("create_adds_name_to_root", 4 * MIB, Some(128));
    let file_id = fs.create_file("my_file", 0o644).unwrap();

    let mut root = inode_table::read(ROOT_INODE, &mut fs.device, &fs.superblock, &fs.pool).unwrap();
    let entries = list(&mut fs.device, &mut fs.superblock, &mut root, &fs.pool).unwrap();
    assert_eq!(entries[2], (file_id, "my_file".to_string()));
    assert_eq!(fs.pool.in_use(), 0);
}

#[test]
fn create_writes_inode_to_disk(){
    let mut fs = setup_with("create_writes_inode_to_disk", 4 * MIB, Some(128));
    let file_id = fs.create_file("my_file", 0o644).unwrap();

    let inode = inode_table::read(file_id, &mut fs.device, &fs.superblock, &fs.pool).unwrap();
    assert_eq!(inode.inode_type, Type::File);
    assert_eq!(inode.nlink, 1);
    assert_eq!(inode.size, 0);
    assert_eq!(fs.pool.in_use(), 0);
}

#[test]
fn create_correctly_updates_sb_values(){
    let mut fs = setup_with("create_correctly_updates_sb_values", 4 * MIB, Some(128));
    let (inodes_before, blocks_before) = counters(&fs);

    fs.create_file("my_file", 0o644).unwrap();

    assert_eq!(counters(&fs), (inodes_before - 1, blocks_before));
    assert_eq!(fs.pool.in_use(), 0);
}

#[test]
fn create_correctly_handles_error(){
    let mut fs = setup_with("create_correctly_handles_error", 4 * MIB, Some(128));
    let (inodes_before, blocks_before) = counters(&fs);

    let first_id = fs.create_file("my_file", 0o644).unwrap();
    assert_eq!(fs.create_file("my_file", 0o644), Err(FsError::EEXIST));

    let second_id = fs.create_file("my_file2", 0o644).unwrap();
    assert_eq!(first_id, second_id - 1);
    assert_eq!(counters(&fs), (inodes_before - 2, blocks_before));
    assert_eq!(fs.pool.in_use(), 0);
}

#[test]
fn create_with_invalid_name_returns_err(){
    let mut fs = setup_with("create_with_invalid_name_returns_err", 4 * MIB, Some(128));

    assert_eq!(fs.create_file("", 0o644), Err(FsError::EINVAL));
    assert_eq!(fs.create_file(&"a".repeat(65), 0o644), Err(FsError::ENAMETOOLONG));
    assert_eq!(fs.create_file("a/", 0o644), Err(FsError::EINVAL));
}

#[test]
fn create_dot_names_return_eexist(){
    let mut fs = setup_with("create_dot_names_return_eexist", 4 * MIB, Some(128));

    assert_eq!(fs.create_file(".", 0o644), Err(FsError::EEXIST));
    assert_eq!(fs.create_file("..", 0o644), Err(FsError::EEXIST));
}

#[test]
fn create_too_many_files_returns_enospc(){
    let mut fs = setup_with("create_too_many_files_returns_enospc", 4 * MIB, Some(32));

    for i in 0..31 {
        fs.create_file(&format!("file{}", i), 0o644).unwrap();
    }
    assert_eq!(fs.create_file("file32", 0o644), Err(FsError::ENOSPC));
    assert_eq!(fs.pool.in_use(), 0);
    assert_clean(&mut fs);
}

#[test]
fn creates_many_files_without_error(){
    let mut fs = setup_with("creates_many_files_without_error", 4 * MIB, Some(128));

    for i in 0..72 {
        fs.create_file(&format!("file{}", i), 0o644).unwrap();
    }

    let mut root = inode_table::read(ROOT_INODE, &mut fs.device, &fs.superblock, &fs.pool).unwrap();
    let entries = list(&mut fs.device, &mut fs.superblock, &mut root, &fs.pool).unwrap();
    assert_eq!(entries.len(), 74);

    for i in 0..72 {
        let id = lookup(&mut fs.device, &mut fs.superblock, &mut root, &fs.pool, &format!("file{}", i)).unwrap();
        assert_eq!(id, i + 2);
    }

    assert_eq!(fs.superblock.free_inodes, fs.superblock.total_inodes - 73);
    assert_clean(&mut fs);
}

#[test]
fn create_file_with_invalid_mode_returns_einval_and_changes_nothing(){
    let mut fs = setup("create_file_with_invalid_mode");
    let before = counters(&fs);

    assert_eq!(fs.create_file("a", 0o1000), Err(FsError::EINVAL));
    assert_eq!(fs.create_file("b", 0o4755), Err(FsError::EINVAL));
    assert_eq!(fs.create_file("c", 0o10000), Err(FsError::EINVAL));

    assert_eq!(counters(&fs), before);
    assert_eq!(fs.ls("").unwrap().len(), 2);
    assert_eq!(fs.pool.in_use(), 0);
}

#[test]
fn created_inode_gets_mode_and_owner_of_current_user(){
    let mut fs = setup("created_inode_gets_mode_and_owner");
    fs.set_user(USER);

    let f = fs.create_file("f", 0o640).unwrap();
    let d = fs.mkdir("d", 0o750).unwrap();
    let s = fs.symlink("f", "s").unwrap();

    let file = inode_table::read(f, &mut fs.device, &fs.superblock, &fs.pool).unwrap();
    let dir = inode_table::read(d, &mut fs.device, &fs.superblock, &fs.pool).unwrap();
    let sym = inode_table::read(s, &mut fs.device, &fs.superblock, &fs.pool).unwrap();

    assert_eq!((file.mode, file.uid, file.gid), (0o640, 1000, 1000));
    assert_eq!((dir.mode, dir.uid, dir.gid), (0o750, 1000, 1000));
    assert_eq!((sym.uid, sym.gid), (1000, 1000));
    assert_eq!(fs.pool.in_use(), 0);
}

#[test]
fn stat_file_returns_correct_inode(){
    let mut fs = setup_with("stat_file_returns_correct_inode", 4 * MIB, Some(128));

    fs.create_file("data", 0o644).unwrap();
    let inode = fs.stat_file("data").unwrap();
    assert_eq!(inode.id, 2);
    assert_eq!(inode.inode_type, Type::File);
    assert_eq!(inode.nlink, 1);
    assert_eq!(inode.size, 0);
    assert_eq!(inode.mode, 0o644);
    assert_eq!(fs.pool.in_use(), 0);
}

#[test]
fn stat_file_returns_err_for_nonexistent_file(){
    let mut fs = setup_with("stat_file_returns_err_for_nonexistent_file", 4 * MIB, Some(128));

    assert_eq!(fs.stat_file("data"), Err(FsError::ENOENT));
    assert_eq!(fs.pool.in_use(), 0);
}

#[test]
fn stat_of_dot_and_dotdot(){
    let mut fs = setup_with("stat_of_dot_and_dotdot", 4 * MIB, Some(128));

    assert_eq!(fs.stat_file(".").unwrap().id, 1);
    assert_eq!(fs.stat_file("..").unwrap().id, 1);
    assert_eq!(fs.pool.in_use(), 0);
}

#[test]
fn stat_returns_the_same_data_for_same_inodes(){
    let mut fs = setup_with("stat_returns_the_same_data", 4 * MIB, Some(128));

    let dot_inode = fs.stat_file(".").unwrap();
    let dot_inode_clone = fs.stat_file(".").unwrap();
    assert_eq!(dot_inode, dot_inode_clone);
}

#[test]
fn ls_after_format_returns_dot_and_dotdot(){
    let mut fs = setup_with("ls_after_format_returns_dot_and_dotdot", 4 * MIB, Some(128));

    let entries = fs.ls("").unwrap();

    assert_eq!(entries.len(), 2);
    assert_eq!(entries[0], (1, ".".to_string()));
    assert_eq!(entries[1], (1, "..".to_string()));
    assert_eq!(fs.pool.in_use(), 0);
}

#[test]
fn ls_shows_created_files(){
    let mut fs = setup_with("ls_shows_created_files", 4 * MIB, Some(128));

    let a = fs.create_file("a", 0o644).unwrap();
    let b = fs.create_file("b", 0o644).unwrap();
    let entries = fs.ls("").unwrap();

    assert_eq!(entries.len(), 4);
    assert_eq!(entries[2], (a, "a".to_string()));
    assert_eq!(entries[3], (b, "b".to_string()));
    assert_eq!(fs.pool.in_use(), 0);
}

#[test]
fn link_increases_nlink_and_adds_entry(){
    let mut fs = setup("link_increases_nlink_and_adds_entry");

    let file_id = fs.create_file("data", 0o644).unwrap();
    fs.link("data", "new_data").unwrap();

    let mut root_inode = inode_table::read(ROOT_INODE, &mut fs.device, &fs.superblock, &fs.pool).unwrap();
    assert_eq!(lookup(&mut fs.device, &mut fs.superblock, &mut root_inode, &fs.pool, "data"), lookup(&mut fs.device, &mut fs.superblock, &mut root_inode, &fs.pool, "new_data"));
    let inode = inode_table::read(file_id, &mut fs.device, &fs.superblock, &fs.pool).unwrap();
    assert_eq!(inode.nlink, 2);
    assert_clean(&mut fs);
}

#[test]
fn link_with_unknown_name_return_error(){
    let mut fs = setup("link_with_unknown_name_return_error");

    assert_eq!(fs.link("data", "new_data"), Err(FsError::ENOENT));
    assert_eq!(fs.ls("").unwrap().len(), 2);
    assert_eq!(fs.pool.in_use(), 0);
}

#[test]
fn link_with_already_existing_name2_return_error(){
    let mut fs = setup("link_with_already_existing_name2_return_error");

    fs.create_file("data", 0o644).unwrap();
    fs.create_file("new_data", 0o644).unwrap();
    assert_eq!(fs.link("data", "new_data"), Err(FsError::EEXIST));

    assert_eq!(fs.stat_file("data").unwrap().nlink, 1);
    assert_clean(&mut fs);
}

#[test]
fn link_to_dir_return_error(){
    let mut fs = setup("link_to_dir_return_error");
    fs.mkdir("d", 0o755).unwrap();

    assert_eq!(fs.link(".", "new_data"), Err(FsError::EPERM));
    assert_eq!(fs.link("..", "new_data"), Err(FsError::EPERM));
    assert_eq!(fs.link("d", "new_d"), Err(FsError::EPERM));

    assert_eq!(fs.stat_file("/").unwrap().nlink, 3);
    assert_eq!(fs.stat_file("d").unwrap().nlink, 2);
    assert_eq!(fs.ls("").unwrap().len(), 3);
    assert_eq!(fs.pool.in_use(), 0);
}

#[test]
fn link_with_invalid_name_return_error(){
    let mut fs = setup("link_with_invalid_name_return_error");

    fs.create_file("data", 0o644).unwrap();
    assert_eq!(fs.link("data", "new/data"), Err(FsError::ENOENT));
    assert_eq!(fs.link("data", ""), Err(FsError::EINVAL));

    assert_eq!(fs.stat_file("data").unwrap().nlink, 1);
    assert_eq!(fs.pool.in_use(), 0);
}

#[test]
fn two_links_in_a_row_works(){
    let mut fs = setup("two_links_in_a_row_works");

    fs.create_file("data", 0o644).unwrap();
    fs.link("data", "a").unwrap();
    fs.link("data", "b").unwrap();

    assert_eq!(fs.stat_file("data").unwrap().nlink, 3);
    assert_clean(&mut fs);
}

#[test]
fn link_survives_removal_of_original_name(){
    let mut fs = setup("link_survives_removal_of_original_name");

    fs.create_file("data", 0o644).unwrap();
    let fd = fs.open_fd("data", R | W).unwrap();
    fs.write_fd(fd, b"hello").unwrap();
    fs.close_fd(fd).unwrap();
    fs.link("data", "other").unwrap();
    fs.unlink("data").unwrap();

    let fd = fs.open_fd("other", R).unwrap();
    let mut buf = [0u8; 5];
    assert_eq!(fs.read_fd(fd, &mut buf).unwrap(), 5);
    assert_eq!(&buf, b"hello");
    fs.close_fd(fd).unwrap();
    assert_clean(&mut fs);
}

#[test]
fn works_when_first_block_of_dir_full(){
    let mut fs = setup("works_when_first_block_of_dir_full");

    let entries_per_block = BLOCK_SIZE / ENTRY_SIZE;
    for n in 2..entries_per_block {
        fs.create_file(&format!("data{}",n), 0o644).unwrap();
    }
    fs.link("data3", "a").unwrap();

    let root_inode = inode_table::read(ROOT_INODE, &mut fs.device, &fs.superblock, &fs.pool).unwrap();
    assert_ne!(root_inode.direct[0], 0);
    assert_ne!(root_inode.direct[1], 0);
    assert_eq!(root_inode.size, (BLOCK_SIZE + ENTRY_SIZE) as u64);
    assert_clean(&mut fs);
}

#[test]
fn unlink_remove_name(){
    let mut fs = setup("unlink_remove_name");

    let id = fs.create_file("data", 0o644).unwrap();
    fs.link("data", "one_more_name").unwrap();
    let before = counters(&fs);

    assert_eq!(fs.stat_file("data").unwrap().nlink, 2);
    assert_eq!(fs.stat_file("one_more_name").unwrap().id, id);

    fs.unlink("data").unwrap();
    assert_eq!(fs.stat_file("data"), Err(FsError::ENOENT));
    assert_eq!(fs.stat_file("one_more_name").unwrap().id, id);
    assert_eq!(counters(&fs), before);

    let entries = fs.ls("").unwrap();
    assert_eq!(entries.len(), 3);
    assert_eq!(entries[2], (id, "one_more_name".to_string()));
    assert_clean(&mut fs);
}

#[test]
fn unlink_remove_file(){
    let mut fs = setup("unlink_remove_file");

    let id = fs.create_file("data", 0o644).unwrap();
    let (inodes_before, blocks_before) = counters(&fs);

    fs.unlink("data").unwrap();

    assert_eq!(fs.stat_file("data"), Err(FsError::ENOENT));
    let inode = inode_table::read(id, &mut fs.device, &fs.superblock, &fs.pool).unwrap();
    assert_eq!(inode.inode_type, Type::Free);
    assert_eq!(inode.nlink, 0);

    assert_eq!(counters(&fs), (inodes_before + 1, blocks_before));
    assert_eq!(fs.create_file("other", 0o644).unwrap(), id);
    assert_eq!(fs.pool.in_use(), 0);
}

#[test]
fn unlink_two_names_in_row(){
    let mut fs = setup("unlink_two_names_in_row");
    let before = counters(&fs);

    let id = fs.create_file("data", 0o644).unwrap();
    fs.link("data", "name2").unwrap();
    assert_eq!(fs.stat_file("name2").unwrap().id, id);

    fs.unlink("data").unwrap();
    fs.unlink("name2").unwrap();

    assert_eq!(fs.stat_file("data"), Err(FsError::ENOENT));
    assert_eq!(fs.stat_file("name2"), Err(FsError::ENOENT));
    assert_eq!(counters(&fs), before);
    assert_clean(&mut fs);
}

#[test]
fn unlink_with_unknown_name() {
    let mut fs = setup("unlink_with_unknown_name");

    assert_eq!(fs.unlink("data"), Err(FsError::ENOENT));
    assert_eq!(fs.pool.in_use(), 0);
}

#[test]
fn unlink_root_entries(){
    let mut fs = setup("unlink_root_entries");

    assert_eq!(fs.unlink("."), Err(FsError::EISDIR));
    assert_eq!(fs.unlink(".."), Err(FsError::EISDIR));

    assert_eq!(fs.stat_file(".").unwrap().nlink, 2);
    assert_eq!(fs.pool.in_use(), 0);
}

#[test]
fn open_return_correct_fd(){
    let mut fs = setup("open_return_correct_fd");

    fs.create_file("data", 0o644).unwrap();
    assert_eq!(fs.open_fd("data", R).unwrap(), 0);

    fs.create_file("new_data", 0o644).unwrap();
    assert_eq!(fs.open_fd("new_data", R).unwrap(), 1);
    assert_eq!(fs.pool.in_use(), 0);
}

#[test]
fn open_save_correct_opened_file(){
    let mut fs = setup("open_save_correct_opened_file");

    let id = fs.create_file("data", 0o644).unwrap();
    let fd = fs.open_fd("data", R).unwrap();

    assert_eq!(fs.opened_files[fd], Some(OpenedFile { inode_id: id, offset: 0, flags: R }));
    assert_eq!(fs.pool.in_use(), 0);
}

#[test]
fn open_unknown_name_return_error(){
    let mut fs = setup("open_unknown_name_return_error");

    assert_eq!(fs.open_fd("data", R), Err(FsError::ENOENT));
    assert_eq!(fs.pool.in_use(), 0);
}

#[test]
fn open_dir_name_return_eisdir(){
    let mut fs = setup("open_dir_name_return_eisdir");

    assert_eq!(fs.open_fd(".", R), Err(FsError::EISDIR));
    assert_eq!(fs.open_fd("..", R), Err(FsError::EISDIR));
    assert_eq!(fs.pool.in_use(), 0);
}

#[test]
fn open_more_than_allowed_files_return_error(){
    let mut fs = setup("open_more_than_allowed_files_return_error");

    for n in 0..MAX_OPEN_FILES{
        fs.create_file(&format!("data{}",n), 0o644).unwrap();
        fs.open_fd(&format!("data{}",n), R).unwrap();
    }
    fs.create_file("data64", 0o644).unwrap();

    assert_eq!(fs.open_fd("data64", R), Err(FsError::ENOMEM));
    assert_eq!(fs.pool.in_use(), 0);
}

#[test]
fn open_two_files_have_separate_fds_and_counters(){
    let mut fs = setup("open_two_files_have_separate_fds_and_counters");

    let id_a = fs.create_file("a", 0o644).unwrap();
    let id_b = fs.create_file("b", 0o644).unwrap();

    let fd_a = fs.open_fd("a", R).unwrap();
    let fd_b = fs.open_fd("b", R).unwrap();
    let fd_a2 = fs.open_fd("a", R).unwrap();

    assert_eq!((fd_a, fd_b, fd_a2), (0, 1, 2));

    assert_eq!(fs.opened_files[fd_a], Some(OpenedFile { inode_id: id_a, offset: 0, flags: R }));
    assert_eq!(fs.opened_files[fd_b], Some(OpenedFile { inode_id: id_b, offset: 0, flags: R }));
    assert_eq!(fs.opened_files[fd_a2], Some(OpenedFile { inode_id: id_a, offset: 0, flags: R }));

    assert_eq!(fs.opened_inodes.get(&id_a), Some(&2));
    assert_eq!(fs.opened_inodes.get(&id_b), Some(&1));
    assert_eq!(fs.opened_inodes.len(), 2);
    assert_eq!(fs.pool.in_use(), 0);
}

#[test]
fn open_checks_only_requested_bits(){
    let mut fs = setup("open_checks_only_requested_bits");

    fs.create_file("ro", 0o444).unwrap();
    fs.set_user(USER);

    let fd = fs.open_fd("ro", R).unwrap();
    assert_eq!(fs.open_fd("ro", W), Err(FsError::EACCES));
    assert_eq!(fs.open_fd("ro", R | W), Err(FsError::EACCES));
    fs.close_fd(fd).unwrap();
    assert_eq!(fs.pool.in_use(), 0);
}

#[test]
fn open_with_invalid_flags_and_failed_open_change_nothing(){
    let mut fs = setup("open_with_invalid_flags");

    fs.create_file("a", 0o000).unwrap();
    fs.set_user(USER);

    assert_eq!(fs.open_fd("a", 0), Err(FsError::EINVAL));
    assert_eq!(fs.open_fd("a", X), Err(FsError::EINVAL));
    assert_eq!(fs.open_fd("a", R), Err(FsError::EACCES));

    assert!(fs.opened_files.is_empty());
    assert!(fs.opened_inodes.is_empty());
}

#[test]
fn close_correctly_updates_tables(){
    let mut fs = setup("close_correctly_updates_tables");

    let id = fs.create_file("a", 0o644).unwrap();
    let fd = fs.open_fd("a", R).unwrap();

    fs.close_fd(fd).unwrap();
    assert_eq!(fs.opened_files[fd], None);
    assert_eq!(fs.opened_inodes.get(&id), None);
    assert_eq!(fs.pool.in_use(), 0);
}

#[test]
fn close_one_of_two_fds_keeps_counter(){
    let mut fs = setup("close_one_of_two_fds_keeps_counter");

    let id = fs.create_file("a", 0o644).unwrap();
    let fd1 = fs.open_fd("a", R).unwrap();
    let fd2 = fs.open_fd("a", R).unwrap();
    assert_eq!(fs.opened_inodes.get(&id), Some(&2));

    fs.close_fd(fd1).unwrap();
    assert_eq!(fs.opened_files[fd1], None);
    assert_eq!(fs.opened_files[fd2], Some(OpenedFile { inode_id: id, offset: 0, flags: R }));
    assert_eq!(fs.opened_inodes.get(&id), Some(&1));

    fs.close_fd(fd2).unwrap();
    assert_eq!(fs.opened_files[fd2], None);
    assert!(fs.opened_inodes.is_empty());
    assert_eq!(fs.pool.in_use(), 0);
}

#[test]
fn close_invalid_fd_returns_err_and_changes_nothing(){
    let mut fs = setup("close_invalid_fd_returns_err_and_changes_nothing");

    let id = fs.create_file("a", 0o644).unwrap();
    fs.open_fd("a", R).unwrap();
    fs.close_fd(0).unwrap();

    let files_before = fs.opened_files.clone();
    let inodes_before = fs.opened_inodes.clone();
    let counters_before = counters(&fs);

    assert_eq!(fs.close_fd(0), Err(FsError::EINVAL));
    assert_eq!(fs.close_fd(100), Err(FsError::EINVAL));

    assert_eq!(fs.opened_files, files_before);
    assert_eq!(fs.opened_inodes, inodes_before);
    assert_eq!(fs.opened_inodes.get(&id), None);
    assert_eq!(counters(&fs), counters_before);
    assert_eq!(fs.pool.in_use(), 0);
}

#[test]
fn double_close_returns_err(){
    let mut fs = setup("double_close_returns_err");

    fs.create_file("a", 0o644).unwrap();
    let fd = fs.open_fd("a", R).unwrap();

    assert_eq!(fs.close_fd(fd), Ok(()));
    assert_eq!(fs.close_fd(fd), Err(FsError::EINVAL));

    assert_eq!(fs.opened_files[fd], None);
    assert!(fs.opened_inodes.is_empty());
    assert_eq!(fs.pool.in_use(), 0);
}

#[test]
fn close_frees_slot_for_reuse(){
    let mut fs = setup("close_frees_slot_for_reuse");

    let id_a = fs.create_file("a", 0o644).unwrap();
    let id_b = fs.create_file("b", 0o644).unwrap();
    let id_c = fs.create_file("c", 0o644).unwrap();

    assert_eq!(fs.open_fd("a", R).unwrap(), 0);
    assert_eq!(fs.open_fd("b", R).unwrap(), 1);
    assert_eq!(fs.open_fd("c", R).unwrap(), 2);

    fs.close_fd(1).unwrap();
    assert_eq!(fs.opened_files.len(), 3);
    assert_eq!(fs.opened_files[0], Some(OpenedFile { inode_id: id_a, offset: 0, flags: R }));
    assert_eq!(fs.opened_files[1], None);
    assert_eq!(fs.opened_files[2], Some(OpenedFile { inode_id: id_c, offset: 0, flags: R }));
    assert_eq!(fs.opened_inodes.get(&id_b), None);

    assert_eq!(fs.open_fd("c", R).unwrap(), 1);
    assert_eq!(fs.opened_files[1], Some(OpenedFile { inode_id: id_c, offset: 0, flags: R }));
    assert_eq!(fs.opened_inodes.get(&id_c), Some(&2));
    assert_eq!(fs.opened_files.len(), 3);
    assert_eq!(fs.pool.in_use(), 0);
}

#[test]
fn unlink_of_opened_file_frees_it_only_on_close(){
    let mut fs = setup("unlink_of_opened_file_frees_it_only_on_close");

    let id = fs.create_file("a", 0o644).unwrap();
    let (inodes_before, blocks_before) = counters(&fs);

    let fd = fs.open_fd("a", R).unwrap();
    fs.unlink("a").unwrap();

    assert_eq!(fs.stat_file("a"), Err(FsError::ENOENT));
    let mut inode = inode_table::read(id, &mut fs.device, &fs.superblock, &fs.pool).unwrap();
    assert_eq!(inode.nlink, 0);
    assert_eq!(inode.inode_type, Type::File);
    assert_eq!(fs.superblock.free_inodes, inodes_before);
    assert_eq!(fs.opened_inodes.get(&id), Some(&1));

    fs.close_fd(fd).unwrap();

    inode = inode_table::read(id, &mut fs.device, &fs.superblock, &fs.pool).unwrap();
    assert_eq!(inode.inode_type, Type::Free);
    assert_eq!(fs.opened_files[fd], None);
    assert_eq!(fs.opened_inodes.get(&id), None);
    assert_eq!(counters(&fs), (inodes_before + 1, blocks_before));
    assert_clean(&mut fs);
}

#[test]
fn opened_file_with_two_names_is_freed_only_after_close(){
    let mut fs = setup("opened_file_with_two_names_is_freed_only_after_close");

    let id = fs.create_file("a", 0o644).unwrap();
    fs.link("a", "b").unwrap();
    let (inodes_before, blocks_before) = counters(&fs);

    let fd = fs.open_fd("a", R).unwrap();

    fs.unlink("a").unwrap();
    assert_eq!(fs.stat_file("b").unwrap().nlink, 1);
    assert_eq!(fs.superblock.free_inodes, inodes_before);

    fs.unlink("b").unwrap();
    assert_eq!(fs.stat_file("b"), Err(FsError::ENOENT));
    let inode = inode_table::read(id, &mut fs.device, &fs.superblock, &fs.pool).unwrap();
    assert_eq!(inode.nlink, 0);
    assert_eq!(fs.superblock.free_inodes, inodes_before);

    fs.close_fd(fd).unwrap();

    assert!(fs.opened_inodes.is_empty());
    assert_eq!(counters(&fs), (inodes_before + 1, blocks_before));
    assert_eq!(fs.ls("").unwrap().len(), 2);
    assert_clean(&mut fs);
}

#[test]
fn seek_sets_offset_only_for_given_fd(){
    let mut fs = setup("seek_sets_offset_only_for_given_fd");

    let id_a = fs.create_file("a", 0o644).unwrap();
    let id_b = fs.create_file("b", 0o644).unwrap();
    let fd_a = fs.open_fd("a", R).unwrap();
    let fd_b = fs.open_fd("b", R).unwrap();

    fs.seek_fd(fd_a, 100).unwrap();

    assert_eq!(fs.opened_files[fd_a], Some(OpenedFile { inode_id: id_a, offset: 100, flags: R }));
    assert_eq!(fs.opened_files[fd_b], Some(OpenedFile { inode_id: id_b, offset: 0, flags: R }));
    assert_eq!(fs.pool.in_use(), 0);
}

#[test]
fn seek_invalid_fd_returns_err_and_changes_nothing(){
    let mut fs = setup("seek_invalid_fd_returns_err_and_changes_nothing");

    assert_eq!(fs.seek_fd(0, 10), Err(FsError::EINVAL));

    fs.create_file("a", 0o644).unwrap();
    fs.create_file("b", 0o644).unwrap();
    fs.open_fd("a", R).unwrap();
    fs.open_fd("b", R).unwrap();
    fs.close_fd(0).unwrap();

    let files_before = fs.opened_files.clone();
    let inodes_before = fs.opened_inodes.clone();

    assert_eq!(fs.seek_fd(0, 10), Err(FsError::EINVAL));
    assert_eq!(fs.seek_fd(100, 10), Err(FsError::EINVAL));

    assert_eq!(fs.opened_files, files_before);
    assert_eq!(fs.opened_inodes, inodes_before);
    assert_eq!(fs.pool.in_use(), 0);
}

#[test]
fn seek_two_fds_of_same_file_have_independent_offsets(){
    let mut fs = setup("seek_two_fds_of_same_file_have_independent_offsets");

    let id = fs.create_file("a", 0o644).unwrap();
    let fd1 = fs.open_fd("a", R).unwrap();
    let fd2 = fs.open_fd("a", R).unwrap();

    fs.seek_fd(fd1, 5).unwrap();
    fs.seek_fd(fd2, 50).unwrap();

    assert_eq!(fs.opened_files[fd1], Some(OpenedFile { inode_id: id, offset: 5, flags: R }));
    assert_eq!(fs.opened_files[fd2], Some(OpenedFile { inode_id: id, offset: 50, flags: R }));
    assert_eq!(fs.opened_inodes.get(&id), Some(&2));
    assert_eq!(fs.pool.in_use(), 0);
}

#[test]
fn seek_twice_overwrites_offset(){
    let mut fs = setup("seek_twice_overwrites_offset");

    let id = fs.create_file("a", 0o644).unwrap();
    let fd = fs.open_fd("a", R).unwrap();

    fs.seek_fd(fd, 1000).unwrap();
    fs.seek_fd(fd, 7).unwrap();
    assert_eq!(fs.opened_files[fd], Some(OpenedFile { inode_id: id, offset: 7, flags: R }));

    fs.seek_fd(fd, 0).unwrap();
    assert_eq!(fs.opened_files[fd], Some(OpenedFile { inode_id: id, offset: 0, flags: R }));
    assert_eq!(fs.pool.in_use(), 0);
}

#[test]
fn seek_does_not_touch_disk_state(){
    let mut fs = setup("seek_does_not_touch_disk_state");

    let id = fs.create_file("a", 0o644).unwrap();
    let fd = fs.open_fd("a", R).unwrap();

    let inode_before = inode_table::read(id, &mut fs.device, &fs.superblock, &fs.pool).unwrap();
    let counters_before = counters(&fs);
    let opened_before = fs.opened_inodes.clone();

    fs.seek_fd(fd, 12345).unwrap();

    let inode_after = inode_table::read(id, &mut fs.device, &fs.superblock, &fs.pool).unwrap();
    assert_eq!(inode_after, inode_before);
    assert_eq!(counters(&fs), counters_before);
    assert_eq!(fs.opened_inodes, opened_before);
    assert_eq!(fs.pool.in_use(), 0);
}

#[test]
fn reopened_slot_starts_with_zero_offset(){
    let mut fs = setup("reopened_slot_starts_with_zero_offset");

    let id = fs.create_file("a", 0o644).unwrap();
    let fd = fs.open_fd("a", R).unwrap();
    fs.seek_fd(fd, 500).unwrap();
    fs.close_fd(fd).unwrap();

    let fd2 = fs.open_fd("a", R).unwrap();
    assert_eq!(fd2, fd);
    assert_eq!(fs.opened_files[fd2], Some(OpenedFile { inode_id: id, offset: 0, flags: R }));
    assert_eq!(fs.pool.in_use(), 0);
}

#[test]
fn seek_works_on_unlinked_opened_file(){
    let mut fs = setup("seek_works_on_unlinked_opened_file");

    let id = fs.create_file("a", 0o644).unwrap();
    let fd = fs.open_fd("a", R).unwrap();
    fs.unlink("a").unwrap();

    assert_eq!(fs.seek_fd(fd, 42), Ok(()));
    assert_eq!(fs.opened_files[fd], Some(OpenedFile { inode_id: id, offset: 42, flags: R }));

    fs.close_fd(fd).unwrap();
    assert_eq!(fs.seek_fd(fd, 1), Err(FsError::EINVAL));
    assert_eq!(fs.pool.in_use(), 0);
}

#[test]
fn write_file_returns_written_and_moves_offset(){
    let mut fs = setup("write_file_returns_written_and_moves_offset");

    let id = fs.create_file("a", 0o644).unwrap();
    let fd = fs.open_fd("a", R | W).unwrap();
    let text = "Hello, my name is Nastya".as_bytes();
    let written = fs.write_fd(fd, text).unwrap();

    assert_eq!(written, text.len() as u64);
    assert_eq!(fs.opened_files[fd], Some(OpenedFile { inode_id: id, offset: written, flags: R | W }));
    assert_eq!(fs.pool.in_use(), 0);
}

#[test]
fn two_writes_in_row_append_offset(){
    let mut fs = setup("two_writes_in_row_append_offset");

    let id = fs.create_file("a", 0o644).unwrap();
    let fd = fs.open_fd("a", R | W).unwrap();
    let text = "Hello".as_bytes();
    let text2 = "World".as_bytes();

    fs.write_fd(fd, text).unwrap();
    assert_eq!(fs.opened_files[fd], Some(OpenedFile { inode_id: id, offset: text.len() as u64, flags: R | W }));

    fs.write_fd(fd, text2).unwrap();
    assert_eq!(fs.opened_files[fd], Some(OpenedFile { inode_id: id, offset: (text.len() + text2.len()) as u64, flags: R | W }));
    assert_eq!(fs.pool.in_use(), 0);
}

#[test]
fn write_empty_buff_changes_nothing(){
    let mut fs = setup("write_empty_buff_changes_nothing");

    assert_eq!(fs.write_fd(0, b""), Err(FsError::EINVAL));

    fs.create_file("a", 0o644).unwrap();
    fs.create_file("b", 0o644).unwrap();
    fs.open_fd("a", R | W).unwrap();
    fs.open_fd("b", R | W).unwrap();
    fs.close_fd(0).unwrap();

    let files_before = fs.opened_files.clone();
    let blocks_before = fs.superblock.free_blocks;

    assert_eq!(fs.write_fd(0, b"x"), Err(FsError::EINVAL));
    assert_eq!(fs.write_fd(100, b"x"), Err(FsError::EINVAL));

    assert_eq!(fs.opened_files, files_before);
    assert_eq!(fs.superblock.free_blocks, blocks_before);
    assert_eq!(fs.pool.in_use(), 0);
}

#[test]
fn write_invalid_fd_returns_err_and_changes_nothing(){
    let mut fs = setup("write_invalid_fd_returns_err_and_changes_nothing");

    let id = fs.create_file("a", 0o644).unwrap();
    let fd = fs.open_fd("a", R | W).unwrap();
    fs.write_fd(fd, b"").unwrap();

    assert_eq!(fs.opened_files[fd], Some(OpenedFile { inode_id: id, offset: 0, flags: R | W }));
}

#[test]
fn write_to_full_disk_is_partial_then_enospc(){
    let mut fs = setup_with("write_to_full_disk_is_partial_then_enospc", 2 * MIB, Some(32));

    let id = fs.create_file("a", 0o644).unwrap();
    let fd = fs.open_fd("a", R | W).unwrap();
    fs.write_fd(fd, b"old").unwrap();

    let huge = vec![0u8; 500 * BLOCK_SIZE];
    let written = fs.write_fd(fd, &huge).unwrap();

    assert!(written > 0 && written < huge.len() as u64);
    assert_eq!(fs.opened_files[fd], Some(OpenedFile { inode_id: id, offset: 3 + written, flags: R | W }));
    assert_eq!(fs.stat_file("a").unwrap().size, 3 + written);
    assert_eq!(fs.superblock.free_blocks, 0);

    let offset_before = fs.opened_files[fd];
    assert_eq!(fs.write_fd(fd, b"x"), Err(FsError::ENOSPC));
    assert_eq!(fs.opened_files[fd], offset_before);
    assert_eq!(fs.stat_file("a").unwrap().size, 3 + written);
    assert_eq!(fs.pool.in_use(), 0);
}

#[test]
fn write_through_two_fds_has_independent_offsets_shared_size(){
    let mut fs = setup("write_through_two_fds_has_independent_offsets_shared_size");

    let id = fs.create_file("a", 0o644).unwrap();
    let fd1 = fs.open_fd("a", R | W).unwrap();
    let fd2 = fs.open_fd("a", R | W).unwrap();

    fs.write_fd(fd1, b"12345").unwrap();

    assert_eq!(fs.opened_files[fd1], Some(OpenedFile { inode_id: id, offset: 5, flags: R | W }));
    assert_eq!(fs.opened_files[fd2], Some(OpenedFile { inode_id: id, offset: 0, flags: R | W }));
    assert_eq!(fs.stat_file("a").unwrap().size, 5);
    assert_eq!(fs.pool.in_use(), 0);
}

#[test]
fn write_to_unlinked_file_is_freed_on_close(){
    let mut fs = setup("write_to_unlinked_file_is_freed_on_close");
    let (inodes_before, blocks_before) = counters(&fs);

    fs.create_file("a", 0o644).unwrap();
    let fd = fs.open_fd("a", R | W).unwrap();
    fs.unlink("a").unwrap();
    fs.write_fd(fd, &vec![1u8; 3 * BLOCK_SIZE]).unwrap();
    assert_eq!(fs.superblock.free_blocks, blocks_before - 3);

    fs.close_fd(fd).unwrap();
    assert_eq!(counters(&fs), (inodes_before, blocks_before));
    assert_clean(&mut fs);
}

#[test]
fn read_returns_written_data() {
    let mut fs = setup("read_returns_written_data");

    fs.create_file("a", 0o644).unwrap();
    let fd = fs.open_fd("a", R | W).unwrap();
    fs.write_fd(fd, b"Hello").unwrap();

    fs.seek_fd(fd, 0).unwrap();
    let mut buf = [0u8; 5];
    let n = fs.read_fd(fd, &mut buf).unwrap();

    assert_eq!(n, 5);
    assert_eq!(&buf, b"Hello");
    assert_eq!(fs.pool.in_use(), 0);
}

#[test]
fn read_at_eof_returns_zero() {
    let mut fs = setup("read_at_eof_returns_zero");

    fs.create_file("a", 0o644).unwrap();
    let fd = fs.open_fd("a", R).unwrap();
    let mut buf = [0u8; 10];

    assert_eq!(fs.read_fd(fd, &mut buf).unwrap(), 0);
    assert_eq!(fs.pool.in_use(), 0);
}

#[test]
fn read_only_descriptor_cannot_write_and_write_only_cannot_read(){
    let mut fs = setup("read_only_descriptor_cannot_write");

    fs.create_file("a", 0o644).unwrap();
    let ro = fs.open_fd("a", R).unwrap();
    let wo = fs.open_fd("a", W).unwrap();
    let before = counters(&fs);

    assert_eq!(fs.write_fd(ro, b"x"), Err(FsError::EACCES));
    let mut buf = [0u8; 1];
    assert_eq!(fs.read_fd(wo, &mut buf), Err(FsError::EACCES));

    assert_eq!(fs.stat_file("a").unwrap().size, 0);
    assert_eq!(counters(&fs), before);
    assert_eq!(fs.opened_files[ro].unwrap().offset, 0);
    assert_eq!(fs.opened_files[wo].unwrap().offset, 0);
    assert_eq!(fs.pool.in_use(), 0);
}

#[test]
fn permissions_are_fixed_at_open_time(){
    let mut fs = setup("permissions_are_fixed_at_open_time");

    fs.create_file("a", 0o600).unwrap();
    let fd = fs.open_fd("a", R | W).unwrap();
    fs.write_fd(fd, b"hi").unwrap();
    fs.seek_fd(fd, 0).unwrap();

    fs.set_user(USER); 
    let mut buf = [0u8; 2];
    assert_eq!(fs.read_fd(fd, &mut buf), Ok(2));
    assert_eq!(&buf, b"hi");
    assert_eq!(fs.open_fd("a", R), Err(FsError::EACCES));
}

#[test]
fn big_write_does_not_overflow_journal(){
  
    let mut fs = setup("big_write_does_not_overflow_journal");

    fs.create_file("a", 0o644).unwrap();
    let fd = fs.open_fd("a", R | W).unwrap();
    let data = vec![5u8; 100 * BLOCK_SIZE];

    assert_eq!(fs.write_fd(fd, &data).unwrap(), data.len() as u64);
    fs.close_fd(fd).unwrap();
    assert_clean(&mut fs);
}

#[test]
fn truncate_grow_empty_file_creates_no_blocks(){
    let mut fs = setup("truncate_grow_empty_file_creates_no_blocks");

    fs.create_file("a", 0o644).unwrap();
    let blocks_before = fs.superblock.free_blocks;

    fs.truncate("a", 3 * BLOCK_SIZE as u64 + 100).unwrap();

    let inode = fs.stat_file("a").unwrap();
    assert_eq!(inode.size, 3 * BLOCK_SIZE as u64 + 100);
    assert_eq!(inode.direct, [0u32; 12]);
    assert_eq!(fs.superblock.free_blocks, blocks_before);
    assert_clean(&mut fs);
}

#[test]
fn truncate_grow_reads_zeros(){
    let mut fs = setup("truncate_grow_reads_zeros");

    fs.create_file("a", 0o644).unwrap();
    let fd = fs.open_fd("a", R | W).unwrap();
    fs.truncate("a", 2 * BLOCK_SIZE as u64).unwrap();

    let mut buf = [0xFFu8; 2 * BLOCK_SIZE];
    let n = fs.read_fd(fd, &mut buf).unwrap();

    assert_eq!(n, 2 * BLOCK_SIZE as u64);
    assert!(buf.iter().all(|&b| b == 0));
    assert_eq!(fs.pool.in_use(), 0);
}

#[test]
fn truncate_grow_keeps_old_data_and_zero_fills(){
    let mut fs = setup("truncate_grow_keeps_old_data_and_zero_fills");

    fs.create_file("a", 0o644).unwrap();
    let fd = fs.open_fd("a", R | W).unwrap();
    fs.write_fd(fd, "Hello".as_bytes()).unwrap();
    let blocks_after_write = fs.superblock.free_blocks;

    fs.truncate("a", 3 * BLOCK_SIZE as u64).unwrap();
    assert_eq!(fs.superblock.free_blocks, blocks_after_write);

    fs.seek_fd(fd, 0).unwrap();
    let mut buf = [0xFFu8; 3 * BLOCK_SIZE];
    let n = fs.read_fd(fd, &mut buf).unwrap();

    assert_eq!(n, 3 * BLOCK_SIZE as u64);
    assert_eq!(&buf[..5], b"Hello");
    assert!(buf[5..].iter().all(|&b| b == 0));
    assert_eq!(fs.pool.in_use(), 0);
}

#[test]
fn truncate_shrink_frees_blocks_and_keeps_head(){
    let mut fs = setup("truncate_shrink_frees_blocks_and_keeps_head");

    fs.create_file("a", 0o644).unwrap();
    let fd = fs.open_fd("a", R | W).unwrap();
    let blocks_before = fs.superblock.free_blocks;

    let data = [0xAAu8; 3 * BLOCK_SIZE];
    fs.write_fd(fd, &data).unwrap();
    assert_eq!(fs.superblock.free_blocks, blocks_before - 3);

    let new_size = BLOCK_SIZE + 10;
    fs.truncate("a", new_size as u64).unwrap();

    assert_eq!(fs.stat_file("a").unwrap().size, new_size as u64);
    assert_eq!(fs.superblock.free_blocks, blocks_before - 2);

    fs.seek_fd(fd, 0).unwrap();
    let mut buf = [0u8; 3 * BLOCK_SIZE];
    let n = fs.read_fd(fd, &mut buf).unwrap();

    assert_eq!(n, new_size as u64);
    assert_eq!(&buf[..new_size], &data[..new_size]);
    assert_eq!(fs.pool.in_use(), 0);
}

#[test]
fn truncate_to_zero_frees_all_blocks(){
    let mut fs = setup("truncate_to_zero_frees_all_blocks");

    fs.create_file("a", 0o644).unwrap();
    let fd = fs.open_fd("a", R | W).unwrap();
    let blocks_before = fs.superblock.free_blocks;

    fs.write_fd(fd, &vec![7u8; 3 * BLOCK_SIZE]).unwrap();
    fs.truncate("a", 0).unwrap();

    let inode = fs.stat_file("a").unwrap();
    assert_eq!(inode.size, 0);
    assert_eq!(inode.direct, [0u32; 12]);
    assert_eq!(inode.nlink, 1);
    assert_eq!(fs.superblock.free_blocks, blocks_before);
    assert_eq!(fs.pool.in_use(), 0);
}

#[test]
fn truncate_shrink_frees_indirect_block_too(){
    let mut fs = setup("truncate_shrink_frees_indirect_block_too");

    fs.create_file("a", 0o644).unwrap();
    let fd = fs.open_fd("a", R | W).unwrap();
    let blocks_before = fs.superblock.free_blocks;

    fs.write_fd(fd, &[1u8; 20 * BLOCK_SIZE]).unwrap();
    assert_eq!(fs.superblock.free_blocks, blocks_before - 21);

    fs.truncate("a", 5 * BLOCK_SIZE as u64).unwrap();
    assert_eq!(fs.superblock.free_blocks, blocks_before - 5);
    assert_eq!(fs.stat_file("a").unwrap().single_indirect, 0);

    fs.truncate("a", 0).unwrap();
    assert_eq!(fs.superblock.free_blocks, blocks_before);
    assert_eq!(fs.pool.in_use(), 0);
}

#[test]
fn truncate_to_same_size_changes_nothing(){
    let mut fs = setup("truncate_to_same_size_changes_nothing");

    fs.create_file("a", 0o644).unwrap();
    let fd = fs.open_fd("a", R | W).unwrap();
    fs.write_fd(fd, b"Hello").unwrap();

    let inode_before = fs.stat_file("a").unwrap();
    let blocks_before = fs.superblock.free_blocks;

    fs.truncate("a", 5).unwrap();

    assert_eq!(fs.stat_file("a").unwrap(), inode_before);
    assert_eq!(fs.superblock.free_blocks, blocks_before);
    assert_eq!(fs.pool.in_use(), 0);
}

#[test]
fn truncate_returns_errors_and_changes_nothing(){
    let mut fs = setup("truncate_returns_errors_and_changes_nothing");

    fs.create_file("a", 0o644).unwrap();
    let fd = fs.open_fd("a", R | W).unwrap();
    fs.write_fd(fd, b"Hello").unwrap();

    let inode_before = fs.stat_file("a").unwrap();
    let root_before = fs.stat_file(".").unwrap();
    let blocks_before = fs.superblock.free_blocks;

    assert_eq!(fs.truncate("nope", 10), Err(FsError::ENOENT));
    assert_eq!(fs.truncate(".", 0), Err(FsError::EISDIR));
    assert_eq!(fs.truncate("..", 0), Err(FsError::EISDIR));
    assert_eq!(fs.truncate("a", u64::MAX), Err(FsError::EFBIG));

    assert_eq!(fs.stat_file("a").unwrap(), inode_before);
    assert_eq!(fs.stat_file(".").unwrap(), root_before);
    assert_eq!(fs.superblock.free_blocks, blocks_before);
    assert_eq!(fs.pool.in_use(), 0);
}

#[test]
fn truncate_with_two_names_changes_both(){
    let mut fs = setup("truncate_with_two_names_changes_both");

    fs.create_file("a", 0o644).unwrap();
    fs.link("a", "b").unwrap();

    fs.truncate("b", 777).unwrap();

    assert_eq!(fs.stat_file("a").unwrap().size, 777);
    assert_eq!(fs.stat_file("b").unwrap().size, 777);
    assert_eq!(fs.pool.in_use(), 0);
}

#[test]
fn unlink_and_close_after_truncate_free_everything(){
    let mut fs = setup("unlink_and_close_after_truncate_free_everything");
    let before = counters(&fs);

    fs.create_file("a", 0o644).unwrap();
    let fd = fs.open_fd("a", R | W).unwrap();
    fs.write_fd(fd, &[3u8; 4 * BLOCK_SIZE]).unwrap();
    fs.truncate("a", 2 * BLOCK_SIZE as u64).unwrap();
    fs.truncate("a", 6 * BLOCK_SIZE as u64).unwrap();

    fs.unlink("a").unwrap();
    fs.close_fd(fd).unwrap();

    assert_eq!(counters(&fs), before);
    assert_clean(&mut fs);
}

#[test]
fn big_file_with_double_indirect_is_freed_by_truncate_and_unlink(){
    let mut fs = setup_with("big_file_double_indirect", 16 * MIB, None);
    let before = counters(&fs);

    fs.create_file("big", 0o644).unwrap();
    let fd = fs.open_fd("big", R | W).unwrap();
    let blocks = 12 + 1024 + 5;
    assert_eq!(fs.write_fd(fd, &vec![1u8; blocks * BLOCK_SIZE]).unwrap(), (blocks * BLOCK_SIZE) as u64);
    assert_ne!(fs.stat_file("big").unwrap().double_indirect, 0);
    assert_clean(&mut fs);

    fs.truncate("big", 0).unwrap();
    assert_eq!(fs.stat_file("big").unwrap().double_indirect, 0);
    assert_eq!(counters(&fs), (before.0 - 1, before.1));

    fs.close_fd(fd).unwrap();
    fs.unlink("big").unwrap();
    assert_eq!(counters(&fs).1, before.1);
    assert_clean(&mut fs);
}

#[test]
fn symlink_created_correctly(){
    let mut fs = setup("symlink_created_correctly");

    mk_node_tree(&mut fs.device, &fs.pool, &mut fs.superblock);

    fs.create_file("/a/file", 0o644).unwrap();
    fs.symlink("/a/file", "/a/b/symlink").unwrap();

    let mut inode = fs.stat_file("/a/b/symlink").unwrap();
    assert_eq!(inode.inode_type, Type::Symlink);
    assert_ne!(inode.direct[0], 0);
    let mut buff = [0u8; "/a/file".len()];
    read_file(&mut fs.device, &fs.pool, &mut fs.superblock, &mut inode, 0, &mut buff[..]).unwrap();
    assert_eq!(&buff, b"/a/file");
    assert_eq!(fs.pool.in_use(), 0)
}

#[test]
fn symlink_target_length_limits(){
    let mut fs = setup("symlink_target_length_limits");
    let before = counters(&fs);

    assert_eq!(fs.symlink("", "empty"), Err(FsError::EINVAL));
    assert_eq!(fs.symlink(&"a".repeat(BLOCK_SIZE + 1), "long"), Err(FsError::ENAMETOOLONG));

    assert_eq!(counters(&fs), before);
    assert_eq!(fs.ls(".").unwrap().len(), 2);

    fs.symlink(&"a".repeat(BLOCK_SIZE), "max").unwrap();
    assert_eq!(fs.stat_file("max").unwrap().size, BLOCK_SIZE as u64);
    assert_clean(&mut fs);
}

#[test]
fn symlink_with_existing_name_returns_eexist_and_changes_nothing(){
    let mut fs = setup("symlink_with_existing_name_returns_eexist");

    fs.create_file("file", 0o644).unwrap();
    fs.symlink("target", "link").unwrap();
    let before = counters(&fs);

    assert_eq!(fs.symlink("other", "file"), Err(FsError::EEXIST));
    assert_eq!(fs.symlink("other", "link"), Err(FsError::EEXIST));

    assert_eq!(counters(&fs), before);
    assert_eq!(fs.stat_file("link").unwrap().size, "target".len() as u64);
    assert_clean(&mut fs);
}

#[test]
fn symlink_with_invalid_path_changes_nothing(){
    let mut fs = setup("symlink_with_invalid_path_changes_nothing");
    let before = counters(&fs);

    assert_eq!(fs.symlink("target", "link/"), Err(FsError::EINVAL));
    assert_eq!(fs.symlink("target", ""), Err(FsError::EINVAL));
    assert_eq!(fs.symlink("target", "nope/link"), Err(FsError::ENOENT));

    assert_eq!(counters(&fs), before);
    assert_eq!(fs.ls(".").unwrap().len(), 2);
    assert_eq!(fs.pool.in_use(), 0);
}

#[test]
fn unlink_symlink_frees_inode_and_block(){
    let mut fs = setup("unlink_symlink_frees_inode_and_block");
    let before = counters(&fs);

    let id = fs.symlink("target", "link").unwrap();
    fs.unlink("link").unwrap();

    assert_eq!(fs.stat_file("link"), Err(FsError::ENOENT));
    let inode = inode_table::read(id, &mut fs.device, &fs.superblock, &fs.pool).unwrap();
    assert_eq!(inode.inode_type, Type::Free);
    assert_eq!(counters(&fs), before);
    assert_eq!(fs.ls(".").unwrap().len(), 2);
    assert_clean(&mut fs);
}

#[test]
fn symlink_loop_returns_eloop_and_dangling_symlink_is_created(){
    let mut fs = setup("symlink_loop_returns_eloop");

    fs.symlink("b", "a").unwrap();
    fs.symlink("a", "b").unwrap();
    fs.symlink("/nowhere", "dangling").unwrap();

    assert_eq!(fs.open_fd("a", R), Err(FsError::ELOOP));
    assert_eq!(fs.open_fd("dangling", R), Err(FsError::ENOENT));
    assert_eq!(fs.pool.in_use(), 0);
}

#[test]
fn ls_after_mkdir_returns_dot_and_dotdot() {
    let mut fs = setup("ls_after_mkdir_returns_dot_and_dotdot");

    let created = fs.mkdir("dir", 0o755).unwrap();
    let list = fs.ls("dir").unwrap();
    assert_eq!(list.len(), 2);
    assert_eq!(list[0], (created, ".".to_string()));
    assert_eq!(list[1], (ROOT_INODE, "..".to_string()));
    assert_eq!(fs.pool.in_use(), 0);
}

#[test]
fn nested_paths_works() {
    let mut fs = setup("nested_paths_works");

    fs.mkdir("dir", 0o755).unwrap();
    let id2 = fs.mkdir("/dir/a", 0o755).unwrap();
    assert_eq!(fs.mkdir("dir/a/", 0o755), Err(FsError::EEXIST));

    let list = fs.ls("dir").unwrap();
    assert_eq!(list.len(), 3);
    assert_eq!(list[2], (id2, "a".to_string()));
}

#[test]
fn creating_existing_dir_returns_err() {
    let mut fs = setup("creating_existing_dir_returns_err");

    fs.mkdir("dir", 0o755).unwrap();
    fs.mkdir("/dir/a", 0o755).unwrap();
    let nlink_before = fs.stat_file("dir").unwrap().nlink;

    assert_eq!(fs.mkdir("dir/a/", 0o755), Err(FsError::EEXIST));
    assert_eq!(fs.mkdir("/", 0o755), Err(FsError::EEXIST));
    assert_eq!(fs.mkdir(".", 0o755), Err(FsError::EEXIST));
    assert_eq!(fs.mkdir("..", 0o755), Err(FsError::EEXIST));

    assert_eq!(fs.stat_file("dir").unwrap().nlink, nlink_before);
    assert_eq!(fs.ls("dir").unwrap().len(), 3);
}

#[test]
fn mkdir_returns_correct_errors(){
    let mut fs = setup("mkdir_returns_correct_errors");

    fs.mkdir("dir", 0o755).unwrap();
    fs.mkdir("dir/a", 0o755).unwrap();
    fs.mkdir("dir/a/b", 0o755).unwrap();
    fs.create_file("file", 0o644).unwrap();

    assert_eq!(fs.mkdir("/dir/c/b/k", 0o755), Err(FsError::ENOENT));
    assert_eq!(fs.mkdir("file/a/b", 0o755), Err(FsError::ENOTDIR));
    assert_eq!(fs.mkdir("", 0o755), Err(FsError::EINVAL));
}

#[test]
fn rollback_works(){
    let mut fs = setup("rollback_works");

    fs.mkdir("dir", 0o755).unwrap();
    let before = counters(&fs);
    let nlink_before = fs.stat_file("dir").unwrap().nlink;

    assert_eq!(fs.mkdir(&format!("/dir/{}", "a".repeat(60)), 0o755), Err(FsError::ENAMETOOLONG));
    assert_eq!(counters(&fs), before);
    assert_eq!(fs.stat_file("dir").unwrap().nlink, nlink_before);
    assert_clean(&mut fs);
}

#[test]
fn rmdir_removes_dir_and_restores_state(){
    let mut fs = setup("rmdir_removes_dir_and_restores_state");

    let before = counters(&fs);
    let nlink_before = fs.stat_file("/").unwrap().nlink;

    let id = fs.mkdir("dir", 0o755).unwrap();
    fs.rmdir("dir").unwrap();

    assert_eq!(fs.stat_file("dir"), Err(FsError::ENOENT));
    let inode = inode_table::read(id, &mut fs.device, &fs.superblock, &fs.pool).unwrap();
    assert_eq!(inode.inode_type, Type::Free);
    assert_eq!(counters(&fs), before);
    assert_eq!(fs.stat_file("/").unwrap().nlink, nlink_before);
    assert_eq!(fs.ls(".").unwrap().len(), 2);
    assert_clean(&mut fs);
}

#[test]
fn rmdir_allows_recreating_same_name(){
    let mut fs = setup("rmdir_allows_recreating_same_name");

    fs.mkdir("dir", 0o755).unwrap();
    fs.rmdir("dir").unwrap();
    let id = fs.mkdir("dir", 0o755).unwrap();

    assert_eq!(fs.ls("dir").unwrap().len(), 2);
    assert_eq!(fs.stat_file("dir").unwrap().inode_type, Type::Dir);
    assert_eq!(fs.ls(".").unwrap().last().unwrap(), &(id, "dir".to_string()));
    assert_eq!(fs.pool.in_use(), 0);
}

#[test]
fn rmdir_non_empty_returns_enotempty_and_changes_nothing(){
    let mut fs = setup("rmdir_non_empty_returns_enotempty_and_changes_nothing");

    fs.mkdir("dir", 0o755).unwrap();
    fs.mkdir("dir/sub", 0o755).unwrap();
    fs.create_file("dir/file", 0o644).unwrap();
    fs.symlink("target", "dir/link").unwrap();

    let (inodes_before, blocks_before) = counters(&fs);
    let nlink_before = fs.stat_file("/").unwrap().nlink;

    assert_eq!(fs.rmdir("dir"), Err(FsError::ENOTEMPTY));
    assert_eq!(fs.rmdir("dir/sub"), Ok(()));
    assert_eq!(fs.rmdir("dir"), Err(FsError::ENOTEMPTY));

    assert_eq!(counters(&fs), (inodes_before + 1, blocks_before + 1));
    assert_eq!(fs.stat_file("/").unwrap().nlink, nlink_before);
    assert_eq!(fs.ls("dir").unwrap().len(), 4);
    assert_clean(&mut fs);
}

#[test]
fn rmdir_on_file_and_symlink_returns_enotdir(){
    let mut fs = setup("rmdir_on_file_and_symlink_returns_enotdir");

    fs.mkdir("dir", 0o755).unwrap();
    fs.create_file("file", 0o644).unwrap();
    fs.symlink("dir", "link").unwrap();
    let before = counters(&fs);

    assert_eq!(fs.rmdir("file"), Err(FsError::ENOTDIR));
    assert_eq!(fs.rmdir("link"), Err(FsError::ENOTDIR));

    assert_eq!(counters(&fs), before);
    assert_eq!(fs.ls(".").unwrap().len(), 5);
    assert_eq!(fs.pool.in_use(), 0);
}

#[test]
fn rmdir_missing_path_returns_enoent(){
    let mut fs = setup("rmdir_missing_path_returns_enoent");

    fs.mkdir("dir", 0o755).unwrap();

    assert_eq!(fs.rmdir("nope"), Err(FsError::ENOENT));
    assert_eq!(fs.rmdir("dir/nope"), Err(FsError::ENOENT));
    assert_eq!(fs.rmdir("nope/a/b"), Err(FsError::ENOENT));

    assert_eq!(fs.ls(".").unwrap().len(), 3);
    assert_eq!(fs.pool.in_use(), 0);
}

#[test]
fn rmdir_invalid_targets_return_einval_and_change_nothing(){
    let mut fs = setup("rmdir_invalid_targets_return_einval_and_change_nothing");

    fs.mkdir("dir", 0o755).unwrap();
    fs.mkdir("dir/a", 0o755).unwrap();
    fs.rmdir("dir/a").unwrap();

    let before = counters(&fs);
    let nlink_before = fs.stat_file("/").unwrap().nlink;

    for path in ["", "/", ".", "..", "dir/.", "dir/.."] {
        assert_eq!(fs.rmdir(path), Err(FsError::EINVAL), "{}", path);
    }

    assert_eq!(counters(&fs), before);
    assert_eq!(fs.stat_file("/").unwrap().nlink, nlink_before);
    assert_eq!(fs.ls("/").unwrap().len(), 3);
    assert_eq!(fs.pool.in_use(), 0);
}

#[test]
fn cd_relative_path_changes_where_files_are_created(){
    let mut fs = setup("cd_relative_path_changes_where_files_are_created");

    let a = fs.mkdir("a", 0o755).unwrap();
    fs.cd("a").unwrap();
    assert_eq!(fs.cwd, a);

    let b = fs.create_file("b", 0o644).unwrap();

    assert_eq!(fs.ls("/a").unwrap().last().unwrap(), &(b, "b".to_string()));
    assert_eq!(fs.ls("/").unwrap().len(), 3);
    assert_eq!(fs.pool.in_use(), 0);
}

#[test]
fn cd_dotdot_and_root_work(){
    let mut fs = setup("cd_dotdot_and_root_work");

    let a = fs.mkdir("a", 0o755).unwrap();
    fs.mkdir("a/b", 0o755).unwrap();

    fs.cd("/a/b").unwrap();
    fs.cd("..").unwrap();
    assert_eq!(fs.cwd, a);

    fs.cd("..").unwrap();
    assert_eq!(fs.cwd, ROOT_INODE);

    fs.cd("a/b").unwrap();
    fs.cd("/").unwrap();
    assert_eq!(fs.cwd, ROOT_INODE);
    assert_eq!(fs.pool.in_use(), 0);
}

#[test]
fn cd_through_symlink_to_dir(){
    let mut fs = setup("cd_through_symlink_to_dir");

    let dir = fs.mkdir("dir", 0o755).unwrap();
    fs.symlink("/dir", "link").unwrap();

    fs.cd("link").unwrap();
    assert_eq!(fs.cwd, dir);

    let f = fs.create_file("f", 0o644).unwrap();
    assert_eq!(fs.ls("/dir").unwrap().last().unwrap(), &(f, "f".to_string()));
    assert_eq!(fs.pool.in_use(), 0);
}

#[test]
fn cd_invalid_path_returns_err_and_keeps_cwd(){
    let mut fs = setup("cd_invalid_path_returns_err_and_keeps_cwd");

    let a = fs.mkdir("a", 0o755).unwrap();
    fs.create_file("a/file", 0o644).unwrap();
    fs.cd("a").unwrap();

    assert_eq!(fs.cd("file"), Err(FsError::ENOTDIR));
    assert_eq!(fs.cwd, a);
    assert_eq!(fs.cd("nope"), Err(FsError::ENOENT));
    assert_eq!(fs.cwd, a);
    assert_eq!(fs.cd("/a/nope/b"), Err(FsError::ENOENT));
    assert_eq!(fs.cwd, a);
    assert_eq!(fs.pool.in_use(), 0);
}

#[test]
fn absolute_paths_work_after_cd(){
    let mut fs = setup("absolute_paths_work_after_cd");

    fs.mkdir("a", 0o755).unwrap();
    let b = fs.mkdir("a/b", 0o755).unwrap();
    fs.cd("a/b").unwrap();

    let x = fs.create_file("/x", 0o644).unwrap();

    assert_eq!(fs.stat_file("/a/b").unwrap().id, b);
    assert_eq!(fs.stat_file("/x").unwrap().id, x);
    assert_eq!(fs.ls("/").unwrap().last().unwrap(), &(x, "x".to_string()));
    assert_eq!(fs.ls("").unwrap().len(), 2);
    assert_eq!(fs.pool.in_use(), 0);
}

#[test]
fn modifying_dir_without_write_returns_eacces_and_changes_nothing(){
    let mut fs = setup("modifying_dir_without_write");
    fs.mkdir("ro", 0o755).unwrap();
    fs.create_file("ro/f", 0o666).unwrap();
    fs.create_file("outside", 0o666).unwrap();

    fs.set_user(USER);
    let before = counters(&fs);

    assert_eq!(fs.create_file("ro/new", 0o644), Err(FsError::EACCES));
    assert_eq!(fs.mkdir("ro/d", 0o755), Err(FsError::EACCES));
    assert_eq!(fs.symlink("target", "ro/l"), Err(FsError::EACCES));
    assert_eq!(fs.link("outside", "ro/hard"), Err(FsError::EACCES));
    assert_eq!(fs.unlink("ro/f"), Err(FsError::EACCES));
    assert_eq!(fs.rmdir("ro/sub"), Err(FsError::EACCES));

    assert_eq!(counters(&fs), before);
    assert_eq!(fs.stat_file("outside").unwrap().nlink, 1);
    fs.set_user(ROOT_USER);
    assert_eq!(fs.ls("ro").unwrap().len(), 3);
    assert_clean(&mut fs);
}

#[test]
fn ls_needs_read_and_cd_needs_exec(){
    let mut fs = setup("ls_needs_read_and_cd_needs_exec");
    let no_read = fs.mkdir("no_read", 0o711).unwrap();
    fs.mkdir("no_exec", 0o744).unwrap();

    fs.set_user(USER);

    assert_eq!(fs.ls("no_read"), Err(FsError::EACCES));
    assert_eq!(fs.cd("no_read"), Ok(()));
    assert_eq!(fs.cwd, no_read);
    fs.cd("/").unwrap();

    assert_eq!(fs.ls("no_exec").unwrap().len(), 2);
    assert_eq!(fs.cd("no_exec"), Err(FsError::EACCES));
    assert_eq!(fs.cwd, ROOT_INODE);
    assert_eq!(fs.pool.in_use(), 0);
}

#[test]
fn cd_checks_type_before_permission(){
    let mut fs = setup("cd_checks_type_before_permission");
    fs.create_file("f", 0o000).unwrap();
    fs.set_user(USER);

    assert_eq!(fs.cd("f"), Err(FsError::ENOTDIR));
    assert_eq!(fs.cwd, ROOT_INODE);
}

#[test]
fn path_through_dir_without_exec_is_denied(){
    let mut fs = setup("path_through_dir_without_exec");
    fs.mkdir("secret", 0o700).unwrap();
    fs.create_file("secret/f", 0o666).unwrap();

    fs.set_user(USER);

    assert_eq!(fs.stat_file("secret/f"), Err(FsError::EACCES));
    assert_eq!(fs.open_fd("secret/f", R), Err(FsError::EACCES));
    assert_eq!(fs.truncate("secret/f", 0), Err(FsError::EACCES));
    assert_eq!(fs.create_file("secret/g", 0o644), Err(FsError::EACCES));
    assert_eq!(fs.pool.in_use(), 0);
}

#[test]
fn file_access_depends_on_owner_and_other_class(){
    let mut fs = setup("file_access_depends_on");
    fs.mkdir("home", 0o777).unwrap();

    fs.set_user(USER);
    fs.create_file("home/f", 0o600).unwrap();
    fs.truncate("home/f", 100).unwrap();
    let fd = fs.open_fd("home/f", R).unwrap();
    fs.close_fd(fd).unwrap();

    fs.set_user(OTHER);
    assert_eq!(fs.truncate("home/f", 0), Err(FsError::EACCES));
    assert_eq!(fs.open_fd("home/f", R), Err(FsError::EACCES));
    assert_eq!(fs.stat_file("home/f").unwrap().size, 100);
    assert!(fs.opened_files.iter().all(|f| f.is_none()));
    assert!(fs.opened_inodes.is_empty());
    assert_eq!(fs.pool.in_use(), 0);
}

#[test]
fn rmdir_without_read_on_target_works(){
    let mut fs = setup("rmdir_without_read_on_target");
    fs.set_user(USER);
    fs.mkdir("d", 0o300).unwrap();

    assert_eq!(fs.rmdir("d"), Ok(()));
    assert_eq!(fs.stat_file("d"), Err(FsError::ENOENT));
}

#[test]
fn unlink_does_not_need_rights_on_the_file_itself(){
    let mut fs = setup("unlink_does_not_need_rights_on_the_file");
    fs.set_user(USER);
    fs.mkdir("d", 0o777).unwrap();
    fs.create_file("d/f", 0o000).unwrap();

    assert_eq!(fs.unlink("d/f"), Ok(()));
}

#[test]
fn root_ignores_permission_bits(){
    let mut fs = setup("root_ignores_permission_bits");
    fs.mkdir("locked", 0o000).unwrap();

    fs.create_file("locked/f", 0o000).unwrap();
    fs.truncate("locked/f", 10).unwrap();
    let fd = fs.open_fd("locked/f", R | W).unwrap();
    fs.close_fd(fd).unwrap();
    fs.cd("locked").unwrap();
    assert_eq!(fs.ls("").unwrap().len(), 3);

    fs.cd("/").unwrap();
    fs.unlink("locked/f").unwrap();
    fs.rmdir("locked").unwrap();
    assert_eq!(fs.pool.in_use(), 0);
}

#[test]
fn transaction_is_closed_after_success_and_after_error(){
    let mut fs = setup("transaction_is_closed");

    fs.create_file("a", 0o644).unwrap();
    assert!(!fs.device.active);

    assert_eq!(fs.create_file("a", 0o644), Err(FsError::EEXIST));
    assert!(!fs.device.active);
}

#[test]
fn failed_operation_restores_superblock_in_memory_and_leaves_disk_clean(){
    let mut fs = setup("failed_operation_restores_superblock");
    fs.create_file("a", 0o644).unwrap();
    let sb_before = fs.superblock;

    assert_eq!(fs.create_file(&"n".repeat(60), 0o644), Err(FsError::ENAMETOOLONG));
    assert_eq!(fs.symlink("t", &"n".repeat(60)), Err(FsError::ENAMETOOLONG));

    assert_eq!(fs.superblock, sb_before);
    assert_clean(&mut fs);
}

#[test]
fn journal_log_is_drained_by_sync(){
    let mut fs = setup("journal_log_is_drained");
    let tx0 = fs.device.tx_id;
    fs.mkdir("d", 0o755).unwrap();
    fs.create_file("d/f", 0o644).unwrap();
    assert_eq!(fs.device.tx_id, tx0 + 2);
    assert!(fs.device.pending_blocks() > 0);

    fs.sync().unwrap();
    assert_eq!(fs.device.pending_blocks(), 0);
    assert_clean(&mut fs);
}

#[test]
fn move_file_in_same_dir_renames_it(){
    let mut fs = setup("move_file_in_same_dir");

    let id = fs.create_file("a", 0o644).unwrap();
    let fd = fs.open_fd("a", R | W).unwrap();
    fs.write_fd(fd, b"data").unwrap();
    fs.close_fd(fd).unwrap();
    let before = counters(&fs);

    fs.move_file("a", "b").unwrap();

    assert_eq!(fs.stat_file("a"), Err(FsError::ENOENT));
    let inode = fs.stat_file("b").unwrap();
    assert_eq!((inode.id, inode.nlink, inode.size), (id, 1, 4));
    assert_eq!(counters(&fs), before);
    assert_clean(&mut fs);
}

#[test]
fn move_file_returns_errors_and_changes_nothing(){
    let mut fs = setup("move_file_returns_errors");
    fs.create_file("a", 0o644).unwrap();
    fs.create_file("b", 0o644).unwrap();
    fs.create_file("file", 0o644).unwrap();
    fs.mkdir("d", 0o755).unwrap();
    let before = counters(&fs);

    assert_eq!(fs.move_file("nope", "x"), Err(FsError::ENOENT));
    assert_eq!(fs.move_file("a", "b"), Err(FsError::EEXIST));
    assert_eq!(fs.move_file("a", "d"), Err(FsError::EEXIST));
    assert_eq!(fs.move_file("a", "a"), Err(FsError::EEXIST));
    assert_eq!(fs.move_file("a", "nope/x"), Err(FsError::ENOENT));
    assert_eq!(fs.move_file("a", "file/x"), Err(FsError::ENOTDIR));
    assert_eq!(fs.move_file("a", &"n".repeat(60)), Err(FsError::ENAMETOOLONG));
    assert_eq!(fs.move_file("/", "x"), Err(FsError::EINVAL));
    assert_eq!(fs.move_file(".", "x"), Err(FsError::EINVAL));
    assert_eq!(fs.move_file("a", ".."), Err(FsError::EINVAL));

    assert_eq!(counters(&fs), before);
    assert_eq!(fs.ls("").unwrap().len(), 6);
    assert!(fs.stat_file("a").is_ok());
    assert_clean(&mut fs);
}

#[test]
fn move_file_between_dirs_keeps_parents_nlink(){
    let mut fs = setup("move_file_between_dirs");
    let a = fs.mkdir("a", 0o755).unwrap();
    let b = fs.mkdir("b", 0o755).unwrap();
    let f = fs.create_file("a/f", 0o644).unwrap();
    let a_nlink = fs.stat_file("a").unwrap().nlink;
    let b_nlink = fs.stat_file("b").unwrap().nlink;

    fs.move_file("a/f", "b/g").unwrap();

    assert_eq!(fs.stat_file("a/f"), Err(FsError::ENOENT));
    assert_eq!(fs.stat_file("b/g").unwrap().id, f);
    assert_eq!(fs.stat_file("a").unwrap().nlink, a_nlink);
    assert_eq!(fs.stat_file("b").unwrap().nlink, b_nlink);
    assert_eq!(fs.ls("a").unwrap().len(), 2);
    assert_eq!(fs.ls("b").unwrap().last().unwrap(), &(f, "g".to_string()));
    assert_eq!((fs.stat_file("a").unwrap().id, fs.stat_file("b").unwrap().id), (a, b));
    assert_clean(&mut fs);
}

#[test]
fn move_dir_between_parents_updates_dotdot_and_nlink(){
    let mut fs = setup("move_dir_between_parents");
    fs.mkdir("a", 0o755).unwrap();
    let b = fs.mkdir("b", 0o755).unwrap();
    let c = fs.mkdir("a/c", 0o755).unwrap();
    fs.create_file("a/c/f", 0o644).unwrap();
    let a_nlink = fs.stat_file("a").unwrap().nlink;
    let b_nlink = fs.stat_file("b").unwrap().nlink;

    fs.move_file("a/c", "b/c").unwrap();

    assert_eq!(fs.stat_file("a").unwrap().nlink, a_nlink - 1);
    assert_eq!(fs.stat_file("b").unwrap().nlink, b_nlink + 1);
    assert_eq!(fs.stat_file("a/c"), Err(FsError::ENOENT));
    assert_eq!(fs.stat_file("b/c").unwrap().id, c);
    assert!(fs.stat_file("b/c/f").is_ok());
    assert_eq!(fs.ls("b/c").unwrap()[1], (b, "..".to_string()));

    fs.cd("b/c").unwrap();
    fs.cd("..").unwrap();
    assert_eq!(fs.cwd, b);
    assert_clean(&mut fs);
}

#[test]
fn move_dir_inside_same_parent_keeps_nlink(){
    let mut fs = setup("move_dir_inside_same_parent");
    let a = fs.mkdir("a", 0o755).unwrap();
    fs.mkdir("a/c", 0o755).unwrap();
    let root_nlink = fs.stat_file("/").unwrap().nlink;

    fs.move_file("a", "z").unwrap();

    assert_eq!(fs.stat_file("z").unwrap().id, a);
    assert_eq!(fs.stat_file("/").unwrap().nlink, root_nlink);
    assert_eq!(fs.ls("z").unwrap()[1], (ROOT_INODE, "..".to_string()));
    assert_clean(&mut fs);
}

#[test]
fn move_dir_into_own_descendant_is_rejected(){
    let mut fs = setup("move_dir_into_own_descendant");
    fs.mkdir("a", 0o755).unwrap();
    fs.mkdir("a/b", 0o755).unwrap();
    fs.mkdir("a/b/c", 0o755).unwrap();
    fs.symlink("/a/b", "sl").unwrap();
    let before = counters(&fs);
    let a_nlink = fs.stat_file("a").unwrap().nlink;

    assert_eq!(fs.move_file("a", "a/x"), Err(FsError::EINVAL));
    assert_eq!(fs.move_file("a", "a/b/x"), Err(FsError::EINVAL));
    assert_eq!(fs.move_file("a", "a/b/c/x"), Err(FsError::EINVAL));
    assert_eq!(fs.move_file("a", "sl/x"), Err(FsError::EINVAL));

    assert_eq!(counters(&fs), before);
    assert_eq!(fs.stat_file("a").unwrap().nlink, a_nlink);
    assert_eq!(fs.ls("a").unwrap().len(), 3);
    assert_clean(&mut fs);
}

#[test]
fn move_dir_to_name_with_same_prefix_is_allowed(){
    let mut fs = setup("move_dir_same_prefix");
    let a = fs.mkdir("a", 0o755).unwrap();

    fs.move_file("a", "ab").unwrap();

    assert_eq!(fs.stat_file("ab").unwrap().id, a);
    assert_clean(&mut fs);
}

#[test]
fn move_dir_up_works(){
    let mut fs = setup("move_dir_up");
    fs.mkdir("a", 0o755).unwrap();
    fs.mkdir("a/b", 0o755).unwrap();
    let c = fs.mkdir("a/b/c", 0o755).unwrap();

    fs.move_file("a/b/c", "c").unwrap();

    assert_eq!(fs.stat_file("c").unwrap().id, c);
    assert_eq!(fs.ls("c").unwrap()[1], (ROOT_INODE, "..".to_string()));
    assert_clean(&mut fs);
}

#[test]
fn move_symlink_moves_link_itself_and_hard_link_keeps_other_name(){
    let mut fs = setup("move_symlink_and_hardlink");
    fs.create_file("target", 0o644).unwrap();
    let s = fs.symlink("target", "sl").unwrap();
    fs.link("target", "hard").unwrap();

    fs.move_file("sl", "sl2").unwrap();
    fs.move_file("hard", "hard2").unwrap();

    assert_eq!(fs.stat_file("sl2").unwrap().id, s);
    assert_eq!(fs.stat_file("sl2").unwrap().inode_type, Type::Symlink);
    assert_eq!(fs.stat_file("target").unwrap().nlink, 2);
    assert_eq!(fs.stat_file("hard"), Err(FsError::ENOENT));
    assert_clean(&mut fs);
}

#[test]
fn opened_fd_keeps_working_after_move(){
    let mut fs = setup("opened_fd_after_move");
    fs.create_file("a", 0o644).unwrap();
    let fd = fs.open_fd("a", R | W).unwrap();
    fs.write_fd(fd, b"hello").unwrap();

    fs.move_file("a", "b").unwrap();

    fs.seek_fd(fd, 0).unwrap();
    let mut buf = [0u8; 5];
    assert_eq!(fs.read_fd(fd, &mut buf).unwrap(), 5);
    assert_eq!(&buf, b"hello");
    fs.close_fd(fd).unwrap();
    assert_clean(&mut fs);
}

#[test]
fn move_in_full_dir_block_does_not_lose_entries(){
    let mut fs = setup("move_in_full_dir_block");
    for n in 2..(BLOCK_SIZE / ENTRY_SIZE) {
        fs.create_file(&format!("data{}", n), 0o644).unwrap();
    }
    let entries_before = fs.ls("").unwrap().len();

    fs.move_file("data2", "renamed").unwrap();

    assert_eq!(fs.ls("").unwrap().len(), entries_before);
    assert_eq!(fs.stat_file("data2"), Err(FsError::ENOENT));
    assert!(fs.stat_file("renamed").is_ok());
    assert!(fs.stat_file("data3").is_ok());
    assert_clean(&mut fs);
}

#[test]
fn move_without_write_on_parents_returns_eacces_and_changes_nothing(){
    let mut fs = setup("move_without_write_on_parents");
    fs.mkdir("ro", 0o755).unwrap();
    fs.create_file("ro/f", 0o666).unwrap();
    fs.create_file("x", 0o666).unwrap();
    let before = counters(&fs);

    fs.set_user(USER);
    assert_eq!(fs.move_file("ro/f", "ro/g"), Err(FsError::EACCES)); 
    assert_eq!(fs.move_file("x", "ro/x"), Err(FsError::EACCES));  

    fs.set_user(ROOT_USER);
    assert_eq!(counters(&fs), before);
    assert_eq!(fs.ls("ro").unwrap().len(), 3);
    assert!(fs.stat_file("x").is_ok());
    assert_clean(&mut fs);
}

#[test]
fn unmount_sets_clean_flag_and_mount_clears_it(){
    let name = "unmount_sets_clean_flag";
    let fs = setup(name);
    drop(fs.unmount().unwrap());
    assert_eq!(raw_sb(name).clean_unmount, 1);

    let fs = remount(name).unwrap();
    assert_eq!(fs.superblock.clean_unmount, 0);
    assert_eq!(raw_sb(name).clean_unmount, 0);
    assert_eq!(fs.pool.in_use(), 0);
}

#[test]
fn data_survives_unmount_and_mount(){
    let name = "data_survives_unmount_and_mount";
    let mut fs = setup(name);
    fs.mkdir("d", 0o755).unwrap();
    fs.create_file("d/f", 0o644).unwrap();
    let fd = fs.open_fd("d/f", R | W).unwrap();
    fs.write_fd(fd, b"hello").unwrap();
    fs.close_fd(fd).unwrap();
    fs.symlink("/d/f", "sl").unwrap();
    let sb_before = fs.superblock;
    drop(fs.unmount().unwrap());

    let mut fs = remount(name).unwrap();
    assert_eq!(counters(&fs), (sb_before.free_inodes, sb_before.free_blocks));
    assert_eq!(fs.ls("d").unwrap().len(), 3);

    let fd = fs.open_fd("d/f", R).unwrap();
    let mut buf = [0u8; 5];
    assert_eq!(fs.read_fd(fd, &mut buf).unwrap(), 5);
    assert_eq!(&buf, b"hello");
    fs.close_fd(fd).unwrap();
    assert_clean(&mut fs);
}

#[test]
fn mount_twice_in_a_row_is_stable(){
    let name = "mount_twice_in_a_row";
    let fs = setup(name);
    drop(fs.unmount().unwrap());

    let fs = remount(name).unwrap();
    let sb1 = fs.superblock;
    drop(fs.unmount().unwrap());

    let mut fs = remount(name).unwrap();
    assert_eq!(fs.superblock, sb1);
    assert_clean(&mut fs);
}

#[test]
fn crash_without_unmount_is_mountable_and_clean(){
    let name = "crash_without_unmount";
    let mut fs = setup(name);
    fs.create_file("a", 0o644).unwrap();
    fs.mkdir("b", 0o755).unwrap();
    drop(fs);
    assert_eq!(raw_sb(name).clean_unmount, 0);

    let mut fs = remount(name).unwrap();
    assert_eq!(fs.ls("").unwrap().len(), 4);
    assert_clean(&mut fs);
}

#[test]
fn unmount_with_open_file_fails_and_keeps_dirty_flag(){
    let name = "unmount_with_open_file";
    let mut fs = setup(name);
    fs.create_file("a", 0o644).unwrap();
    let _fd = fs.open_fd("a", R).unwrap();

    assert!(matches!(fs.unmount(), Err(FsError::EINVAL)));
    assert_eq!(raw_sb(name).clean_unmount, 0);
}

#[test]
fn mount_rejects_bad_magic(){
    assert_rejected("mount_bad_magic", |sb| sb.magic = 1);
}

#[test]
fn mount_rejects_bad_block_size(){
    assert_rejected("mount_bad_block_size", |sb| sb.block_size = 512);
}

#[test]
fn mount_rejects_overlapping_zones(){
    assert_rejected("mount_overlapping_zones", |sb| sb.inode_bitmap_blocks_start += 1);
}

#[test]
fn mount_rejects_wrong_data_end(){
    assert_rejected("mount_wrong_data_end", |sb| sb.data_table_blocks += 1);
}

#[test]
fn mount_rejects_root_out_of_range(){
    assert_rejected("mount_root_zero", |sb| sb.root_inode = 0);
    assert_rejected("mount_root_too_big", |sb| sb.root_inode = sb.total_inodes + 1);
}

#[test]
fn mount_rejects_too_few_bitmap_blocks(){
    assert_rejected("mount_few_bitmap", |sb| {
        sb.inode_bitmap_blocks = 0;
        sb.data_bitmap_blocks_start -= 1;
    });
}

#[test]
fn mount_rejects_image_larger_than_device(){
    assert_rejected("mount_total_too_big", |sb| sb.total_blocks += 1);
}

#[test]
fn mount_replays_pending_transaction_after_crash(){
    let name = "mount_replays_pending";
    let (target, _) = image_with_pending_tx(name, false);
    assert_eq!(raw_block(name, target), [0u8; BLOCK_SIZE]);

    let mut fs = remount(name).unwrap();
    let mut b = [0u8; BLOCK_SIZE];
    fs.device.read(target, &mut b).unwrap();
    assert_eq!(b, [0xABu8; BLOCK_SIZE]);
    assert_eq!(fs.pool.in_use(), 0);
}

#[test]
fn mount_with_clean_flag_skips_replay(){
    let name = "mount_clean_skips_replay";
    let (target, _) = image_with_pending_tx(name, true);

    let _fs = remount(name).unwrap();
    assert_eq!(raw_block(name, target), [0u8; BLOCK_SIZE]);
}

#[test]
fn mount_discards_transaction_with_bad_checksum(){
    let name = "mount_bad_checksum";
    let (target, sb) = image_with_pending_tx(name, false);

    let img = image_block(sb.journal_start, 0);
    let image = temp_image(name);
    let mut raw = FileDevice::open(image.to_str().unwrap()).unwrap();
    let mut b = [0u8; BLOCK_SIZE];
    raw.read(img, &mut b).unwrap();
    b[10] ^= 1;
    raw.write(img, &b).unwrap();

    let mut fs = remount(name).unwrap();
    let mut got = [0u8; BLOCK_SIZE];
    fs.device.read(target, &mut got).unwrap();
    assert_eq!(got, [0u8; BLOCK_SIZE]);
    assert_clean(&mut fs);
}

#[test]
fn mount_uses_superblock_written_by_replay(){
    let name = "mount_superblock_from_replay";
    let fs = setup(name);
    let sb = fs.superblock;
    let dev = fs.unmount().unwrap();

    let mut changed = sb;
    changed.free_blocks = sb.free_blocks - 5;
    changed.clean_unmount = 0;
    let mut image = [0u8; BLOCK_SIZE];
    changed.encode(&mut image);

    let pool = BufferPool::new();
    let mut j = Journal::new(dev, sb.journal_start, sb.journal_blocks, &pool).unwrap();
    j.begin().unwrap();
    j.write(0, &image).unwrap();
    j.write_log(&pool).unwrap();

    let mut old = sb;
    old.clean_unmount = 0;
    let mut buff = [0u8; BLOCK_SIZE];
    old.encode(&mut buff);
    j.inner.write(0, &buff).unwrap();

    let fs = remount(name).unwrap();
    assert_eq!(fs.superblock.free_blocks, sb.free_blocks - 5);
}

/// Файл /big на 12 + 1024 + 2·1024 + 5 блоків (до double-indirect зони), відкритий
/// дескриптором. Повертає ФС, дескриптор і лічильники порожньої ФС.
fn big_open_file(name: &str) -> (Fs<FileDevice>, usize, (u32, u32)) {
    let mut fs = setup_with(name, 64 * MIB, None);
    let before = counters(&fs);
    fs.create_file("big", 0o644).unwrap();
    let fd = fs.open_fd("big", R | W).unwrap();
    let mut left = 12 + 1024 + 2 * 1024 + 5;
    while left > 0 {
        let n = left.min(256);
        fs.write_fd(fd, &vec![1u8; n * BLOCK_SIZE]).unwrap();
        left -= n;
    }
    assert_clean(&mut fs);
    (fs, fd, before)
}

#[test]
fn truncate_of_a_big_file_into_the_double_indirect_zone_keeps_the_size_and_a_clean_image() {
    let (mut fs, _fd, _) = big_open_file("big_truncate_mid");
    let mid = ((12 + 1024 + 700) * BLOCK_SIZE + 123) as u64;
    fs.truncate("big", mid).unwrap();
    assert_eq!(fs.stat_file("big").unwrap().size, mid);
    assert_clean(&mut fs);
}

#[test]
fn truncate_of_a_big_file_to_zero_uses_several_transactions_and_frees_every_block() {
    let (mut fs, _fd, before) = big_open_file("big_truncate_zero");
    let tx0 = fs.device.tx_id;
    fs.truncate("big", 0).unwrap();
    assert!(fs.device.tx_id - tx0 >= 2, "очікували кілька транзакцій");
    assert_eq!(counters(&fs), (before.0 - 1, before.1), "лишається лише inode");
    assert_clean(&mut fs);
}

#[test]
fn unlink_of_a_big_file_truncated_to_zero_returns_every_counter() {
    let (mut fs, fd, before) = big_open_file("big_truncate_unlink");
    fs.truncate("big", 0).unwrap();
    fs.close_fd(fd).unwrap();
    fs.unlink("big").unwrap();
    assert_eq!(counters(&fs), before);
    assert_clean(&mut fs);
}

#[test]
fn unlink_of_big_closed_file_frees_in_chunks() {
    let mut fs = setup_with("big_unlink", 64 * MIB, None);
    let before = counters(&fs);
    fs.create_file("big", 0o644).unwrap();
    let fd = fs.open_fd("big", R | W).unwrap();
    let mut left = 12 + 1024 + 2 * 1024;
    while left > 0 {
        let n = left.min(256);
        fs.write_fd(fd, &vec![1u8; n * BLOCK_SIZE]).unwrap();
        left -= n;
    }
    fs.close_fd(fd).unwrap();

    let tx0 = fs.device.tx_id;
    fs.unlink("big").unwrap();
    assert!(fs.device.tx_id - tx0 >= 3);  
    assert_eq!(counters(&fs), before);
    assert_clean(&mut fs);
}

#[test]
fn big_write_is_split_and_stays_consistent() {
    let mut fs = setup_with("big_write", 128 * MIB, None);
    let before = counters(&fs);
    fs.create_file("big", 0o644).unwrap();
    let fd = fs.open_fd("big", R | W).unwrap();

    let blocks = 12 + 1024 + 13 * 1024;              
    let data: Vec<u8> = (0..blocks * BLOCK_SIZE).map(|i| (i % 251) as u8).collect();

    let tx0 = fs.device.tx_id;
    assert_eq!(fs.write_fd(fd, &data).unwrap(), data.len() as u64);
    assert!(fs.device.tx_id - tx0 >= 2);
    assert_clean(&mut fs);

    fs.seek_fd(fd, 0).unwrap();
    let mut back = vec![0u8; data.len()];
    assert_eq!(fs.read_fd(fd, &mut back).unwrap(), data.len() as u64);
    assert!(back == data);

    fs.close_fd(fd).unwrap();
    fs.unlink("big").unwrap();
    assert_eq!(counters(&fs), before);
}

#[test]
fn unaligned_write_across_chunks_keeps_data() {
    let mut fs = setup("unaligned_chunks");
    fs.create_file("f", 0o644).unwrap();
    let fd = fs.open_fd("f", R | W).unwrap();
    fs.seek_fd(fd, 100).unwrap();
    let data: Vec<u8> = (0..(200 * BLOCK_SIZE + 77)).map(|i| (i % 253) as u8).collect();
    assert_eq!(fs.write_fd(fd, &data).unwrap(), data.len() as u64);

    fs.seek_fd(fd, 100).unwrap();
    let mut back = vec![0u8; data.len()];
    fs.read_fd(fd, &mut back).unwrap();
    assert!(back == data);
    assert_clean(&mut fs);
}

#[test]
fn worst_case_move_dir_across_parents_fits_in_one_tx() {
    let mut fs = setup("worst_move");
    fs.mkdir("a", 0o755).unwrap();
    fs.mkdir("b", 0o755).unwrap();
    fs.mkdir("a/x", 0o755).unwrap();
    let per_block = BLOCK_SIZE / 64;
    for i in 0..per_block {
        fs.create_file(&format!("b/f{i}"), 0o644).unwrap();
    }
    fs.move_file("a/x", "b/x").unwrap();
}

#[test]
fn path_write_then_read_roundtrip(){
    let mut fs = setup("path_rw_roundtrip");
    fs.create_file("f", 0o644).unwrap();

    assert_eq!(fs.write("f", 0, b"hello").unwrap(), 5);
    assert_eq!(fs.read("f", 0, 5).unwrap(), b"hello".to_vec());
    assert_eq!(fs.read("f", 1, 3).unwrap(), b"ell".to_vec());
    assert_eq!(fs.stat_file("f").unwrap().size, 5);

    assert!(fs.opened_files.is_empty());
    assert!(fs.opened_inodes.is_empty());
    assert_clean(&mut fs);
}

#[test]
fn path_write_overwrites_in_middle_and_keeps_rest(){
    let mut fs = setup("path_write_middle");
    fs.create_file("f", 0o644).unwrap();
    fs.write("f", 0, b"abcdef").unwrap();
    fs.write("f", 2, b"XY").unwrap();

    assert_eq!(fs.read("f", 0, 6).unwrap(), b"abXYef".to_vec());
    assert_eq!(fs.stat_file("f").unwrap().size, 6);
    assert_clean(&mut fs);
}

#[test]
fn path_read_is_cut_at_eof_and_empty_past_it(){
    let mut fs = setup("path_read_eof");
    fs.create_file("f", 0o644).unwrap();
    fs.write("f", 0, b"abc").unwrap();

    assert_eq!(fs.read("f", 0, 100).unwrap(), b"abc".to_vec());
    assert_eq!(fs.read("f", 3, 10).unwrap(), Vec::<u8>::new());
    assert_eq!(fs.read("f", 1000, 10).unwrap(), Vec::<u8>::new());
    assert_eq!(fs.read("f", 0, 0).unwrap(), Vec::<u8>::new());
    assert_eq!(fs.read("f", 0, usize::MAX).unwrap(), b"abc".to_vec());
    assert_eq!(fs.pool.in_use(), 0);
}

#[test]
fn path_write_past_eof_leaves_zero_hole(){
    let mut fs = setup("path_write_hole");
    fs.create_file("f", 0o644).unwrap();
    let off = (3 * BLOCK_SIZE) as u64;

    assert_eq!(fs.write("f", off, b"x").unwrap(), 1);
    assert_eq!(fs.stat_file("f").unwrap().size, off + 1);
    assert_eq!(fs.read("f", 0, 16).unwrap(), vec![0u8; 16]);
    assert_eq!(fs.read("f", off, 4).unwrap(), b"x".to_vec());
    assert_eq!(fs.pool.in_use(), 0);
}

#[test]
fn path_write_and_read_across_several_chunks(){
    let mut fs = setup_with("path_rw_chunks", 8 * MIB, None);
    fs.create_file("f", 0o644).unwrap();
    let data: Vec<u8> = (0..70 * BLOCK_SIZE).map(|i| (i % 251) as u8).collect();

    assert_eq!(fs.write("f", 100, &data).unwrap(), data.len() as u64);
    assert_eq!(fs.read("f", 100, data.len()).unwrap(), data);
    assert_eq!(fs.stat_file("f").unwrap().size, 100 + data.len() as u64);
    assert_clean(&mut fs);
}

#[test]
fn path_write_and_read_return_errors_and_change_nothing(){
    let mut fs = setup("path_rw_errors");
    fs.mkdir("d", 0o755).unwrap();
    fs.create_file("f", 0o644).unwrap();
    let before = counters(&fs);

    assert_eq!(fs.write("nope", 0, b"x"), Err(FsError::ENOENT));
    assert_eq!(fs.read("nope", 0, 1), Err(FsError::ENOENT));
    assert_eq!(fs.write("d", 0, b"x"), Err(FsError::EISDIR));
    assert_eq!(fs.read("d", 0, 1), Err(FsError::EISDIR));
    assert_eq!(fs.write("f/x", 0, b"x"), Err(FsError::ENOTDIR));
    assert_eq!(fs.write("f", u64::MAX, b"x"), Err(FsError::EFBIG));
    assert_eq!(fs.read("f", u64::MAX, 1), Err(FsError::EFBIG));

    assert_eq!(fs.stat_file("f").unwrap().size, 0);
    assert_eq!(counters(&fs), before);
    assert_clean(&mut fs);
}

#[test]
fn path_write_and_read_check_permissions_on_every_call(){
    let mut fs = setup("path_rw_perms");
    fs.mkdir("home", 0o777).unwrap();

    fs.set_user(USER);
    fs.create_file("home/rw", 0o600).unwrap();
    fs.create_file("home/ro", 0o444).unwrap();
    fs.write("home/rw", 0, b"secret").unwrap();
    assert_eq!(fs.write("home/ro", 0, b"x"), Err(FsError::EACCES));
    assert_eq!(fs.read("home/ro", 0, 1).unwrap(), Vec::<u8>::new());

    fs.set_user(OTHER);
    assert_eq!(fs.read("home/rw", 0, 6), Err(FsError::EACCES));
    assert_eq!(fs.write("home/rw", 0, b"x"), Err(FsError::EACCES));
    assert_eq!(fs.write("home/ro", 0, b"x"), Err(FsError::EACCES));

    fs.set_user(USER);
    assert_eq!(fs.read("home/rw", 0, 6).unwrap(), b"secret".to_vec());
    assert_eq!(fs.pool.in_use(), 0);
}

#[test]
fn path_write_to_full_disk_is_partial_then_enospc(){
    let mut fs = setup_with("path_write_full_disk", 2 * MIB, Some(32));
    fs.create_file("a", 0o644).unwrap();
    fs.write("a", 0, b"old").unwrap();

    let huge = vec![0u8; 500 * BLOCK_SIZE];
    let written = fs.write("a", 3, &huge).unwrap();

    assert!(written > 0 && written < huge.len() as u64);
    assert_eq!(fs.stat_file("a").unwrap().size, 3 + written);
    assert_eq!(fs.superblock.free_blocks, 0);
    assert_eq!(fs.write("a", 3 + written, b"x"), Err(FsError::ENOSPC));
    assert_eq!(fs.stat_file("a").unwrap().size, 3 + written);
    assert_eq!(fs.pool.in_use(), 0);
}

#[test]
fn rename_keeps_data_and_returns_errors(){
    let mut fs = setup("rename_basic");
    fs.create_file("a", 0o644).unwrap();
    fs.write("a", 0, b"data").unwrap();

    fs.rename("a", "b").unwrap();
    assert_eq!(fs.stat_file("a"), Err(FsError::ENOENT));
    assert_eq!(fs.read("b", 0, 4).unwrap(), b"data".to_vec());

    assert_eq!(fs.rename("nope", "c"), Err(FsError::ENOENT));
    fs.create_file("c", 0o644).unwrap();
    assert_eq!(fs.rename("b", "c"), Err(FsError::EEXIST));
    assert_eq!(fs.read("b", 0, 4).unwrap(), b"data".to_vec());
    assert_clean(&mut fs);
}

fn write_all(fs: &mut Fs<FileDevice>, path: &str, data: &[u8]) {
    assert_eq!(fs.write(path, 0, data).unwrap(), data.len() as u64);
}

#[test]
fn rename_replace_file_over_file_replaces_and_frees_victim() {
    let mut fs = setup("rr_file_file");
    fs.create_file("a", 0o644).unwrap();
    fs.create_file("b", 0o644).unwrap();
    write_all(&mut fs, "a", b"AAAA");
    write_all(&mut fs, "b", &vec![9u8; 3 * BLOCK_SIZE]);
    let victim = fs.stat_file("b").unwrap().id;
    let (inodes_before, blocks_before) = counters(&fs);

    fs.rename_replace("a", "b").unwrap();

    assert_eq!(fs.stat_file("a"), Err(FsError::ENOENT));
    assert_eq!(fs.read("b", 0, 10).unwrap(), b"AAAA");
    assert_ne!(fs.stat_file("b").unwrap().id, victim);
    let (inodes_after, blocks_after) = counters(&fs);
    assert_eq!(inodes_after, inodes_before + 1);
    assert_eq!(blocks_after, blocks_before + 3);
    assert_clean(&mut fs);
}

#[test]
fn rename_replace_without_target_works_like_rename() {
    let mut fs = setup("rr_plain");
    fs.create_file("a", 0o644).unwrap();
    fs.rename_replace("a", "b").unwrap();
    assert_eq!(fs.stat_file("a"), Err(FsError::ENOENT));
    assert!(fs.stat_file("b").is_ok());
    assert_eq!(fs.rename_replace("nope", "c"), Err(FsError::ENOENT));
    assert_clean(&mut fs);
}

#[test]
fn rename_replace_same_inode_is_noop() {
    let mut fs = setup("rr_same_inode");
    fs.create_file("a", 0o644).unwrap();
    fs.link("a", "b").unwrap();
    let counters_before = counters(&fs);

    fs.rename_replace("a", "b").unwrap();
    fs.rename_replace("a", "a").unwrap();

    assert!(fs.stat_file("a").is_ok());
    assert!(fs.stat_file("b").is_ok());
    assert_eq!(fs.stat_file("a").unwrap().nlink, 2);
    assert_eq!(counters(&fs), counters_before);
    assert_clean(&mut fs);
}

#[test]
fn rename_replace_victim_with_other_name_survives() {
    let mut fs = setup("rr_victim_linked");
    fs.create_file("a", 0o644).unwrap();
    fs.create_file("b", 0o644).unwrap();
    write_all(&mut fs, "b", b"keep");
    fs.link("b", "b2").unwrap();

    fs.rename_replace("a", "b").unwrap();

    assert_eq!(fs.read("b2", 0, 10).unwrap(), b"keep");
    assert_eq!(fs.stat_file("b2").unwrap().nlink, 1);
    assert_clean(&mut fs);
}

#[test]
fn rename_replace_opened_victim_is_freed_on_close() {
    let mut fs = setup("rr_victim_open");
    fs.create_file("a", 0o644).unwrap();
    fs.create_file("b", 0o644).unwrap();
    write_all(&mut fs, "b", &vec![1u8; 2 * BLOCK_SIZE]);
    let fd = fs.open_fd("b", R).unwrap();
    let blocks_before = fs.superblock.free_blocks;

    fs.rename_replace("a", "b").unwrap();
    assert_eq!(fs.superblock.free_blocks, blocks_before);
    let mut buf = [0u8; 4];
    assert_eq!(fs.read_fd(fd, &mut buf).unwrap(), 4);
    assert_eq!(buf, [1u8; 4]);

    fs.close_fd(fd).unwrap();
    assert_eq!(fs.superblock.free_blocks, blocks_before + 2);
    assert_clean(&mut fs);
}

#[test]
fn rename_replace_big_victim_is_freed_in_chunks() {
    let mut fs = setup("rr_big_victim");
    fs.create_file("a", 0o644).unwrap();
    fs.create_file("b", 0o644).unwrap();
    let free_before_victim = fs.superblock.free_blocks;
    write_all(&mut fs, "b", &vec![3u8; 150 * BLOCK_SIZE]);
    assert!(fs.superblock.free_blocks < free_before_victim - 150);

    fs.rename_replace("a", "b").unwrap();

    assert_eq!(fs.superblock.free_blocks, free_before_victim);
    assert_clean(&mut fs);
}

#[test]
fn rename_replace_dir_over_empty_dir_across_parents() {
    let mut fs = setup("rr_dir_dir");
    fs.mkdir("p", 0o755).unwrap();
    fs.mkdir("q", 0o755).unwrap();
    fs.mkdir("p/d", 0o755).unwrap();
    fs.create_file("p/d/f", 0o644).unwrap();
    fs.mkdir("q/e", 0o755).unwrap();
    let moved = fs.stat_file("p/d").unwrap().id;
    let (inodes_before, _) = counters(&fs);

    fs.rename_replace("p/d", "q/e").unwrap();

    assert_eq!(fs.stat_file("q/e").unwrap().id, moved);
    assert_eq!(fs.stat_file("p/d"), Err(FsError::ENOENT));
    assert!(fs.stat_file("q/e/f").is_ok());
    assert_eq!(fs.stat_file("p").unwrap().nlink, 2);
    assert_eq!(fs.stat_file("q").unwrap().nlink, 3);
    assert_eq!(counters(&fs).0, inodes_before + 1);
    assert_eq!(fs.stat_file("q/e/..").unwrap().id, fs.stat_file("q").unwrap().id);
    assert_clean(&mut fs);
}

#[test]
fn rename_replace_dir_over_empty_dir_in_same_parent() {
    let mut fs = setup("rr_dir_dir_same");
    fs.mkdir("d", 0o755).unwrap();
    fs.mkdir("e", 0o755).unwrap();
    assert_eq!(fs.stat_file("/").unwrap().nlink, 4);

    fs.rename_replace("d", "e").unwrap();

    assert_eq!(fs.stat_file("/").unwrap().nlink, 3);
    assert_eq!(fs.stat_file("d"), Err(FsError::ENOENT));
    assert_clean(&mut fs);
}

#[test]
fn rename_replace_type_and_emptiness_errors_change_nothing() {
    let mut fs = setup("rr_errors");
    fs.mkdir("d", 0o755).unwrap();
    fs.mkdir("full", 0o755).unwrap();
    fs.create_file("full/x", 0o644).unwrap();
    fs.create_file("f", 0o644).unwrap();
    let counters_before = counters(&fs);
    let root_before = fs.ls("/").unwrap();

    assert_eq!(fs.rename_replace("d", "full"), Err(FsError::ENOTEMPTY));
    assert_eq!(fs.rename_replace("f", "d"), Err(FsError::EISDIR));
    assert_eq!(fs.rename_replace("d", "f"), Err(FsError::ENOTDIR));
    assert_eq!(fs.rename_replace("d", "d/sub"), Err(FsError::EINVAL));
    assert_eq!(fs.rename_replace("d", "."), Err(FsError::EINVAL));

    assert_eq!(counters(&fs), counters_before);
    assert_eq!(fs.ls("/").unwrap(), root_before);
    assert_clean(&mut fs);
}

#[test]
fn rename_replace_cwd_victim_is_rejected_and_rights_are_checked() {
    let mut fs = setup("rr_cwd_rights");
    fs.mkdir("d", 0o755).unwrap();
    fs.mkdir("e", 0o755).unwrap();
    fs.cd("e").unwrap();
    assert_eq!(fs.rename_replace("/d", "/e"), Err(FsError::EINVAL));
    fs.cd("/").unwrap();

    fs.create_file("a", 0o644).unwrap();
    fs.create_file("b", 0o644).unwrap();
    fs.chmod("/", 0o755).unwrap();
    fs.set_user(USER);
    assert_eq!(fs.rename_replace("a", "b"), Err(FsError::EACCES));
    fs.set_user(ROOT_USER);
    assert_clean(&mut fs);
}

#[test]
fn rename_still_refuses_to_overwrite() {
    let mut fs = setup("rr_old_rename");
    fs.create_file("a", 0o644).unwrap();
    fs.create_file("b", 0o644).unwrap();
    assert_eq!(fs.rename("a", "b"), Err(FsError::EEXIST));
    assert_eq!(fs.move_file("a", "b"), Err(FsError::EEXIST));
}

#[test]
fn chmod_changes_mode_for_owner_and_root_only() {
    let mut fs = setup("chmod_basic");
    fs.chmod("/", 0o777).unwrap();
    fs.set_user(USER);
    fs.create_file("f", 0o600).unwrap();

    fs.chmod("f", 0o644).unwrap();
    assert_eq!(fs.stat_file("f").unwrap().mode, 0o644);
    assert_eq!(fs.chmod("f", 0o1000), Err(FsError::EINVAL));
    assert_eq!(fs.chmod("nope", 0o644), Err(FsError::ENOENT));

    fs.set_user(OTHER);
    assert_eq!(fs.chmod("f", 0o777), Err(FsError::EPERM));
    assert_eq!(fs.stat_file("f").unwrap().mode, 0o644);

    fs.set_user(ROOT_USER);
    fs.chmod("f", 0o400).unwrap();
    assert_eq!(fs.stat_file("f").unwrap().mode, 0o400);
    assert_clean(&mut fs);
}

#[test]
fn chmod_takes_effect_on_next_access_check() {
    let mut fs = setup("chmod_effect");
    fs.chmod("/", 0o777).unwrap();
    fs.set_user(USER);
    fs.create_file("f", 0o600).unwrap();
    fs.set_user(OTHER);
    assert_eq!(fs.open_fd("f", R), Err(FsError::EACCES));
    fs.set_user(USER);
    fs.chmod("f", 0o604).unwrap();
    fs.set_user(OTHER);
    let fd = fs.open_fd("f", R).unwrap();
    fs.close_fd(fd).unwrap();
}

#[test]
fn chown_is_root_only_and_changes_access_class() {
    let mut fs = setup("chown_basic");
    fs.chmod("/", 0o777).unwrap();
    fs.create_file("f", 0o600).unwrap();

    fs.chown("f", 1000, 1000).unwrap();
    let inode = fs.stat_file("f").unwrap();
    assert_eq!((inode.uid, inode.gid), (1000, 1000));

    fs.set_user(USER);
    assert_eq!(fs.chown("f", 2000, 2000), Err(FsError::EPERM));
    assert!(fs.open_fd("f", R).is_ok());
    fs.set_user(ROOT_USER);
    assert_eq!(fs.chown("nope", 1, 1), Err(FsError::ENOENT));
    assert_clean(&mut fs);
}

#[test]
fn utimes_sets_mtime_for_owner_and_root_only() {
    let mut fs = setup("utimes_basic");
    fs.chmod("/", 0o777).unwrap();
    fs.set_user(USER);
    fs.create_file("f", 0o644).unwrap();

    fs.utimes("f", 123_456).unwrap();
    assert_eq!(fs.stat_file("f").unwrap().mtime, 123_456);

    fs.set_user(OTHER);
    assert_eq!(fs.utimes("f", 1), Err(FsError::EPERM));
    assert_eq!(fs.stat_file("f").unwrap().mtime, 123_456);
    fs.set_user(ROOT_USER);
    fs.utimes("f", 7).unwrap();
    assert_eq!(fs.stat_file("f").unwrap().mtime, 7);
    assert_clean(&mut fs);
}

#[test]
fn readlink_returns_target_without_following_it() {
    let mut fs = setup("readlink_basic");
    fs.create_file("f", 0o644).unwrap();
    fs.symlink("/does/not/exist", "dangling").unwrap();
    fs.symlink("f", "to_f").unwrap();
    fs.symlink("to_f", "chain").unwrap();

    assert_eq!(fs.readlink("dangling").unwrap(), "/does/not/exist");
    assert_eq!(fs.readlink("chain").unwrap(), "to_f");
    assert_eq!(fs.readlink("f"), Err(FsError::EINVAL));
    assert_eq!(fs.readlink("/"), Err(FsError::EINVAL));
    assert_eq!(fs.readlink("nope"), Err(FsError::ENOENT));
    assert_clean(&mut fs);
}

#[test]
fn append_flag_writes_at_end_regardless_of_offset() {
    use file_system_project::fs::APPEND;
    let mut fs = setup("append_flag");
    fs.create_file("f", 0o644).unwrap();
    write_all(&mut fs, "f", b"hello");

    let fd = fs.open_fd("f", W | APPEND).unwrap();
    fs.seek_fd(fd, 0).unwrap();
    assert_eq!(fs.write_fd(fd, b" world").unwrap(), 6);
    fs.seek_fd(fd, 2).unwrap();
    assert_eq!(fs.write_fd(fd, b"!").unwrap(), 1);
    fs.close_fd(fd).unwrap();

    assert_eq!(fs.read("f", 0, 100).unwrap(), b"hello world!");
    assert_clean(&mut fs);
}

#[test]
fn append_flag_is_seen_by_two_descriptors_and_validated() {
    use file_system_project::fs::APPEND;
    let mut fs = setup("append_two_fds");
    fs.create_file("f", 0o644).unwrap();

    let a = fs.open_fd("f", W | APPEND).unwrap();
    let b = fs.open_fd("f", W | APPEND).unwrap();
    fs.write_fd(a, b"aa").unwrap();
    fs.write_fd(b, b"bb").unwrap();
    fs.write_fd(a, b"cc").unwrap();
    assert_eq!(fs.read("f", 0, 10).unwrap(), b"aabbcc");
    fs.close_fd(a).unwrap();
    fs.close_fd(b).unwrap();

    assert_eq!(fs.open_fd("f", R | APPEND), Err(FsError::EINVAL));
    assert_eq!(fs.open_fd("f", APPEND), Err(FsError::EINVAL));
    assert_eq!(fs.open_fd("f", W | 16), Err(FsError::EINVAL));
    assert_clean(&mut fs);
}

#[test]
fn file_in_triple_indirect_zone_roundtrips_and_is_freed() {
    use file_system_project::indirection::DOUBLE_INDIRECT_END;
    let mut fs = setup("triple_zone_file");
    fs.create_file("big", 0o644).unwrap();
    let free_before = fs.superblock.free_blocks;
    let offset = DOUBLE_INDIRECT_END as u64 * BLOCK_SIZE as u64 + 100;

    assert_eq!(fs.write("big", offset, b"hello").unwrap(), 5);

    let inode = fs.stat_file("big").unwrap();
    assert_ne!(inode.triple_indirect, 0);
    assert_eq!(inode.size, offset + 5);
    assert_eq!(fs.read("big", offset, 5).unwrap(), b"hello");
    assert_eq!(fs.read("big", 0, 8).unwrap(), vec![0u8; 8]);
    assert_eq!(fs.read("big", offset - 3, 8).unwrap(), b"\0\0\0hello");
    assert_eq!(fs.superblock.free_blocks, free_before - 4);
    assert_clean(&mut fs);

    fs.truncate("big", 0).unwrap();
    assert_eq!(fs.superblock.free_blocks, free_before);
    assert_eq!(fs.stat_file("big").unwrap().triple_indirect, 0);
    assert_clean(&mut fs);
}

#[test]
fn unlink_of_huge_sparse_file_is_fast_and_frees_everything() {
    use file_system_project::indirection::DOUBLE_INDIRECT_END;
    let mut fs = setup("triple_zone_unlink");
    let free_before = counters(&fs);
    fs.create_file("big", 0o644).unwrap();
    fs.write("big", 5, b"head").unwrap();
    fs.write("big", DOUBLE_INDIRECT_END as u64 * BLOCK_SIZE as u64 * 2, b"tail").unwrap();

    let started = std::time::Instant::now();
    fs.unlink("big").unwrap();
    assert!(started.elapsed().as_secs() < 10, "unlink sparse file took {:?}", started.elapsed());

    assert_eq!(counters(&fs), free_before);
    assert_clean(&mut fs);
}

#[test]
fn partial_truncate_of_sparse_file_keeps_head_and_zero_fills() {
    use file_system_project::indirection::DOUBLE_INDIRECT_END;
    let mut fs = setup("triple_zone_trunc");
    fs.create_file("f", 0o644).unwrap();
    fs.write("f", 0, b"head").unwrap();
    let far = DOUBLE_INDIRECT_END as u64 * BLOCK_SIZE as u64 + 10;
    fs.write("f", far, b"tail").unwrap();

    fs.truncate("f", 2 * BLOCK_SIZE as u64).unwrap();

    let inode = fs.stat_file("f").unwrap();
    assert_eq!(inode.size, 2 * BLOCK_SIZE as u64);
    assert_eq!(inode.triple_indirect, 0);
    assert_eq!(fs.read("f", 0, 4).unwrap(), b"head");
    assert_clean(&mut fs);
}

#[test]
fn max_file_size_is_about_4_tib_and_one_byte_more_is_efbig() {
    use file_system_project::indirection::MAX_BLOCKS;
    let mut fs = setup("max_file_size");
    fs.create_file("f", 0o644).unwrap();
    let max = MAX_BLOCKS as u64 * BLOCK_SIZE as u64;
    assert!(max > 4_000_000_000_000);

    assert_eq!(fs.write("f", max - 3, b"abc").unwrap(), 3);
    assert_eq!(fs.write("f", max - 3, b"abcd"), Err(FsError::EFBIG));
    assert_eq!(fs.write("f", max, b"x"), Err(FsError::EFBIG));
    assert_eq!(fs.read("f", max - 3, 10).unwrap(), b"abc");
    assert_clean(&mut fs);
    fs.unlink("f").unwrap();
    assert_clean(&mut fs);
}

/// Три відкриті й видалені файли a, b, c: у списку orphan вони стоять у порядку c → b → a.
/// Повертає ФС, дескриптори і id у порядку a, b, c.
fn three_orphans(name: &str) -> (Fs<FileDevice>, Vec<usize>, Vec<u32>) {
    let mut fs = setup(name);
    let mut fds = Vec::new();
    let mut ids = Vec::new();
    for name in ["a", "b", "c"] {
        fs.create_file(name, 0o644).unwrap();
        ids.push(fs.stat_file(name).unwrap().id);
        fds.push(fs.open_fd(name, R).unwrap());
    }
    for name in ["a", "b", "c"] {
        fs.unlink(name).unwrap();
    }
    (fs, fds, ids)
}

/// Inode списку orphan від голови до кінця.
fn orphan_chain(fs: &mut Fs<FileDevice>) -> Vec<u32> {
    let mut chain = Vec::new();
    let mut cur = fs.superblock.orphan_head;
    while cur != 0 && chain.len() < 10 {
        chain.push(cur);
        cur = inode_table::read(cur, &mut fs.device, &fs.superblock, &fs.pool).unwrap().orphan_next;
    }
    chain
}

#[test]
fn orphan_list_is_lifo() {
    let (mut fs, _fds, ids) = three_orphans("orphan_lifo");
    assert_eq!(orphan_chain(&mut fs), vec![ids[2], ids[1], ids[0]]);
    assert_clean(&mut fs);
}

#[test]
fn closing_the_middle_orphan_links_head_to_tail() {
    let (mut fs, fds, ids) = three_orphans("orphan_close_middle");
    fs.close_fd(fds[1]).unwrap();
    assert_eq!(orphan_chain(&mut fs), vec![ids[2], ids[0]]);
    assert_clean(&mut fs);
}

#[test]
fn closing_the_tail_orphan_ends_the_list_at_the_middle() {
    let (mut fs, fds, ids) = three_orphans("orphan_close_tail");
    fs.close_fd(fds[0]).unwrap();
    assert_eq!(orphan_chain(&mut fs), vec![ids[2], ids[1]]);
    assert_clean(&mut fs);
}

#[test]
fn closing_the_head_orphan_moves_the_head() {
    let (mut fs, fds, ids) = three_orphans("orphan_close_head");
    fs.close_fd(fds[2]).unwrap();
    assert_eq!(fs.superblock.orphan_head, ids[1]);
    assert_eq!(orphan_chain(&mut fs), vec![ids[1], ids[0]]);
    assert_clean(&mut fs);
}

#[test]
fn closing_every_orphan_empties_the_list() {
    let (mut fs, fds, _ids) = three_orphans("orphan_close_all");
    for fd in [fds[1], fds[0], fds[2]] {
        fs.close_fd(fd).unwrap();
    }
    assert_eq!(fs.superblock.orphan_head, 0);
    assert_clean(&mut fs);
}

#[test]
fn small_unlinked_closed_file_never_touches_orphan_list() {
    let mut fs = setup("orphan_not_used");
    fs.create_file("a", 0o644).unwrap();
    fs.write("a", 0, &vec![1u8; 3 * BLOCK_SIZE]).unwrap();
    let sb_before = fs.superblock.orphan_head;
    fs.unlink("a").unwrap();
    assert_eq!(fs.superblock.orphan_head, sb_before);
    assert_eq!(fs.superblock.orphan_head, 0);
    assert_clean(&mut fs);
}

#[test]
fn crash_with_open_unlinked_file_is_cleaned_at_mount() {
    let name = "orphan_crash_open";
    let mut fs = setup(name);
    let counters_empty = counters(&fs);
    fs.create_file("a", 0o644).unwrap();
    fs.write("a", 0, &vec![7u8; 20 * BLOCK_SIZE]).unwrap();
    let _fd = fs.open_fd("a", R).unwrap();
    fs.unlink("a").unwrap();
    assert_ne!(counters(&fs), counters_empty);
    drop(fs);

    let mut fs = remount(name).unwrap();
    assert_eq!(fs.superblock.orphan_head, 0);
    assert_eq!(counters(&fs), counters_empty);
    assert_eq!(fs.ls("").unwrap().len(), 2);
    assert_clean(&mut fs);
}

#[test]
fn crash_with_several_orphans_including_a_big_one_frees_all() {
    let name = "orphan_crash_many";
    let mut fs = setup(name);
    let counters_empty = counters(&fs);
    fs.mkdir("d", 0o755).unwrap();
    for (n, blocks) in [("small", 2usize), ("big", 150), ("mid", 30)] {
        let path = format!("d/{n}");
        fs.create_file(&path, 0o644).unwrap();
        fs.write(&path, 0, &vec![1u8; blocks * BLOCK_SIZE]).unwrap();
    }
    let _fds: Vec<usize> = ["small", "big", "mid"].iter().map(|n| fs.open_fd(&format!("d/{n}"), R).unwrap()).collect();
    for n in ["small", "big", "mid"] {
        fs.unlink(&format!("d/{n}")).unwrap();
    }
    fs.rmdir("d").unwrap();
    drop(fs);

    let mut fs = remount(name).unwrap();
    assert_eq!(fs.superblock.orphan_head, 0);
    assert_eq!(counters(&fs), counters_empty);
    assert_clean(&mut fs);
}

#[test]
fn mount_rejects_orphan_head_out_of_range() {
    assert_rejected("mount_bad_orphan_head", |sb| sb.orphan_head = sb.total_inodes + 1);
}

#[test]
fn rename_replace_over_open_file_puts_victim_on_orphan_list() {
    let name = "orphan_rename_victim";
    let mut fs = setup(name);
    let counters_empty = counters(&fs);
    fs.create_file("a", 0o644).unwrap();
    fs.create_file("b", 0o644).unwrap();
    let victim = fs.stat_file("b").unwrap().id;
    let _fd = fs.open_fd("b", R).unwrap();

    fs.rename_replace("a", "b").unwrap();
    assert_eq!(fs.superblock.orphan_head, victim);
    assert_clean(&mut fs);
    drop(fs);

    let mut fs = remount(name).unwrap();
    assert_eq!(fs.superblock.orphan_head, 0);
    assert_eq!(counters(&fs).0, counters_empty.0 - 1);
    assert_clean(&mut fs);
}
