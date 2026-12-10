use file_system_project::{
    error::{FsError, Result},
    fs::Fs,
    mem::BufferPool,
    perm::W,
    raw_device::{Block, BLOCK_SIZE, FileDevice, RawDevice},
    test_utils::{MIB, TempImage, assert_clean, formatted_fs, snapshot},
};

struct FailOnce {
    inner: FileDevice,
    writes: u32,
    fail_write: Option<u32>,
}

impl RawDevice for FailOnce {
    fn read(&mut self, n: u32, b: &mut Block) -> Result<()> {
        self.inner.read(n, b)
    }
    fn write(&mut self, n: u32, b: &Block) -> Result<()> {
        self.writes += 1;
        if Some(self.writes) == self.fail_write {
            return Err(FsError::Io(std::io::ErrorKind::Other));
        }
        self.inner.write(n, b)
    }
    fn sync(&mut self) -> Result<()> {
        self.inner.sync()
    }
    fn total_blocks(&self) -> u32 {
        self.inner.total_blocks()
    }
}

fn assert_same_state(before: &str, now: &str, ctx: &str) {
    if before == now {
        return;
    }
    let gone: Vec<&str> = before.lines().filter(|l| !now.lines().any(|n| n == *l)).collect();
    let new: Vec<&str> = now.lines().filter(|l| !before.lines().any(|b| b == *l)).collect();
    panic!("{ctx} changed the image\n  was: {gone:#?}\n  now: {new:#?}");
}

type Op<D> = fn(&mut Fs<D>) -> Result<()>;

