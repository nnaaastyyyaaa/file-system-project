use std::{env::temp_dir, ffi::c_int, path::PathBuf, process::id, sync::OnceLock};

use crate::{ alloc::alloc_inode, directory::add_entry, error::{FsError, Result}, file_system_check::fsck, fs::Fs, inode::{DIRECT_POINTERS, Inode, Type, set_test_clock}, inode_table, journal::{fnv_init, fnv_update}, mem::BufferPool, mkfs::mkfs, perm::R, raw_device::{Block, BLOCK_SIZE, FileDevice, RawDevice}, superblock::{ROOT_INODE, Superblock}};
pub const MIB: u64 = 1024 * 1024;

pub fn new_pool() -> BufferPool {
    BufferPool::new()
}
pub const CRASH: FsError = FsError::Io(std::io::ErrorKind::Other);

pub struct FaultyDevice<D: RawDevice> {
    pub inner: D,
    pub ops_left: Option<usize>,
    pub crashed: bool,
    pub writes_done: usize,
    pub lose_unsynced: bool,
    unsynced: Vec<(u32, Box<Block>)>,
    last_written: Option<u32>,
}

impl<D: RawDevice> FaultyDevice<D> {
    pub fn new(inner: D) -> Self {
        Self { inner, ops_left: None, crashed: false, writes_done: 0, lose_unsynced: false, unsynced: Vec::new(), last_written: None }
    }

    pub fn losing_unsynced(inner: D) -> Self {
        Self { lose_unsynced: true, ..Self::new(inner) }
    }

    fn remember_synced_contents(&mut self, n: u32) -> Result<()> {
        if !self.lose_unsynced {
            return Ok(());
        }
        if !self.unsynced.iter().any(|(b, _)| *b == n) {
            let mut old = Box::new([0u8; BLOCK_SIZE]);
            self.inner.read(n, &mut old)?;
            self.unsynced.push((n, old));
        }
        self.last_written = Some(n);
        Ok(())
    }

    fn lose_unsynced_writes(&mut self) {
        let keep = self.last_written.take();
        for (n, old) in self.unsynced.drain(..).rev() {
            if Some(n) != keep {
                let _ = self.inner.write(n, &old);
            }
        }
    }

    pub fn power_on(&mut self) {
        self.ops_left = None;
        self.crashed = false;
    }

    fn count_write(&mut self) -> Result<()> {
        if self.crashed {
            return Err(CRASH);
        }
        if let Some(n) = self.ops_left.as_mut() {
            if *n == 0 {
                self.crashed = true;
                if self.lose_unsynced {
                    self.lose_unsynced_writes();
                }
                return Err(CRASH);
            }
            *n -= 1;
        }
        self.writes_done += 1;
        Ok(())
    }
}

impl<D: RawDevice> RawDevice for FaultyDevice<D> {
    fn read(&mut self, n: u32, b: &mut Block) -> Result<()> { self.inner.read(n, b) }
    fn write(&mut self, n: u32, b: &Block) -> Result<()> {
        self.count_write()?;
        self.remember_synced_contents(n)?;
        self.inner.write(n, b)
    }
    fn write_data(&mut self, n: u32, b: &Block) -> Result<()> {
        self.count_write()?;
        self.remember_synced_contents(n)?;
        self.inner.write_data(n, b)
    }
    fn sync(&mut self) -> Result<()> {
        if self.lose_unsynced {
            self.count_write()?;
        } else if self.crashed {
            return Err(CRASH);
        }
        self.inner.sync()?;
        self.unsynced.clear();
        self.last_written = None;
        Ok(())
    }
    fn total_blocks(&self) -> u32 { self.inner.total_blocks() }
}

static IMAGE_DIR: OnceLock<PathBuf> = OnceLock::new();

unsafe extern "C" {
    fn atexit(callback: extern "C" fn()) -> c_int;
}

extern "C" fn remove_image_dir() {
    if let Some(dir) = IMAGE_DIR.get() {
        let _ = std::fs::remove_dir_all(dir);
    }
}

