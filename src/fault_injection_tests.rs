use crate::{ error::FsError, fs::Fs, perm::W, raw_device::{BLOCK_SIZE, FileDevice}, test_utils::{CleanFs, CrashFs, Expect, FaultyDevice, MIB, TempImage, assert_clean, crash_sweep, new_pool, power_loss_sweep},};

const SIZE: u64 = 8 * MIB;
const REPLAY: usize = 4;

#[test]
fn sweep_mkdir() {
    let n = crash_sweep("fi_mkdir", SIZE,
        &|_fs: &mut CleanFs| {},
        &|fs: &mut CrashFs| fs.mkdir("/d", 0o755).map(|_| ()),
        Expect::Atomic, REPLAY);
    println!("mkdir: {n} точок");
}

#[test]
fn sweep_create_file() {
    crash_sweep("fi_create", SIZE,
        &|fs: &mut CleanFs| { fs.mkdir("/a", 0o755).unwrap(); },
        &|fs: &mut CrashFs| fs.create_file("/a/f", 0o644).map(|_| ()),
        Expect::Atomic, REPLAY);
}

#[test]
fn sweep_move_across_parents() {
    crash_sweep("fi_move", SIZE,
        &|fs: &mut CleanFs| {
            fs.mkdir("/a", 0o755).unwrap();
            fs.mkdir("/b", 0o755).unwrap();
            fs.mkdir("/a/x", 0o755).unwrap();
        },
        &|fs: &mut CrashFs| fs.move_file("/a/x", "/b/x"),
        Expect::Atomic, REPLAY);
}

#[test]
fn sweep_link_and_symlink() {
    let prep = |fs: &mut CleanFs| { fs.create_file("/f", 0o644).unwrap(); };
    crash_sweep("fi_link", SIZE, &prep,
        &|fs: &mut CrashFs| fs.link("/f", "/g"), Expect::Atomic, REPLAY);
    crash_sweep("fi_symlink", SIZE, &prep,
        &|fs: &mut CrashFs| fs.symlink("/f", "/s").map(|_| ()), Expect::Atomic, REPLAY);
}

#[test]
fn sweep_unlink_file_with_data() {
    crash_sweep("fi_unlink", SIZE,
        &|fs: &mut CleanFs| {
            fs.create_file("/f", 0o644).unwrap();
            let fd = fs.open_fd("/f", W).unwrap();
            fs.write_fd(fd, &vec![5u8; 3 * BLOCK_SIZE]).unwrap();
            fs.close_fd(fd).unwrap();
        },
        &|fs: &mut CrashFs| fs.unlink("/f"),
        Expect::Atomic, REPLAY);
}

#[test]
fn sweep_rmdir() {
    crash_sweep("fi_rmdir", SIZE,
        &|fs: &mut CleanFs| { fs.mkdir("/d", 0o755).unwrap(); },
        &|fs: &mut CrashFs| fs.rmdir("/d"),
        Expect::Atomic, REPLAY);
}

#[test]
fn sweep_append_to_new_blocks() {
    crash_sweep("fi_append", SIZE,
        &|fs: &mut CleanFs| { fs.create_file("/f", 0o644).unwrap(); },
        &|fs: &mut CrashFs| {
            let fd = fs.open_fd("/f", W)?;
            let data = vec![7u8; 20 * BLOCK_SIZE];
            if fs.write_fd(fd, &data)? != data.len() as u64 {
                return Err(FsError::FAULTYCRASH);
            }
            fs.close_fd(fd)
        },
        Expect::Atomic, REPLAY);
}

#[test]
fn sweep_write_two_chunks() {
    crash_sweep("fi_write2", SIZE,
        &|fs: &mut CleanFs| { fs.create_file("/f", 0o644).unwrap(); },
        &|fs: &mut CrashFs| {
            let fd = fs.open_fd("/f", W)?;
            let data = vec![7u8; 70 * BLOCK_SIZE];
            if fs.write_fd(fd, &data)? != data.len() as u64 {
                return Err(FsError::FAULTYCRASH);
            }
            fs.close_fd(fd)
        },
        Expect::Steps(&|fs: &mut CleanFs| {
            matches!(fs.stat_file("/f"), Ok(i) if i.size == (64 * BLOCK_SIZE) as u64)
        }),
        0);
}

#[test]
fn sweep_truncate_in_steps() {
    const ORIGINAL: u64 = (212 * BLOCK_SIZE) as u64;
    crash_sweep("fi_trunc", SIZE,
        &|fs: &mut CleanFs| {
            fs.create_file("/big", 0o644).unwrap();
            let fd = fs.open_fd("/big", W).unwrap();
            fs.write_fd(fd, &vec![1u8; ORIGINAL as usize]).unwrap();
            fs.close_fd(fd).unwrap();
        },
        &|fs: &mut CrashFs| fs.truncate("/big", 0),
        Expect::Steps(&|fs: &mut CleanFs| {
            matches!(fs.stat_file("/big"), Ok(i) if i.size > 0 && i.size < ORIGINAL)
        }),
        0);
}