fn mutating_ops<D: RawDevice>() -> [(&'static str, Op<D>); 13] {
    [
        ("create_file", |fs| fs.create_file("/d/new", 0o644).map(|_| ())),
        ("mkdir", |fs| fs.mkdir("/d/newdir", 0o755).map(|_| ())),
        ("symlink", |fs| fs.symlink("/d/f", "/d/s").map(|_| ())),
        ("link", |fs| fs.link("/d/f", "/e/h")),
        ("unlink", |fs| fs.unlink("/d/f")),
        ("rmdir", |fs| fs.rmdir("/empty")),
        ("move_file", |fs| fs.move_file("/d/f", "/e/f")),
        ("rename_replace", |fs| fs.rename_replace("/d/f", "/d/v")),
        ("write", |fs| fs.write("/d/f", 0, b"changed").map(|_| ())),
        ("truncate", |fs| fs.truncate("/d/f", 1)),
        ("chmod", |fs| fs.chmod("/d/f", 0o600)),
        ("chown", |fs| fs.chown("/d/f", 5, 5)),
        ("utimes", |fs| fs.utimes("/d/f", 42)),
    ]
}

fn prepare<D: RawDevice>(fs: &mut Fs<D>) {
    fs.mkdir("/d", 0o755).unwrap();
    fs.mkdir("/e", 0o755).unwrap();
    fs.mkdir("/empty", 0o755).unwrap();
    fs.create_file("/d/f", 0o644).unwrap();
    fs.write("/d/f", 0, &vec![3u8; 2 * BLOCK_SIZE]).unwrap();
    fs.create_file("/d/v", 0o644).unwrap();
}

#[test]
fn every_mutating_operation_returns_erofs_after_a_failed_commit_and_changes_nothing() {
    let mut poisoned_at = None;
    for k in 1..200 {
        let image = TempImage::new(&format!("erofs_probe_{k}"));
        let inner = FileDevice::create(image.path(), 4 * MIB).unwrap();
        let mut fs = Fs::format_fs(FailOnce { inner, writes: 0, fail_write: None }, BufferPool::new(), None).unwrap();
        prepare(&mut fs);
        fs.device.inner.writes = 0;
        fs.device.inner.fail_write = Some(k);
        let res = fs.create_file("/trigger", 0o644);
        fs.device.inner.fail_write = None;
        if fs.device.poisoned {
            assert!(res.is_err(), "k={k}: a poisoned journal must report the failure");
            poisoned_at = Some(k);
            break;
        }
        if res.is_ok() {
            break;
        }
    }
    let k = poisoned_at.expect("some failing write of create must poison the journal");

    let image = TempImage::new("erofs_matrix");
    let inner = FileDevice::create(image.path(), 4 * MIB).unwrap();
    let mut fs = Fs::format_fs(FailOnce { inner, writes: 0, fail_write: None }, BufferPool::new(), None).unwrap();
    prepare(&mut fs);
    let before = snapshot(&mut fs);
    fs.device.inner.writes = 0;
    fs.device.inner.fail_write = Some(k);
    let _ = fs.create_file("/trigger", 0o644);
    fs.device.inner.fail_write = None;
    assert!(fs.device.poisoned);

    for (name, op) in mutating_ops::<FailOnce>() {
        assert_eq!(op(&mut fs), Err(FsError::EROFS), "{name}");
        assert_same_state(&before, &snapshot(&mut fs), name);
    }
    assert_eq!(fs.read("/d/f", 0, 3).unwrap(), vec![3u8; 3], "reads keep working");

    drop(fs);
    let mut fs = Fs::mount(FileDevice::open(image.path()).unwrap(), BufferPool::new()).unwrap();
    assert_clean(&mut fs);
    assert_same_state(&before, &snapshot(&mut fs), "remount after the failed create");
    assert!(fs.mkdir("/z", 0o755).is_ok(), "after remount the file system is writable again");
}

fn fill_disk(fs: &mut Fs<FileDevice>) {
    fs.create_file("/fill", 0o644).unwrap();
    let fd = fs.open_fd("/fill", W).unwrap();
    while fs.superblock.free_blocks > 0 {
        match fs.write_fd(fd, &[2u8; BLOCK_SIZE]) {
            Ok(_) => {}
            Err(FsError::ENOSPC) => break,
            Err(e) => panic!("filling the disk: {e:?}"),
        }
    }
    fs.close_fd(fd).unwrap();
    assert_eq!(fs.superblock.free_blocks, 0, "the disk must be full");
}

fn full_directory(fs: &mut Fs<FileDevice>) {
    fs.mkdir("/full", 0o755).unwrap();
    let per_block = BLOCK_SIZE / 64;
    for i in 0..per_block - 2 {
        fs.create_file(&format!("/full/n{i}"), 0o644).unwrap();
    }
    assert_eq!(fs.stat_file("/full").unwrap().size, BLOCK_SIZE as u64, "one full block of entries");
}

#[test]
fn operations_that_need_a_block_on_a_full_disk_return_enospc_and_change_nothing() {
    let (_image, mut fs) = formatted_fs("enospc_matrix", 4 * MIB);
    fs.mkdir("/src", 0o755).unwrap();
    fs.mkdir("/src/dir", 0o755).unwrap();
    fs.create_file("/src/f", 0o644).unwrap();
    fs.create_file("/victim", 0o644).unwrap();
    full_directory(&mut fs);
    fill_disk(&mut fs);
    let before = snapshot(&mut fs);

    let cases: [(&str, fn(&mut Fs<FileDevice>) -> Result<()>); 8] = [
        ("mkdir (needs a block for . and ..)", |fs| fs.mkdir("/newdir", 0o755).map(|_| ())),
        ("symlink (needs a block for the target)", |fs| fs.symlink("/src/f", "/s").map(|_| ())),
        ("create_file in a full directory", |fs| fs.create_file("/full/extra", 0o644).map(|_| ())),
        ("link into a full directory", |fs| fs.link("/src/f", "/full/extra")),
        ("move_file of a file into a full directory", |fs| fs.move_file("/src/f", "/full/extra")),
        ("move_file of a directory into a full directory", |fs| fs.move_file("/src/dir", "/full/extra")),
        ("rename_replace into a full directory", |fs| fs.rename_replace("/src/f", "/full/extra")),
        ("write past the end", |fs| fs.write("/victim", 0, b"x").map(|_| ())),
    ];
    for (name, op) in cases {
        assert_eq!(op(&mut fs), Err(FsError::ENOSPC), "{name}");
        assert_same_state(&before, &snapshot(&mut fs), name);
        assert_clean(&mut fs);
    }

    fs.rename_replace("/src/f", "/victim").unwrap();
    fs.unlink("/full/n0").unwrap();
    fs.link("/victim", "/full/again").unwrap();
    assert_clean(&mut fs);
}
