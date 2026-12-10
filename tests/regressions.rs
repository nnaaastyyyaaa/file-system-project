use std::sync::mpsc;
use std::thread;
use std::time::Duration;

use file_system_project::{
    error::{FsError, Result},
    file_system_check::fsck,
    fs::Fs,
    mem::BufferPool,
    perm::{R, W},
    raw_device::{Block, BLOCK_SIZE, FileDevice, RawDevice},
    test_utils::{MIB, TempImage, formatted_fs},
};

fn assert_fsck_clean<D: RawDevice>(fs: &mut Fs<D>) {
    let problems = fsck(&mut fs.device, &mut fs.superblock, &fs.pool).unwrap();
    assert!(problems.is_empty(), "{problems:?}");
}

fn within<T: Send + 'static>(limit: Duration, f: impl FnOnce() -> T + Send + 'static) -> T {
    let (tx, rx) = mpsc::channel();
    thread::spawn(move || {
        let _ = tx.send(f());
    });
    rx.recv_timeout(limit).expect("the operation did not finish in time (endless symlink loop?)")
}

fn follow(fs: &mut Fs<FileDevice>, path: &str) -> Result<u32> {
    let fd = fs.open_fd(path, R)?;
    let id = fs.opened_files[fd].unwrap().inode_id;
    fs.close_fd(fd)?;
    Ok(id)
}


#[test]
fn move_directory_into_a_tree_1002_levels_deep() {
    let (_image, mut fs) = formatted_fs("reg_move_deep", 16 * MIB);
    let mut deep = String::new();
    for _ in 0..1002 {
        deep.push_str("/d");
        fs.mkdir(&deep, 0o755).unwrap();
    }
    let moved = fs.mkdir("/m", 0o755).unwrap();

    assert_eq!(fs.move_file("/m", &format!("{deep}/m")), Ok(()));
    assert_eq!(fs.stat_file(&format!("{deep}/m")).map(|i| i.id), Ok(moved));
    assert_eq!(fs.move_file("/d", &format!("{deep}/x")), Err(FsError::EINVAL));
    assert_fsck_clean(&mut fs);
}

#[test]
fn write_that_fails_with_enospc_leaves_no_block_allocated() {
    let (_image, mut fs) = formatted_fs("reg_enospc_indirect", 4 * MIB);
    fs.create_file("/f", 0o644).unwrap();
    let fd = fs.open_fd("/f", R | W).unwrap();
    fs.write_fd(fd, &vec![1u8; 12 * BLOCK_SIZE]).unwrap();

    fs.create_file("/fill", 0o644).unwrap();
    let fill = fs.open_fd("/fill", W).unwrap();
    while fs.superblock.free_blocks > 1 {
        fs.write_fd(fill, &[2u8; BLOCK_SIZE]).unwrap();
    }

    assert_eq!(fs.write_fd(fd, &[7u8; 10]), Err(FsError::ENOSPC));
    let f = fs.stat_file("/f").unwrap();
    assert_eq!((f.size, f.single_indirect, fs.superblock.free_blocks), (12 * BLOCK_SIZE as u64, 0, 1));
}

#[test]
fn link_changes_ctime_and_keeps_mtime() {
    let (_image, mut fs) = formatted_fs("reg_link_times", 4 * MIB);
    fs.create_file("/f", 0o644).unwrap();
    let before = fs.stat_file("/f").unwrap();
    thread::sleep(Duration::from_millis(5));

    fs.link("/f", "/g").unwrap();

    let after = fs.stat_file("/f").unwrap();
    assert_eq!(after.mtime, before.mtime, "the content of /f did not change");
    assert!(after.ctime > before.ctime, "nlink changed, so ctime must change");
}

struct FailOnce {
    inner: FileDevice,
    writes: u32,
    reads: u32,
    fail_write: Option<u32>,
    fail_read: Option<u32>,
}

impl FailOnce {
    fn new(inner: FileDevice) -> Self {
        Self { inner, writes: 0, reads: 0, fail_write: None, fail_read: None }
    }

