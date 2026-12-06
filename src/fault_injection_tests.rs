use crate::{ error::FsError, perm::W, raw_device::BLOCK_SIZE, test_utils::{CleanFs, CrashFs, Expect, MIB, crash_sweep},};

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
