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