fn remove_stale_image_dirs() {
    let Ok(entries) = std::fs::read_dir(temp_dir()) else { return };
    for entry in entries.flatten() {
        let name = entry.file_name();
        let Some(pid) = name.to_str().and_then(|n| n.strip_prefix("fs_images_")) else { continue };
        let Ok(pid) = pid.parse::<u32>() else { continue };
        if pid != id() && !process_alive(pid) {
            let _ = std::fs::remove_dir_all(entry.path());
        }
    }
}
#[cfg(target_os = "linux")]
fn process_alive(pid: u32) -> bool {
    std::path::Path::new(&format!("/proc/{pid}")).exists()
}

#[cfg(not(target_os = "linux"))]
fn process_alive(_pid: u32) -> bool {
    true
}

fn image_dir() -> &'static PathBuf {
    IMAGE_DIR.get_or_init(|| {
        remove_stale_image_dirs();
        let dir = temp_dir().join(format!("fs_images_{}", id()));
        std::fs::create_dir_all(&dir).expect("cannot create the directory for test images");
        unsafe {
            atexit(remove_image_dir);
        }
        dir
    })
}

pub fn temp_image(name: &str) -> PathBuf{
    image_dir().join(format!("{name}.img"))
}

pub struct TempImage(pub PathBuf);

impl TempImage {
    pub fn new(name: &str) -> Self {
        Self(temp_image(name))
    }

    pub fn path(&self) -> &str {
        self.0.to_str().unwrap()
    }
}

impl Drop for TempImage {
    fn drop(&mut self) {
        let _ = std::fs::remove_file(&self.0);
    }
}

pub fn formatted_fs(name: &str, size: u64) -> (TempImage, Fs<FileDevice>) {
    let image = TempImage::new(name);
    let device = FileDevice::create(image.path(), size).unwrap();
    let fs = Fs::format_fs(device, BufferPool::new(), None).unwrap();
    (image, fs)
}
pub struct MemDevice {
    blocks: Vec<Block>,
}

impl MemDevice {
    pub fn new(total_blocks: u32) -> Self {
        Self { blocks: vec![[0u8; BLOCK_SIZE]; total_blocks as usize] }
    }
}

impl RawDevice for MemDevice {
    fn read(&mut self, n: u32, buff: &mut Block) -> Result<()> {
        let block = self.blocks.get(n as usize).ok_or(FsError::EINVAL)?;
        buff.copy_from_slice(block);
        Ok(())
    }
    fn write(&mut self, n: u32, buff: &Block) -> Result<()> {
        let block = self.blocks.get_mut(n as usize).ok_or(FsError::EINVAL)?;
        block.copy_from_slice(buff);
        Ok(())
    }
    fn sync(&mut self) -> Result<()> {
        Ok(())
    }
    fn total_blocks(&self) -> u32 {
        self.blocks.len() as u32
    }
}

pub fn mem_image(size: u64) -> (MemDevice, BufferPool, Superblock) {
    let mut device = MemDevice::new((size / BLOCK_SIZE as u64) as u32);
    let pool = BufferPool::new();
    let superblock = mkfs(&pool, &mut device, None).unwrap();
    (device, pool, superblock)
}

pub fn full_image(name: &str, size: u64) -> (FileDevice, BufferPool, Superblock){
    let image = temp_image(name);
    let mut file_device = FileDevice::create(image.to_str().unwrap(), size).unwrap();
    let pool = BufferPool::new();
    let superblock = mkfs(&pool, &mut file_device, None).unwrap();

    (file_device, pool, superblock)
}