#[test]
fn sweep_write_by_path_two_chunks() {
    crash_sweep("fi_write_path", SIZE,
        &|fs: &mut CleanFs| { fs.create_file("/f", 0o644).unwrap(); },
        &|fs: &mut CrashFs| {
            let data = vec![7u8; 70 * BLOCK_SIZE];
            if fs.write("/f", 0, &data)? != data.len() as u64 {
                return Err(FsError::FAULTYCRASH);
            }
            Ok(())
        },
        Expect::Steps(&|fs: &mut CleanFs| {
            matches!(fs.stat_file("/f"), Ok(i) if i.size == (64 * BLOCK_SIZE) as u64)
        }),
        0);
}

#[test]
fn sweep_rename_in_same_dir() {
    crash_sweep("fi_rename", SIZE,
        &|fs: &mut CleanFs| { fs.mkdir("/a", 0o755).unwrap(); },
        &|fs: &mut CrashFs| fs.rename("/a", "/b"),
        Expect::Atomic, REPLAY);
}

#[test]
fn sweep_rename_replace_file_with_data() {
    crash_sweep("fi_rename_replace_file", SIZE,
        &|fs: &mut CleanFs| {
            fs.create_file("/a", 0o644).unwrap();
            fs.create_file("/b", 0o644).unwrap();
            let fd = fs.open_fd("/b", W).unwrap();
            fs.write_fd(fd, &vec![5u8; 3 * BLOCK_SIZE]).unwrap();
            fs.close_fd(fd).unwrap();
        },
        &|fs: &mut CrashFs| fs.rename_replace("/a", "/b"),
        Expect::Atomic, REPLAY);
}

#[test]
fn sweep_rename_replace_dir_across_parents() {
    crash_sweep("fi_rename_replace_dir", SIZE,
        &|fs: &mut CleanFs| {
            fs.mkdir("/p", 0o755).unwrap();
            fs.mkdir("/q", 0o755).unwrap();
            fs.mkdir("/p/d", 0o755).unwrap();
            fs.mkdir("/q/e", 0o755).unwrap();
        },
        &|fs: &mut CrashFs| fs.rename_replace("/p/d", "/q/e"),
        Expect::Atomic, REPLAY);
}

#[test]
fn sweep_chmod() {
    crash_sweep("fi_chmod", SIZE,
        &|fs: &mut CleanFs| { fs.create_file("/f", 0o644).unwrap(); },
        &|fs: &mut CrashFs| fs.chmod("/f", 0o600),
        Expect::Atomic, REPLAY);
}

#[test]
fn sweep_chown() {
    crash_sweep("fi_chown", SIZE,
        &|fs: &mut CleanFs| { fs.create_file("/f", 0o644).unwrap(); },
        &|fs: &mut CrashFs| fs.chown("/f", 1000, 2000),
        Expect::Atomic, REPLAY);
}

#[test]
fn sweep_utimes() {
    crash_sweep("fi_utimes", SIZE,
        &|fs: &mut CleanFs| { fs.create_file("/f", 0o644).unwrap(); },
        &|fs: &mut CrashFs| fs.utimes("/f", 12_345),
        Expect::Atomic, REPLAY);
}

#[test]
fn power_loss_chown_and_utimes() {
    let prep = |fs: &mut CleanFs| { fs.create_file("/f", 0o644).unwrap(); };
    power_loss_sweep("pl_chown", SIZE, &prep, &|fs: &mut CrashFs| fs.chown("/f", 1000, 2000), Expect::Atomic);
    power_loss_sweep("pl_utimes", SIZE, &prep, &|fs: &mut CrashFs| fs.utimes("/f", 12_345), Expect::Atomic);
}

fn damage_for_repair(fs: &mut CleanFs) {
    use crate::{directory::remove_entry, inode_table};
    fs.mkdir("/d", 0o755).unwrap();
    fs.create_file("/d/lost", 0o644).unwrap();
    fs.write("/d/lost", 0, &vec![7u8; 3 * BLOCK_SIZE]).unwrap();
    fs.create_file("/d/f", 0o644).unwrap();
    fs.write("/d/f", 0, b"keep me").unwrap();

    let d = fs.stat_file("/d").unwrap().id;
    let mut dir = inode_table::read(d, &mut fs.device, &fs.superblock, &fs.pool).unwrap();
    remove_entry(&mut fs.device, &mut fs.superblock, &mut dir, &fs.pool, "lost").unwrap();

    let f = fs.stat_file("/d/f").unwrap().id;
    let mut inode = inode_table::read(f, &mut fs.device, &fs.superblock, &fs.pool).unwrap();
    inode.nlink = 3;
    inode_table::write(&inode, &mut fs.device, &fs.superblock, &fs.pool).unwrap();

    fs.superblock.free_blocks -= 5;
}