    fn arm(&mut self, write: Option<u32>, read: Option<u32>) {
        self.writes = 0;
        self.reads = 0;
        self.fail_write = write;
        self.fail_read = read;
    }
}

impl RawDevice for FailOnce {
    fn read(&mut self, n: u32, buff: &mut Block) -> Result<()> {
        self.reads += 1;
        if Some(self.reads) == self.fail_read {
            return Err(FsError::Io(std::io::ErrorKind::Other));
        }
        self.inner.read(n, buff)
    }

    fn write(&mut self, n: u32, buff: &Block) -> Result<()> {
        self.writes += 1;
        if Some(self.writes) == self.fail_write {
            return Err(FsError::Io(std::io::ErrorKind::Other));
        }
        self.inner.write(n, buff)
    }

    fn sync(&mut self) -> Result<()> {
        self.inner.sync()
    }

    fn total_blocks(&self) -> u32 {
        self.inner.total_blocks()
    }
}

fn fail_once_fs(image: &TempImage) -> Fs<FailOnce> {
    let inner = FileDevice::create(image.path(), 4 * MIB).unwrap();
    Fs::format_fs(FailOnce::new(inner), BufferPool::new(), None).unwrap()
}

#[test]
fn failed_truncate_never_gives_a_block_of_the_file_to_another_file() {
    for k in 1.. {
        let image = TempImage::new(&format!("reg_truncate_fault_{k}"));
        let mut fs = fail_once_fs(&image);
        fs.create_file("/f", 0o644).unwrap();
        fs.write("/f", 0, &[1u8; BLOCK_SIZE]).unwrap();

        fs.device.inner.arm(Some(k), None);
        let truncated = fs.truncate("/f", 0);
        fs.device.inner.arm(None, None);
        if truncated.is_ok() {
            break;
        }
        if fs.device.poisoned {
            assert_eq!(fs.create_file("/g", 0o644), Err(FsError::EROFS));
            continue;
        }

        fs.create_file("/g", 0o644).unwrap();
        fs.write("/g", 0, &[2u8; BLOCK_SIZE]).unwrap();
        let data = fs.read("/f", 0, BLOCK_SIZE).unwrap();
        assert!(data.iter().all(|&b| b == 1), "write {k} of truncate failed; /f shows the data of /g");
        assert_fsck_clean(&mut fs);
    }
}

type Op = fn(&mut Fs<FailOnce>) -> Result<()>;

fn prepare(fs: &mut Fs<FailOnce>) {
    fs.mkdir("/d", 0o755).unwrap();
    fs.mkdir("/e", 0o755).unwrap();
    fs.create_file("/d/f", 0o644).unwrap();
    fs.write("/d/f", 0, &vec![3u8; 20 * BLOCK_SIZE]).unwrap();
    fs.create_file("/d/v", 0o644).unwrap(); // жертва для rename_replace
}