pub fn inode(id: u32) -> Inode
{
    let mut direct = [0u32; DIRECT_POINTERS];
    for (n, slot) in direct.iter_mut().enumerate() {
        *slot = 100 + n as u32;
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

    pub fn mk_node<D: RawDevice>(device: &mut D, pool: &BufferPool, sb: &mut Superblock, parent: u32, name: &str, kind: Type,) -> u32 {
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

    pub fn setup(name: &str) -> (FileDevice, BufferPool, Superblock, Tree) {
        let (mut device, pool, mut sb) = full_image(name, 4 * MIB);
        let top = mk_node(&mut device, &pool, &mut sb, ROOT_INODE, "top", Type::File);
        let a = mk_node(&mut device, &pool, &mut sb, ROOT_INODE, "a", Type::Dir);
        let g = mk_node(&mut device, &pool, &mut sb, a, "g", Type::File);
        let b = mk_node(&mut device, &pool, &mut sb, a, "b", Type::Dir);
        let f = mk_node(&mut device, &pool, &mut sb, b, "f", Type::File);
        assert_eq!(pool.in_use(), 0);
        (device, pool, sb, Tree { a, b, f, g, top })
    }

    pub fn mk_node_tree<D: RawDevice>(device: &mut D, pool: &BufferPool, sb: &mut Superblock) -> Tree {
        let top = mk_node(device, pool, sb, ROOT_INODE, "top", Type::File);
        let a = mk_node(device, pool, sb, ROOT_INODE, "a", Type::Dir);
        let g = mk_node(device, pool, sb, a, "g", Type::File);
        let b = mk_node(device, pool, sb, a, "b", Type::Dir);
        let f = mk_node(device, pool, sb, b, "f", Type::File);
        Tree { a, b, f, g, top }
    }

    pub fn filled(v: u8) -> Block {
        [v; BLOCK_SIZE]
    }

    pub fn read_raw<D: RawDevice>(d: &mut D, n: u32) -> Block {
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
                    "{path} {:?} size={} nlink={} mode={:o} uid={} gid={} mtime={} ctime={} sum={sum:x}\n",
                    st.inode_type, st.size, st.nlink, st.mode, st.uid, st.gid, st.mtime, st.ctime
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

    pub const SWEEP_PREPARE_MS: u64 = 1_000;
    pub const SWEEP_OP_MS: u64 = 2_000;

    pub struct FixedClock;
    impl FixedClock {
        pub fn new() -> Self {
            set_test_clock(Some(SWEEP_PREPARE_MS));
            FixedClock
        }
    }
    impl Drop for FixedClock {
        fn drop(&mut self) {
            set_test_clock(None);
        }
    }

    pub enum Expect<'a> {
        Atomic,
        Steps(&'a dyn Fn(&mut CleanFs) -> bool),
    }

    pub fn crash_sweep(
        name: &str,
        image_size: u64,
        prepare: &dyn Fn(&mut CleanFs),
        op: &dyn Fn(&mut CrashFs) -> Result<()>,
        expect: Expect,
        replay_crashes: usize,
    ) -> usize {
        crash_sweep_with(name, image_size, prepare, op, expect, replay_crashes, false)
    }

    pub fn power_loss_sweep(
        name: &str,
        image_size: u64,
        prepare: &dyn Fn(&mut CleanFs),
        op: &dyn Fn(&mut CrashFs) -> Result<()>,
        expect: Expect,
    ) -> usize {
        crash_sweep_with(name, image_size, prepare, op, expect, 0, true)
    }

    fn crash_sweep_with(
        name: &str,
        image_size: u64,
        prepare: &dyn Fn(&mut CleanFs),
        op: &dyn Fn(&mut CrashFs) -> Result<()>,
        expect: Expect,
        replay_crashes: usize,
        lose_unsynced: bool,
    ) -> usize {
        let _clock = FixedClock::new();
        let make = || -> FileDevice {
            set_test_clock(Some(SWEEP_PREPARE_MS));
            let dev = FileDevice::create(temp_image(name).to_str().unwrap(), image_size).unwrap();
            let mut fs = Fs::format_fs(dev, new_pool(), None).unwrap();
            prepare(&mut fs);
            let dev = fs.unmount().unwrap();
            set_test_clock(Some(SWEEP_OP_MS));
            dev
        };

        let device = if lose_unsynced { FaultyDevice::losing_unsynced(make()) } else { FaultyDevice::new(make()) };
        let mut fs = Fs::mount(device, new_pool()).unwrap();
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
            let device = if lose_unsynced { FaultyDevice::losing_unsynced(make()) } else { FaultyDevice::new(make()) };
            let mut fs = Fs::mount(device, new_pool()).unwrap();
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