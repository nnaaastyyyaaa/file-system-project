use std::{env::temp_dir, path::PathBuf, process::id};

use crate::{ alloc::alloc_inode, directory::add_entry, error::{FsError, FsResult}, file_system_check::fsck, fs::Fs, inode::{DIRECT_POINTERS, Inode, Type}, inode_table, journal::{fnv_init, fnv_update}, mem::BufferPooll, mkfs::mkfs, perm::R, raw_device::{BLOCK, BLOCK_SIZE, FileDevice, RawDevice}, superblock::{ROOT_INODE, Superblock}};
pub const MIB: u64 = 1024 * 1024;

pub fn new_pool() -> BufferPooll {
    BufferPooll::new()
}

pub struct FaultyDevice<D: RawDevice> {
    pub inner: D,
    pub ops_left: Option<usize>,
    pub crashed: bool, 
    pub writes_done: usize, 
}

impl<D: RawDevice> FaultyDevice<D> {
    pub fn new(inner: D) -> Self {
        Self { inner, ops_left: None, crashed: false, writes_done: 0 }
    }

    pub fn power_on(&mut self) {
        self.ops_left = None;
        self.crashed = false;
    }

    fn count_write(&mut self) -> FsResult<()> {
        if self.crashed {
            return Err(FsError::FAULTYCRASH);
        }
        if let Some(n) = self.ops_left.as_mut() {
            if *n == 0 {
                self.crashed = true;
                return Err(FsError::FAULTYCRASH);
            }
            *n -= 1;
        }
        self.writes_done += 1;
        Ok(())
    }
}

impl<D: RawDevice> RawDevice for FaultyDevice<D> {
    fn read(&mut self, n: u32, b: &mut BLOCK) -> FsResult<()> { self.inner.read(n, b) }
    fn write(&mut self, n: u32, b: &BLOCK) -> FsResult<()> { self.count_write()?; self.inner.write(n, b) }
    fn write_data(&mut self, n: u32, b: &BLOCK) -> FsResult<()> { self.count_write()?; self.inner.write_data(n, b) }
    fn sync(&mut self) -> FsResult<()> {
        if self.crashed { return Err(FsError::FAULTYCRASH); }
        self.inner.sync()
    }
    fn total_blocks(&self) -> u32 { self.inner.total_blocks() }
}

pub fn temp_image(name: &str) -> PathBuf{
    let mut buf = temp_dir();
    buf.push(format!("fs_{}_{}.img", name, id()));
    buf
}

pub fn full_image(name: &str, size: u64) -> (FileDevice, BufferPooll, Superblock){
    let image = temp_image(name);
    let mut file_device = FileDevice::create(image.to_str().unwrap(), size).unwrap();
    let pool = BufferPooll::new();
    let superblock = mkfs(&pool, &mut file_device, None).unwrap();

    (file_device, pool, superblock)
}