#[test]
fn every_device_error_leaves_a_consistent_or_read_only_file_system() {
    let ops: [(&str, Op); 13] = [
        ("mkdir", |fs| fs.mkdir("/d/n", 0o755).map(|_| ())),
        ("create", |fs| fs.create_file("/d/g", 0o644).map(|_| ())),
        ("unlink", |fs| fs.unlink("/d/f")),
        ("write", |fs| fs.write("/d/f", 5 * BLOCK_SIZE as u64, &vec![9u8; 10 * BLOCK_SIZE]).map(|_| ())),
        // Запис, що розширює файл: виділяє нові блоки (саме тут жив Bug 6).
        ("extending write", |fs| fs.write("/d/f", 20 * BLOCK_SIZE as u64, &vec![7u8; 10 * BLOCK_SIZE]).map(|_| ())),
        ("truncate", |fs| fs.truncate("/d/f", 100)),
        ("link", |fs| fs.link("/d/f", "/e/h")),
        ("symlink", |fs| fs.symlink("/d/f", "/e/s").map(|_| ())),
        ("move", |fs| fs.move_file("/d", "/e/d2")),
        ("rmdir", |fs| fs.rmdir("/e")),
        ("rename_replace", |fs| fs.rename_replace("/d/f", "/d/v")),
        ("chown", |fs| fs.chown("/d/f", 5, 5)),
        ("utimes", |fs| fs.utimes("/d/f", 42)),
    ];

    let mut poisoned_cases = 0;
    for (name, op) in ops {
        for reads in [false, true] {
            for k in 1.. {
                let image = TempImage::new(&format!("reg_fault_{name}_{reads}_{k}"));
                let mut fs = fail_once_fs(&image);
                prepare(&mut fs);

                if reads { fs.device.inner.arm(None, Some(k)) } else { fs.device.inner.arm(Some(k), None) }
                let res = op(&mut fs);
                fs.device.inner.arm(None, None);
                let case = format!("{name}: failing {} {k}", if reads { "read" } else { "write" });
                if res.is_ok() {
                    // Ok теж треба перевірити: короткий запис колись повертав Ok
                    // і лишав блок без власника (Bug 6).
                    assert_fsck_clean(&mut fs);
                    break;
                }

                if !fs.device.poisoned {
                    assert_fsck_clean(&mut fs);
                    continue;
                }

                poisoned_cases += 1;
                assert!(fs.ls("/d").is_ok(), "{case}: reads must keep working");
                assert_eq!(fs.mkdir("/z", 0o755), Err(FsError::EROFS), "{case}");
                assert_eq!(fs.write("/d/f", 0, b"x"), Err(FsError::EROFS), "{case}");

                drop(fs);
                let device = FileDevice::open(image.path()).unwrap();
                let mut fs = Fs::mount(device, BufferPool::new()).unwrap();
                assert_fsck_clean(&mut fs);
                assert!(fs.mkdir("/z", 0o755).is_ok(), "{case}: after remount the fs is writable again");
            }
        }
    }
    assert!(poisoned_cases > 0, "the sweep must reach the commit record at least once");
}

#[test]
fn symlink_loop_through_a_subdirectory_gives_eloop() {
    let (image, mut fs) = formatted_fs("reg_eloop_subdir", 4 * MIB);
    fs.mkdir("/a", 0o755).unwrap();
    fs.symlink("/a/l", "/a/l").unwrap();

    let res = within(Duration::from_secs(10), move || {
        let res = fs.open_fd("/a/l", R);
        drop(image);
        res
    });
    assert_eq!(res, Err(FsError::ELOOP));
}

#[test]
fn chain_of_symlinks_inside_a_subdirectory_obeys_the_limit_of_40() {
    let (image, mut fs) = formatted_fs("reg_chain_subdir", 4 * MIB);
    fs.mkdir("/a", 0o755).unwrap();
    let target = fs.create_file("/a/t", 0o644).unwrap();
    for i in 0..=40 {
        let next = if i == 40 { "/a/t".to_string() } else { format!("/a/l{}", i + 1) };
        fs.symlink(&next, &format!("/a/l{i}")).unwrap();
    }

    let (forty, forty_one) = within(Duration::from_secs(10), move || {
        let forty = follow(&mut fs, "/a/l1");
        let forty_one = follow(&mut fs, "/a/l0");
        drop(image);
        (forty, forty_one)
    });
    assert_eq!(forty, Ok(target));
    assert_eq!(forty_one, Err(FsError::ELOOP));
}

#[test]
fn dotdot_after_a_symlink_goes_to_the_parent_of_the_target() {
    let (_image, mut fs) = formatted_fs("reg_dotdot_symlink", 4 * MIB);
    fs.mkdir("/a", 0o755).unwrap();
    fs.mkdir("/a/b", 0o755).unwrap();
    let in_a = fs.create_file("/a/f", 0o644).unwrap();
    let in_root = fs.create_file("/f", 0o644).unwrap();
    fs.symlink("/a/b", "/l").unwrap();

    assert_eq!(fs.stat_file("/l/../f").map(|i| i.id), Ok(in_a));
    assert_ne!(in_a, in_root);
}

