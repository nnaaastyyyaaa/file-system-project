use std::collections::HashSet;
use std::sync::atomic::{AtomicUsize, Ordering};

use crate::{
    file_system_check::fsck,
    fs::Fs,
    inode::Type,
    inode_table,
    mem::{BufferPool, MEMORY_BUDGET, POOL_BUFFERS},
    raw_device::FileDevice,
    test_utils::{MIB, temp_image},
};

const PATHS: [&str; 10] = [
    "/a", "/b", "/c", "/a/x", "/a/y", "/b/x", "/a/x/z", "/b/y", "/c/x", "/a/x/z/w",
];

#[derive(Debug, Clone)]
pub enum Op {
    Create(usize),
    Mkdir(usize),
    Write(usize, u64, usize, u8),
    Truncate(usize, u64),
    Unlink(usize),
    Rmdir(usize),
    Link(usize, usize),
    Symlink(usize, usize),
    Move(usize, usize),
}

fn apply(fs: &mut Fs<FileDevice>, op: &Op) -> Result<(), String> {
    match op {
        Op::Create(p) => { let _ = fs.create_file(PATHS[*p], 0o644); }
        Op::Mkdir(p) => { let _ = fs.mkdir(PATHS[*p], 0o755); }
        Op::Write(p, offset, len, byte) => {
            let data = vec![*byte; *len];
            if let Ok(n) = fs.write(PATHS[*p], *offset, &data) {
                if n == *len as u64 {
                    let back = fs.read(PATHS[*p], *offset, *len)
                        .map_err(|e| format!("read after write failed: {e:?}"))?;
                    if back != data {
                        return Err(format!("{}: прочитане не збігається з записаним", PATHS[*p]));
                    }
                }
            }
        }
        Op::Truncate(p, size) => { let _ = fs.truncate(PATHS[*p], *size); }
        Op::Unlink(p) => { let _ = fs.unlink(PATHS[*p]); }
        Op::Rmdir(p) => { let _ = fs.rmdir(PATHS[*p]); }
        Op::Link(a, b) => { let _ = fs.link(PATHS[*a], PATHS[*b]); }
        Op::Symlink(t, p) => { let _ = fs.symlink(PATHS[*t], PATHS[*p]); }
        Op::Move(a, b) => {
            let (old, new) = (PATHS[*a], PATHS[*b]);
            let dirs = real_dirs(fs)?;
            let parent_of_new = match new.rsplit_once('/') {
                Some(("", _)) | None => "/",
                Some((parent, _)) => parent,
            };
            let into_descendant = dirs.contains(old)
                && dirs.contains(parent_of_new)
                && new.starts_with(&format!("{old}/"));
            let res = fs.move_file(old, new);
            if res.is_ok() && into_descendant {
                return Err(format!("move {old} -> {new}: директорію переміщено у власного нащадка"));
            }
        }
    }
    Ok(())
}

fn real_dirs(fs: &mut Fs<FileDevice>) -> Result<HashSet<String>, String> {
    let mut found = HashSet::new();
    let mut stack = vec![("/".to_string(), crate::superblock::ROOT_INODE)];
    while let Some((path, id)) = stack.pop() {
        found.insert(path.clone());
        let entries = fs.ls(&path).map_err(|e| format!("ls {path}: {e:?}"))?;
        for (child, name) in entries {
            if name == "." || name == ".." { continue; }
            let inode = inode_table::read(child, &mut fs.device, &fs.superblock, &fs.pool)
                .map_err(|e| format!("read inode {child}: {e:?}"))?;
            if inode.inode_type == Type::Dir && child != id {
                let child_path = if path == "/" { format!("/{name}") } else { format!("{path}/{name}") };
                stack.push((child_path, child));
            }
        }
    }
    Ok(found)
}

fn walk(
    fs: &mut Fs<FileDevice>,
    path: &str,
    id: u32,
    parent: u32,
    seen: &mut HashSet<u32>,
) -> Result<(), String> {
    if !seen.insert(id) {
        return Err(format!("директорія {path} (inode {id}) досяжна двічі: цикл або hard link на директорію"));
    }
    let entries = fs.ls(path).map_err(|e| format!("ls {path}: {e:?}"))?;
    let mut subdirs = 0;
    for (child, name) in entries {
        if name == "." {
            if child != id { return Err(format!("{path}: '.' вказує на {child}, а не на {id}")); }
            continue;
        }
        if name == ".." {
            if child != parent { return Err(format!("{path}: '..' вказує на {child}, а не на {parent}")); }
            continue;
        }
        let inode = inode_table::read(child, &mut fs.device, &fs.superblock, &fs.pool)
            .map_err(|e| format!("read inode {child}: {e:?}"))?;
        if inode.inode_type == Type::Dir {
            subdirs += 1;
            let child_path = if path == "/" { format!("/{name}") } else { format!("{path}/{name}") };
            walk(fs, &child_path, child, id, seen)?;
        }
    }
    let dir = inode_table::read(id, &mut fs.device, &fs.superblock, &fs.pool)
        .map_err(|e| format!("read inode {id}: {e:?}"))?;
    if dir.nlink != 2 + subdirs {
        return Err(format!("{path}: nlink {} замість {}", dir.nlink, 2 + subdirs));
    }
    Ok(())
}