#[test]
fn interrupted_repair_is_finished_by_the_next_repair() {
    use crate::test_utils::{FixedClock, SWEEP_OP_MS, SWEEP_PREPARE_MS, snapshot, temp_image};
    use crate::{inode::{Type, set_test_clock}, perm::R};
    let name = "fi_repair";
    let _clock = FixedClock::new();
    let make = || -> FileDevice {
        set_test_clock(Some(SWEEP_PREPARE_MS));
        let dev = FileDevice::create(temp_image(name).to_str().unwrap(), SIZE).unwrap();
        let mut fs = Fs::format_fs(dev, new_pool(), None).unwrap();
        damage_for_repair(&mut fs);
        let dev = fs.unmount().unwrap();
        set_test_clock(Some(SWEEP_OP_MS));
        dev
    };

    fn check_dot_entries<D: crate::raw_device::RawDevice>(fs: &mut Fs<D>, dir: &str, parent: u32, n: usize) {
        let me = fs.stat_file(dir).unwrap().id;
        let entries = fs.ls(dir).unwrap();
        assert!(entries.contains(&(me, ".".to_string())), "n={n}: {dir} has no correct '.': {entries:?}");
        assert!(entries.contains(&(parent, "..".to_string())), "n={n}: {dir} has no correct '..': {entries:?}");
        for (_, child) in entries.iter().filter(|(_, c)| c != "." && c != "..") {
            let path = if dir == "/" { format!("/{child}") } else { format!("{dir}/{child}") };
            if fs.stat_file(&path).unwrap().inode_type == Type::Dir {
                check_dot_entries(fs, &path, me, n);
            }
        }
    }

    fn check_repaired<D: crate::raw_device::RawDevice>(fs: &mut Fs<D>, n: usize) {
        assert_clean(fs);
        assert_eq!(fs.read("/d/f", 0, 100).unwrap(), b"keep me", "n={n}");
        assert_eq!(fs.stat_file("/d/f").unwrap().nlink, 1, "n={n}");
        let lost = fs.ls("/lost+found").unwrap().into_iter()
            .filter(|(_, c)| c.starts_with('#'))
            .map(|(_, c)| format!("/lost+found/{c}"))
            .find(|p| fs.stat_file(p).unwrap().inode_type == Type::File)
            .unwrap_or_else(|| panic!("n={n}: the lost file is not in lost+found"));
        let fd = fs.open_fd(&lost, R).unwrap();
        let mut data = vec![0u8; 3 * BLOCK_SIZE];
        assert_eq!(fs.read_fd(fd, &mut data).unwrap(), (3 * BLOCK_SIZE) as u64, "n={n}");
        fs.close_fd(fd).unwrap();
        assert!(data.iter().all(|&b| b == 7), "n={n}: content of the lost file");
        check_dot_entries(fs, "/", 1, n);
        let again = fs.repair().unwrap();
        assert!(again.actions.is_empty(), "n={n}: repair after repair changed {:?}", again.actions);
    }

    let mut fs = Fs::mount(FaultyDevice::new(make()), new_pool()).unwrap();
    fs.device.inner.writes_done = 0;
    let report = fs.repair().unwrap();
    assert!(!report.actions.is_empty(), "the image must need a repair");
    let total = fs.device.inner.writes_done;
    assert!(total > 0, "repair must write something");
    check_repaired(&mut fs, usize::MAX);
    let after = snapshot(&mut fs);
    drop(fs);

    for n in 0..=total {
        let mut fs = Fs::mount(FaultyDevice::new(make()), new_pool()).unwrap();
        fs.device.inner.writes_done = 0;
        fs.device.inner.ops_left = Some(n);
        let first = fs.repair();
        let mut faulty = fs.device.inner;
        let crashed = faulty.crashed;
        faulty.power_on();

        let mut fs = Fs::mount(faulty.inner, new_pool()).unwrap_or_else(|e| panic!("n={n}: mount after a crash in repair: {e:?}"));
        if !crashed {
            assert!(first.is_ok(), "n={n}: no crash, yet repair returned {first:?}");
            assert_eq!(snapshot(&mut fs), after, "n={n}");
        }
        fs.repair().unwrap_or_else(|e| panic!("n={n}: second repair: {e:?}"));
        check_repaired(&mut fs, n);
    }
    let _ = std::fs::remove_file(temp_image(name));
}