#[test]
fn relative_symlink_with_dotdot_is_resolved_from_the_links_directory() {
    let (_image, mut fs) = formatted_fs("reg_relative_dotdot", 4 * MIB);
    fs.mkdir("/a", 0o755).unwrap();
    fs.mkdir("/a/b", 0o755).unwrap();
    let target = fs.create_file("/a/f", 0o644).unwrap();
    fs.symlink("../f", "/a/b/up").unwrap();
    fs.symlink("b/up", "/a/via").unwrap();

    assert_eq!(follow(&mut fs, "/a/b/up"), Ok(target));
    assert_eq!(follow(&mut fs, "/a/via"), Ok(target));
    assert_eq!(fs.stat_file("/a/b/up/../x").map(|i| i.id), Err(FsError::ENOTDIR));
}

#[test]
fn trailing_slash_names_a_directory() {
    let (_image, mut fs) = formatted_fs("reg_trailing_slash", 4 * MIB);
    let top = fs.create_file("/top", 0o644).unwrap();
    let dir = fs.mkdir("/dir", 0o755).unwrap();
    fs.symlink("/top", "/to_file").unwrap();
    fs.symlink("/dir", "/to_dir").unwrap();

    assert_eq!(fs.stat_file("/top/").map(|i| i.id), Err(FsError::ENOTDIR));
    assert_eq!(fs.open_fd("/top/", R), Err(FsError::ENOTDIR));
    assert_eq!(fs.write("/top/", 0, b"x"), Err(FsError::ENOTDIR));
    assert_eq!(fs.truncate("/top/", 0), Err(FsError::ENOTDIR));
    assert_eq!(fs.unlink("/top/"), Err(FsError::ENOTDIR));
    assert_eq!(fs.link("/top/", "/l"), Err(FsError::ENOTDIR));
    assert_eq!(fs.move_file("/top/", "/m"), Err(FsError::ENOTDIR));
    assert_eq!(fs.move_file("/top", "/m/"), Err(FsError::ENOTDIR));
    assert_eq!(fs.stat_file("/to_file/").map(|i| i.id), Err(FsError::ENOTDIR));

    assert_eq!(fs.create_file("/n/", 0o644), Err(FsError::EINVAL));
    assert_eq!(fs.symlink("/top", "/s/"), Err(FsError::EINVAL));
    assert_eq!(fs.link("/top", "/l/"), Err(FsError::EINVAL));

    assert_eq!(fs.stat_file("/dir/").map(|i| i.id), Ok(dir));
    assert_eq!(fs.stat_file("/to_dir/").map(|i| i.id), Ok(dir));
    assert_eq!(fs.unlink("/dir/"), Err(FsError::EISDIR));
    assert_eq!(fs.ls("/dir/").map(|v| v.len()), Ok(2));

    assert_eq!(fs.stat_file("/top").map(|i| i.id), Ok(top));
    assert_eq!(fs.ls("/").unwrap().len(), 2 + 4);
    assert_fsck_clean(&mut fs);
}

#[test]
fn ls_lists_entries_in_slot_order_and_a_new_name_reuses_the_first_free_slot() {
    let (_image, mut fs) = formatted_fs("reg_ls_order", 4 * MIB);
    let c = fs.create_file("/c", 0o644).unwrap();
    fs.create_file("/a", 0o644).unwrap();
    let b = fs.create_file("/b", 0o644).unwrap();
    fs.unlink("/a").unwrap();
    let z = fs.create_file("/z", 0o644).unwrap();

    let names: Vec<(u32, String)> = fs.ls("/").unwrap().into_iter().skip(2).collect();
    assert_eq!(names, vec![(c, "c".to_string()), (z, "z".to_string()), (b, "b".to_string())]);
}

