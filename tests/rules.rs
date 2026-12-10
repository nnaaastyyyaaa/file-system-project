use file_system_project::{
    error::{FsError, Result},
    fs::Fs,
    mem::BufferPool,
    perm::CurrentUser,
    raw_device::{Block, FileDevice, RawDevice},
    test_utils::{MIB, TempImage, formatted_fs},
};

struct Recorder {
    inner: FileDevice,
    events: Vec<String>,
}

impl RawDevice for Recorder {
    fn read(&mut self, n: u32, b: &mut Block) -> Result<()> {
        self.inner.read(n, b)
    }
    fn write(&mut self, n: u32, b: &Block) -> Result<()> {
        self.events.push(format!("w{n}"));
        self.inner.write(n, b)
    }
    fn sync(&mut self) -> Result<()> {
        self.events.push("sync".into());
        self.inner.sync()
    }
    fn total_blocks(&self) -> u32 {
        self.inner.total_blocks()
    }
}

#[test]
fn commit_record_is_written_after_a_sync_of_the_block_copies_and_is_followed_by_one() {
    let image = TempImage::new("rule_commit_order");
    let dev = FileDevice::create(image.path(), 4 * MIB).unwrap();
    let mut fs = Fs::format_fs(Recorder { inner: dev, events: vec![] }, BufferPool::new(), None).unwrap();
    fs.device.inner.events.clear();

    fs.create_file("/f", 0o644).unwrap();

    let ev = &fs.device.inner.events;
    let n = ev.len();
    assert!(n >= 4, "{ev:?}");
    assert_eq!(ev[n - 1], "sync", "the commit record must be synced: {ev:?}");
    assert!(ev[n - 2].starts_with('w'), "the commit record: {ev:?}");
    assert_eq!(ev[n - 3], "sync", "block copies must be durable before the commit record: {ev:?}");
    assert!(ev[n - 4].starts_with('w'), "a block copy before the first sync: {ev:?}");
}

#[test]
fn image_after_every_operation_mounts_to_the_live_state_while_the_ring_wraps() {
    let image = TempImage::new("rule_ring_wrap");
    let copy = TempImage::new("rule_ring_wrap_copy");
    let dev = FileDevice::create(image.path(), 8 * MIB).unwrap();
    let mut fs = Fs::format_fs(dev, BufferPool::new(), None).unwrap();

    for i in 0..400 {
        if i % 3 == 2 {
            fs.unlink(&format!("/f{}", i - 2)).unwrap();
        } else {
            fs.create_file(&format!("/f{i}"), 0o644).unwrap();
        }
        let live = fs.ls("/").unwrap();

        std::fs::copy(image.path(), copy.path()).unwrap();
        let mut mounted = Fs::mount(FileDevice::open(copy.path()).unwrap(), BufferPool::new()).unwrap();
        assert_eq!(mounted.ls("/").unwrap(), live, "after operation {i}");
    }
}

#[test]
fn rename_replace_over_a_non_empty_directory_in_another_parent_is_enotempty() {
    let (_image, mut fs) = formatted_fs("rule_enotempty_other_parent", 4 * MIB);
    fs.mkdir("/p1", 0o755).unwrap();
    fs.mkdir("/p2", 0o755).unwrap();
    fs.mkdir("/p1/src", 0o755).unwrap();
    fs.mkdir("/p2/dst", 0o755).unwrap();
    fs.create_file("/p2/dst/f", 0o644).unwrap();

    assert_eq!(fs.rename_replace("/p1/src", "/p2/dst"), Err(FsError::ENOTEMPTY));
    assert!(fs.stat_file("/p2/dst/f").is_ok(), "the victim's content must survive");
    assert!(fs.stat_file("/p1/src").is_ok(), "the source must stay where it was");
}

#[test]
fn creating_an_existing_name_after_a_hole_in_the_directory_is_eexist() {
    let (_image, mut fs) = formatted_fs("rule_eexist_after_hole", 4 * MIB);
    fs.create_file("/a", 0o644).unwrap();
    fs.create_file("/b", 0o644).unwrap();
    fs.unlink("/a").unwrap(); // вільний слот перед "b"

    assert_eq!(fs.create_file("/b", 0o644), Err(FsError::EEXIST));
    assert_eq!(fs.mkdir("/b", 0o755), Err(FsError::EEXIST));
    assert_eq!(fs.symlink("/x", "/b"), Err(FsError::EEXIST));
}