pub fn inode(id: u32) -> Inode
{
    let mut direct = [0u32; DIRECT_POINTERS];
    for n in 0..12{
        direct[n] = 100 + n as u32;
    }
    Inode { 
        id, 
        inode_type: Type::Symlink, 
        mode: 8, 
        uid: 1, 
        gid: 2, 
        size: 987, 
        nlink: 6, 
        mtime: 123456789, 
        ctime: 987654321, 
        direct, 
        single_indirect: 0, 
        double_indirect: 0,
        triple_indirect: 0,
        orphan_next: 0,
    }
}

    pub struct Tree {
       pub a: u32,
       pub b: u32,
       pub f: u32,
       pub g: u32,
       pub top: u32,
    }

    pub fn mk_node<D: RawDevice>(device: &mut D, pool: &BufferPooll, sb: &mut Superblock, parent: u32, name: &str, kind: Type,) -> u32 {
        let id = alloc_inode(sb, pool, device).unwrap();
        let mut inode = Inode::empty(id);
        inode.inode_type = kind;
        inode.nlink = 1;
        inode.mode = 0o755;
        inode_table::write(&inode, device, sb, pool).unwrap();

        if kind == Type::Dir {
            add_entry(device, sb, &mut inode, pool, id, ".").unwrap();
            add_entry(device, sb, &mut inode, pool, parent, "..").unwrap();
        }

        let mut p = inode_table::read(parent, device, sb, pool).unwrap();
        add_entry(device, sb, &mut p, pool, id, name).unwrap();
        id
    }

    pub fn setup(name: &str) -> (FileDevice, BufferPooll, Superblock, Tree) {
        let (mut device, pool, mut sb) = full_image(name, 4 * MIB);
        let top = mk_node(&mut device, &pool, &mut sb, ROOT_INODE, "top", Type::File);
        let a = mk_node(&mut device, &pool, &mut sb, ROOT_INODE, "a", Type::Dir);
        let g = mk_node(&mut device, &pool, &mut sb, a, "g", Type::File);
        let b = mk_node(&mut device, &pool, &mut sb, a, "b", Type::Dir);
        let f = mk_node(&mut device, &pool, &mut sb, b, "f", Type::File);
        assert_eq!(pool.in_use(), 0);
        (device, pool, sb, Tree { a, b, f, g, top })
    }

    pub fn mk_node_tree<D: RawDevice>(device: &mut D, pool: &BufferPooll, sb: &mut Superblock) -> Tree {
        let top = mk_node(device, &pool, sb, ROOT_INODE, "top", Type::File);
        let a = mk_node(device, &pool, sb, ROOT_INODE, "a", Type::Dir);
        let g = mk_node(device, &pool, sb, a, "g", Type::File);
        let b = mk_node(device, &pool, sb, a, "b", Type::Dir);
        let f = mk_node(device, &pool, sb, b, "f", Type::File);
        Tree { a, b, f, g, top }
    }

    pub fn filled(v: u8) -> BLOCK {
        [v; BLOCK_SIZE]
    }

    pub fn read_raw<D: RawDevice>(d: &mut D, n: u32) -> BLOCK {
        let mut b = [0u8; BLOCK_SIZE];
        d.read(n, &mut b).unwrap();
        b
    }

    pub fn assert_clean<D: RawDevice>(fs: &mut Fs<D>) {
        let problems = fsck(&mut fs.device, &mut fs.superblock, &fs.pool).unwrap();
        assert!(problems.is_empty(), "{:?}", problems);
        assert_eq!(fs.pool.in_use(), 0);
    }

    pub type CleanFs = Fs<FileDevice>;
    pub type CrashFs = Fs<FaultyDevice<FileDevice>>;

    pub fn snapshot<D: RawDevice>(fs: &mut Fs<D>) -> String {
        fn walk<D: RawDevice>(fs: &mut Fs<D>, dir: &str, out: &mut String) {
            let mut entries = fs.ls(dir).unwrap();
            entries.retain(|(_, n)| n != "." && n != "..");
            entries.sort_by(|a, b| a.1.cmp(&b.1));
            for (_, name) in entries {
                let path = if dir == "/" { format!("/{name}") } else { format!("{dir}/{name}") };
                let st = fs.stat_file(&path).unwrap();
                let mut sum = 0u64;
                if st.inode_type == Type::File {
                    let fd = fs.open_fd(&path, R).unwrap();
                    let mut data = vec![0u8; st.size as usize];
                    assert_eq!(fs.read_fd(fd, &mut data).unwrap(), st.size);
                    fs.close_fd(fd).unwrap();
                    sum = fnv_update(fnv_init(), &data);
                }
                out.push_str(&format!(
                    "{path} {:?} size={} nlink={} mode={:o} sum={sum:x}\n",
                    st.inode_type, st.size, st.nlink, st.mode
                ));
                if st.inode_type == Type::Dir {
                    walk(fs, &path, out);
                }
            }
        }
        let mut out = String::new();
        walk(fs, "/", &mut out);
        out.push_str(&format!("free_inodes={} free_blocks={}\n", fs.superblock.free_inodes, fs.superblock.free_blocks));
        out
    }

    pub enum Expect<'a> {
        Atomic,
        Steps(&'a dyn Fn(&mut CleanFs) -> bool),
    }

    pub fn crash_sweep(
        name: &str,
        image_size: u64,
        prepare: &dyn Fn(&mut CleanFs),
        op: &dyn Fn(&mut CrashFs) -> FsResult<()>,
        expect: Expect,
        replay_crashes: usize,
    ) -> usize {
        let make = || -> FileDevice {
            let dev = FileDevice::create(temp_image(name).to_str().unwrap(), image_size).unwrap();
            let mut fs = Fs::format_fs(dev, new_pool(), None).unwrap();
            prepare(&mut fs);
            fs.unmount().unwrap()
        };

        let mut fs = Fs::mount(FaultyDevice::new(make()), new_pool()).unwrap();
        let before = snapshot(&mut fs);
        fs.device.inner.writes_done = 0;
        op(&mut fs).expect("операція без збоїв має пройти");
        let total = fs.device.inner.writes_done;
        let after = snapshot(&mut fs);
        assert_ne!(before, after, "операція нічого не змінила — перебір безглуздий");
        assert!(total > 0 && total <= 2000, "total = {total}");
        drop(fs);

        let allowed = |st: &str, fs: &mut CleanFs| -> bool {
            st == before || st == after || match &expect {
                Expect::Steps(f) => f(fs),
                Expect::Atomic => false,
            }
        };

        for n in 0..=total {
            let mut fs = Fs::mount(FaultyDevice::new(make()), new_pool()).unwrap();
            fs.device.inner.writes_done = 0;
            fs.device.inner.ops_left = Some(n);
            let res = op(&mut fs);
            let crashed = fs.device.inner.crashed;

            let mut faulty = fs.device.inner;
            faulty.power_on();

            let crash_copy = temp_image(&format!("{name}_crash"));
            if replay_crashes > 0 && crashed {
                std::fs::copy(temp_image(name), &crash_copy).unwrap();
            }

            let mut fs2 = Fs::mount(faulty.inner, new_pool()).unwrap(); 
            let state = snapshot(&mut fs2);
            if !crashed {
                assert!(res.is_ok(), "n={n}: збою не було, а операція повернула {res:?}");
                assert_eq!(state, after, "n={n}");
            } else {
                assert!(allowed(&state, &mut fs2), "n={n}: недопустимий стан після збою:\n{state}");
            }
            assert_clean(&mut fs2);
            
            let mut fs3 = Fs::mount(fs2.device.inner, new_pool()).unwrap();
            assert_eq!(snapshot(&mut fs3), state, "n={n}: повторний mount змінив стан");
            assert_clean(&mut fs3);

            if replay_crashes > 0 && crashed {
                let scratch = temp_image(&format!("{name}_replay"));
                for k in 0..replay_crashes {
                    std::fs::copy(&crash_copy, &scratch).unwrap();
                    let mut f = FaultyDevice::new(FileDevice::open(scratch.to_str().unwrap()).unwrap());
                    f.ops_left = Some(k);
                    let _ = Fs::mount(f, new_pool());             
                    let mut fs4 = Fs::mount(FileDevice::open(scratch.to_str().unwrap()).unwrap(), new_pool()).unwrap();
                    let st = snapshot(&mut fs4);
                    assert!(allowed(&st, &mut fs4), "n={n}, k={k}: недопустимий стан після збою в replay:\n{st}");
                    assert_clean(&mut fs4);
                }
                let _ = std::fs::remove_file(&scratch);
                let _ = std::fs::remove_file(&crash_copy);
            }
        }
        let _ = std::fs::remove_file(temp_image(name));
        total + 1
    }