#[test]
fn rmdir_of_the_current_directory_is_rejected() {
    let (_image, mut fs) = formatted_fs("reg_rmdir_cwd", 4 * MIB);
    fs.mkdir("/d", 0o755).unwrap();
    fs.cd("/d").unwrap();
    assert_eq!(fs.rmdir("/d"), Err(FsError::EINVAL));
    fs.cd("/").unwrap();
    assert_eq!(fs.rmdir("/d"), Ok(()));
}

struct CountReads {
    inner: FileDevice,
    reads: u32,
}

impl RawDevice for CountReads {
    fn read(&mut self, n: u32, buff: &mut Block) -> Result<()> {
        self.reads += 1;
        self.inner.read(n, buff)
    }
    fn write(&mut self, n: u32, buff: &Block) -> Result<()> {
        self.inner.write(n, buff)
    }
    fn sync(&mut self) -> Result<()> {
        self.inner.sync()
    }
    fn total_blocks(&self) -> u32 {
        self.inner.total_blocks()
    }
}

#[test]
fn lookup_reads_each_directory_block_once() {
    let image = TempImage::new("reg_lookup_reads");
    let inner = FileDevice::create(image.path(), 16 * MIB).unwrap();
    let mut fs = Fs::format_fs(CountReads { inner, reads: 0 }, BufferPool::new(), None).unwrap();
    fs.mkdir("/d", 0o755).unwrap();
    for i in 0..1000 {
        fs.create_file(&format!("/d/f{i}"), 0o644).unwrap();
    }
    fs.sync().unwrap();

    fs.device.inner.reads = 0;
    assert!(fs.stat_file("/d/f999").is_ok());
    let reads = fs.device.inner.reads;
    println!("device reads for the lookup: {reads}");
    assert!(reads <= 40, "a lookup in a 16-block directory took {reads} device reads");
}

#[test]
fn failed_device_write_inside_multi_block_write_leaks_no_block() {
    let image = TempImage::new("reg_bug6_write");
    let mut fs = fail_once_fs(&image);
    fs.create_file("/f", 0o644).unwrap();
    let free_before = fs.superblock.free_blocks;

    fs.device.inner.arm(Some(3), None);
    let res = fs.write("/f", 3, &vec![9u8; 130 * BLOCK_SIZE]);
    fs.device.inner.arm(None, None);

    assert!(res.is_err(), "a device error must be reported, got {res:?}");
    assert_fsck_clean(&mut fs);
    fs.unlink("/f").unwrap();
    assert_fsck_clean(&mut fs);
    assert_eq!(fs.superblock.free_blocks, free_before, "blocks leaked");
}

#[test]
fn failed_device_read_inside_multi_block_write_leaves_a_clean_image() {
    let image = TempImage::new("reg_bug6_read");
    let mut fs = fail_once_fs(&image);
    fs.create_file("/f", 0o644).unwrap();

    fs.device.inner.arm(None, Some(8));
    let res = fs.write("/f", 3, &vec![9u8; 130 * BLOCK_SIZE]);
    fs.device.inner.arm(None, None);

    assert!(res.is_err(), "a device error must be reported, got {res:?}");
    assert_fsck_clean(&mut fs);
}

#[test]
fn mount_rejects_a_free_counter_larger_than_its_total() {
    use file_system_project::superblock::Superblock;
    for (name, field) in [("blocks", 0usize), ("inodes", 1)] {
        let image = TempImage::new(&format!("reg_counter_{name}"));
        let mut fs = Fs::format_fs(FileDevice::create(image.path(), 4 * MIB).unwrap(), BufferPool::new(), None).unwrap();
        fs.create_file("/f", 0o644).unwrap();
        fs.write("/f", 0, b"x").unwrap();
        let mut dev = fs.unmount().unwrap();

        let mut b = [0u8; BLOCK_SIZE];
        dev.read(0, &mut b).unwrap();
        let mut sb = Superblock::decode(&b).unwrap();
        if field == 0 { sb.free_blocks = u32::MAX } else { sb.free_inodes = u32::MAX }
        sb.encode(&mut b);
        dev.write(0, &b).unwrap();
        drop(dev);

        let res = Fs::mount(FileDevice::open(image.path()).unwrap(), BufferPool::new()).map(|_| ());
        assert_eq!(res, Err(FsError::CORRUPT), "free_{name} = u32::MAX");
    }
}