#[test]
fn sweep_unlink_big_file_in_several_transactions() {
    crash_sweep("fi_unlink_big", 8 * MIB,
        &|fs: &mut CleanFs| {
            fs.create_file("/big", 0o644).unwrap();
            let fd = fs.open_fd("/big", W).unwrap();
            fs.write_fd(fd, &vec![9u8; 140 * BLOCK_SIZE]).unwrap();
            fs.close_fd(fd).unwrap();
        },
        &|fs: &mut CrashFs| fs.unlink("/big"),
        Expect::Atomic, 2);
}

#[test]
fn sweep_unlink_while_open_then_close() {
    crash_sweep("fi_unlink_open", SIZE,
        &|fs: &mut CleanFs| {
            fs.create_file("/f", 0o644).unwrap();
            let fd = fs.open_fd("/f", W).unwrap();
            fs.write_fd(fd, &vec![3u8; 5 * BLOCK_SIZE]).unwrap();
            fs.close_fd(fd).unwrap();
        },
        &|fs: &mut CrashFs| {
            let fd = fs.open_fd("/f", W)?;
            fs.unlink("/f")?;
            fs.close_fd(fd)
        },
        Expect::Atomic, REPLAY);
}

#[test]
fn power_loss_mkdir_and_create() {
    power_loss_sweep("pl_mkdir", SIZE, &|_fs: &mut CleanFs| {},
        &|fs: &mut CrashFs| fs.mkdir("/d", 0o755).map(|_| ()), Expect::Atomic);
    power_loss_sweep("pl_create", SIZE, &|fs: &mut CleanFs| { fs.mkdir("/a", 0o755).unwrap(); },
        &|fs: &mut CrashFs| fs.create_file("/a/f", 0o644).map(|_| ()), Expect::Atomic);
}

#[test]
fn power_loss_link_symlink_unlink() {
    let prep = |fs: &mut CleanFs| { fs.create_file("/f", 0o644).unwrap(); };
    power_loss_sweep("pl_link", SIZE, &prep, &|fs: &mut CrashFs| fs.link("/f", "/g"), Expect::Atomic);
    power_loss_sweep("pl_symlink", SIZE, &prep, &|fs: &mut CrashFs| fs.symlink("/f", "/s").map(|_| ()), Expect::Atomic);
    power_loss_sweep("pl_unlink", SIZE, &prep, &|fs: &mut CrashFs| fs.unlink("/f"), Expect::Atomic);
}

#[test]
fn power_loss_move_and_rename_replace() {
    power_loss_sweep("pl_move", SIZE,
        &|fs: &mut CleanFs| {
            fs.mkdir("/a", 0o755).unwrap();
            fs.mkdir("/b", 0o755).unwrap();
            fs.mkdir("/a/x", 0o755).unwrap();
        },
        &|fs: &mut CrashFs| fs.move_file("/a/x", "/b/x"), Expect::Atomic);
    power_loss_sweep("pl_rename_replace", SIZE,
        &|fs: &mut CleanFs| {
            fs.mkdir("/p", 0o755).unwrap();
            fs.mkdir("/q", 0o755).unwrap();
            fs.mkdir("/p/d", 0o755).unwrap();
            fs.mkdir("/q/e", 0o755).unwrap();
        },
        &|fs: &mut CrashFs| fs.rename_replace("/p/d", "/q/e"), Expect::Atomic);
}

#[test]
fn power_loss_inside_a_checkpoint_never_loses_committed_work() {
    const DIRS: usize = 64;
    for n in 0.. {
        let image = TempImage::new(&format!("pl_checkpoint_{n}"));
        {
            let dev = FileDevice::create(image.path(), SIZE).unwrap();
            let mut fs = Fs::format_fs(dev, new_pool(), None).unwrap();
            for i in 0..DIRS {
                fs.mkdir(&format!("/d{i}"), 0o755).unwrap();
            }
            fs.unmount().unwrap();
        }

        let dev = FaultyDevice::losing_unsynced(FileDevice::open(image.path()).unwrap());
        let mut fs = Fs::mount(dev, new_pool()).unwrap();
        for i in (0..DIRS).step_by(9) {
            fs.chmod(&format!("/d{i}"), 0o700).unwrap();
        }
        fs.device.inner.ops_left = Some(n);
        let res = fs.sync();
        let crashed = fs.device.inner.crashed;
        drop(fs);

        let mut fs = Fs::mount(FileDevice::open(image.path()).unwrap(), new_pool()).unwrap();
        for i in (0..DIRS).step_by(9) {
            assert_eq!(fs.stat_file(&format!("/d{i}")).unwrap().mode, 0o700, "n={n}: committed chmod of /d{i} was lost");
        }
        assert_clean(&mut fs);
        if !crashed {
            assert_eq!(res, Ok(()));
            break;
        }
    }
}