#[test]
fn group_member_who_is_not_the_owner_cannot_chmod_or_utimes() {
    let (_image, mut fs) = formatted_fs("rule_group_not_owner", 4 * MIB);
    fs.create_file("/f", 0o666).unwrap();
    fs.chown("/f", 2000, 1000).unwrap();

    fs.set_user(CurrentUser { uid: 3000, gid: 1000 });
    assert_eq!(fs.chmod("/f", 0o600), Err(FsError::EPERM));
    assert_eq!(fs.utimes("/f", 5), Err(FsError::EPERM));

    fs.set_user(CurrentUser { uid: 2000, gid: 1 });
    assert_eq!(fs.chmod("/f", 0o600), Ok(()), "the owner may");
}

#[test]
fn a_name_of_59_bytes_works_and_60_bytes_is_enametoolong() {
    let (_image, mut fs) = formatted_fs("rule_name_len", 4 * MIB);
    let ok = format!("/{}", "a".repeat(59));
    let long = format!("/{}", "b".repeat(60));

    assert!(fs.create_file(&ok, 0o644).is_ok());
    assert!(fs.stat_file(&ok).is_ok());
    assert_eq!(fs.create_file(&long, 0o644), Err(FsError::ENAMETOOLONG));
}

#[test]
fn every_kind_of_move_keeps_the_link_counts_of_both_parents() {
    use file_system_project::file_system_check::fsck;

    type Move = fn(&mut Fs<FileDevice>) -> Result<()>;
    let cases: [(&str, Move, u32, u32, &str); 6] = [
        ("rename a directory in one parent", |fs| fs.move_file("/p1/d", "/p1/d2"), 4, 3, "/p1/d2/inner"),
        ("move a directory to another parent", |fs| fs.move_file("/p1/d", "/p2/d"), 3, 4, "/p2/d/inner"),
        ("replace an empty directory in one parent", |fs| fs.rename_replace("/p1/d", "/p1/e"), 3, 3, "/p1/e/inner"),
        ("replace an empty directory in another parent", |fs| fs.rename_replace("/p1/d", "/p2/x"), 3, 3, "/p2/x/inner"),
        ("replace a file in another parent", |fs| fs.rename_replace("/p1/f", "/p2/g"), 4, 3, "/p2/g"),
        ("rename a file in one parent", |fs| fs.move_file("/p1/f", "/p1/f2"), 4, 3, "/p1/f2"),
    ];

    for (i, (name, op, p1, p2, survivor)) in cases.into_iter().enumerate() {
        let (_image, mut fs) = formatted_fs(&format!("rule_move_nlink_{i}"), 4 * MIB);
        fs.mkdir("/p1", 0o755).unwrap();
        fs.mkdir("/p2", 0o755).unwrap();
        fs.mkdir("/p1/d", 0o755).unwrap();
        fs.create_file("/p1/d/inner", 0o644).unwrap();
        fs.mkdir("/p1/e", 0o755).unwrap();
        fs.mkdir("/p2/x", 0o755).unwrap();
        fs.create_file("/p1/f", 0o644).unwrap();
        fs.create_file("/p2/g", 0o644).unwrap();
        assert_eq!((fs.stat_file("/p1").unwrap().nlink, fs.stat_file("/p2").unwrap().nlink), (4, 3), "{name}: setup");

        op(&mut fs).unwrap();

        assert_eq!(fs.stat_file("/p1").unwrap().nlink, p1, "{name}: nlink of /p1");
        assert_eq!(fs.stat_file("/p2").unwrap().nlink, p2, "{name}: nlink of /p2");
        assert!(fs.stat_file(survivor).is_ok(), "{name}: {survivor} must exist");
        if let Some(dir) = survivor.strip_suffix("/inner") {
            let parent = &dir[..dir.rfind('/').unwrap()];
            let dotdot = fs.stat_file(&format!("{dir}/..")).unwrap().id;
            assert_eq!(dotdot, fs.stat_file(parent).unwrap().id, "{name}: .. of {dir}");
        }
        let problems = fsck(&mut fs.device, &mut fs.superblock, &fs.pool).unwrap();
        assert!(problems.is_empty(), "{name}: {problems:?}");
    }
}