#[test]
fn create_and_lookup_in_a_large_directory_read_about_one_block_per_64_entries() {
    let image = TempImage::new("reg_large_dir_reads");
    let inner = FileDevice::create(image.path(), 32 * MIB).unwrap();
    let mut fs = Fs::format_fs(CountReads { inner, reads: 0 }, BufferPool::new(), Some(8192)).unwrap();
    fs.mkdir("/d", 0o755).unwrap();
    for i in 0..4000 {
        fs.create_file(&format!("/d/f{i}"), 0o644).unwrap();
    }
    fs.sync().unwrap();

    fs.device.inner.reads = 0;
    fs.create_file("/d/new", 0o644).unwrap();
    let create = fs.device.inner.reads;
    fs.sync().unwrap();

    fs.device.inner.reads = 0;
    assert!(fs.stat_file("/d/f3999").is_ok());
    let lookup = fs.device.inner.reads;

    println!("device reads: create {create}, lookup {lookup}");
    assert!(create <= 80, "create in a 63-block directory took {create} device reads");
    assert!(lookup <= 75, "lookup in a 63-block directory took {lookup} device reads");
}

#[test]
fn a_huge_directory_size_is_corrupt_instead_of_a_hang() {
    use file_system_project::superblock::Superblock;
    let image = TempImage::new("reg_huge_dir_size");
    let mut fs = Fs::format_fs(FileDevice::create(image.path(), 8 * MIB).unwrap(), BufferPool::new(), None).unwrap();
    fs.mkdir("/a", 0o755).unwrap();
    let mut dev = fs.unmount().unwrap();
    let mut b = [0u8; BLOCK_SIZE];
    dev.read(0, &mut b).unwrap();
    let sb = Superblock::decode(&b).unwrap();
    dev.read(sb.inode_table_start, &mut b).unwrap();
    b[22] = 172; // корінь — слот 0; байти 16..24 — розмір
    dev.write(sb.inode_table_start, &b).unwrap();
    drop(dev);

    let path = image.path().to_string();
    let (ls, create, checked, repaired) = within(Duration::from_secs(20), move || {
        let mut fs = Fs::mount(FileDevice::open(&path).unwrap(), BufferPool::new()).unwrap();
        let ls = fs.ls("/").map(|_| ());
        let create = fs.create_file("/zz", 0o644).map(|_| ());
        let checked = fsck(&mut fs.device, &mut fs.superblock, &fs.pool).map(|_| ());
        let repaired = fs.repair().map(|_| ());
        (ls, create, checked, repaired)
    });
    assert_eq!(ls, Err(FsError::CORRUPT));
    assert_eq!(create, Err(FsError::CORRUPT));
    println!("fsck: {checked:?}, repair: {repaired:?}");
}

#[test]
fn read_of_a_huge_length_on_a_sparse_file_is_enomem_instead_of_an_abort() {
    use file_system_project::fs::MAX_READ_LEN;
    let (_image, mut fs) = formatted_fs("reg_read_huge", 4 * MIB);
    fs.create_file("/f", 0o644).unwrap();
    fs.truncate("/f", 1 << 40).unwrap();

    assert_eq!(fs.read("/f", 0, usize::MAX / 2), Err(FsError::ENOMEM));
    assert_eq!(fs.read("/f", 0, MAX_READ_LEN + 1), Err(FsError::ENOMEM));
    // На межі й нижче — звичайне читання діри (нулі).
    assert_eq!(fs.read("/f", 0, MAX_READ_LEN).unwrap().len(), MAX_READ_LEN);
    assert_eq!(fs.read("/f", (1 << 40) - 3, 100).unwrap(), vec![0u8; 3]);
}