fn check_all(fs: &mut Fs<FileDevice>) -> Result<(), String> {
    let problems = fsck(&mut fs.device, &mut fs.superblock, &fs.pool).map_err(|e| format!("fsck: {e:?}"))?;
    if !problems.is_empty() {
        return Err(format!("fsck: {problems:?}"));
    }
    if fs.pool.in_use() != 0 {
        return Err(format!("у пулі лишилось {} буферів", fs.pool.in_use()));
    }
    if fs.pool.peak_in_use() > POOL_BUFFERS || fs.pool.allocated_bytes() != MEMORY_BUDGET {
        return Err("бюджет пам'яті порушено".to_string());
    }
    let root = crate::superblock::ROOT_INODE;
    walk(fs, "/", root, root, &mut HashSet::new())
}

static COUNTER: AtomicUsize = AtomicUsize::new(0);

pub fn run_sequence(ops: &[Op]) -> Result<(), String> {
    let name = format!("prop_{}", COUNTER.fetch_add(1, Ordering::Relaxed));
    let image = temp_image(&name);
    let path = image.to_str().unwrap();
    let device = FileDevice::create(path, 4 * MIB).map_err(|e| format!("{e:?}"))?;
    let mut fs = Fs::format_fs(device, BufferPool::new(), None).map_err(|e| format!("{e:?}"))?;
    check_all(&mut fs)?;

    for (i, op) in ops.iter().enumerate() {
        apply(&mut fs, op).map_err(|e| format!("крок {i} {op:?}: {e}"))?;
        check_all(&mut fs).map_err(|e| format!("після кроку {i} {op:?}: {e}"))?;
    }

    let device = fs.unmount().map_err(|e| format!("unmount: {e:?}"))?;
    let mut fs = Fs::mount(device, BufferPool::new()).map_err(|e| format!("mount: {e:?}"))?;
    check_all(&mut fs).map_err(|e| format!("після перемонтування: {e}"))?;
    let _ = std::fs::remove_file(image);
    Ok(())
}

mod with_proptest {
    use super::*;
    use proptest::prelude::*;

    fn path_idx() -> std::ops::Range<usize> {
        0..PATHS.len()
    }

    fn op_strategy() -> impl Strategy<Value = Op> {
        prop_oneof![
            2 => path_idx().prop_map(Op::Create),
            2 => path_idx().prop_map(Op::Mkdir),
            3 => (path_idx(), 0u64..1200 * 4096, 1usize..20000, any::<u8>())
                .prop_map(|(p, o, l, b)| Op::Write(p, o, l, b)),
            1 => (path_idx(), 0u64..300 * 4096).prop_map(|(p, s)| Op::Truncate(p, s)),
            2 => path_idx().prop_map(Op::Unlink),
            2 => path_idx().prop_map(Op::Rmdir),
            1 => (path_idx(), path_idx()).prop_map(|(a, b)| Op::Link(a, b)),
            1 => (path_idx(), path_idx()).prop_map(|(t, p)| Op::Symlink(t, p)),
            3 => (path_idx(), path_idx()).prop_map(|(a, b)| Op::Move(a, b)),
        ]
    }

    fn run_with_time_limit(ops: Vec<Op>) -> Result<(), String> {
        let limit = std::time::Duration::from_secs(10);
        let (tx, rx) = std::sync::mpsc::channel();
        std::thread::spawn(move || {
            let _ = tx.send(run_sequence(&ops));
        });
        match rx.recv_timeout(limit) {
            Ok(res) => res,
            Err(std::sync::mpsc::RecvTimeoutError::Timeout) => Err(format!("a case ran for more than {limit:?}")),
            Err(std::sync::mpsc::RecvTimeoutError::Disconnected) => Err("the case panicked".to_string()),
        }
    }

    proptest! {
        #![proptest_config(ProptestConfig { cases: 64, max_shrink_iters: 0, ..ProptestConfig::default() })]

        #[test]
        fn invariants_hold_after_every_operation(
            ops in proptest::collection::vec(op_strategy(), 1..40)
        ) {
            run_with_time_limit(ops).map_err(TestCaseError::fail)?;
        }
    }
}