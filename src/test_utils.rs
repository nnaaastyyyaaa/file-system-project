use std::{env::temp_dir, path::PathBuf, process::id};

use crate::{ alloc::alloc_inode, directory::add_entry, error::{FsError, FsResult}, file_system_check::fsck, fs::Fs, inode::{DIRECT_POINTERS, Inode, Type}, inode_table, mem::BufferPooll, mkfs::mkfs, raw_device::{BLOCK, BLOCK_SIZE, FileDevice, RawDevice}, superblock::{ROOT_INODE, Superblock}};
pub const MIB: u64 = 1024 * 1024;

pub fn new_pool() -> BufferPooll {
    BufferPooll::new()
}

pub struct FaultyDevice<D: RawDevice> {
    pub inner: D,
    pub ops_left: Option<usize>,
}

impl<D: RawDevice> FaultyDevice<D> {
    pub fn new(inner: D) -> Self { Self { inner, ops_left: None } }
    fn tick(&mut self) -> FsResult<()> {
        if let Some(n) = self.ops_left.as_mut() {
            if *n == 0 { return Err(FsError::CORRUPT); }
            *n -= 1;
        }
        Ok(())
    }
}

impl<D: RawDevice> RawDevice for FaultyDevice<D> {
    fn read(&mut self, n: u32, b: &mut BLOCK) -> FsResult<()> { self.inner.read(n, b) }
    fn write(&mut self, n: u32, b: &BLOCK) -> FsResult<()> { self.tick()?; self.inner.write(n, b) }
    fn write_data(&mut self, n: u32, b: &BLOCK) -> FsResult<()> { self.tick()?; self.inner.write_data(n, b) }
    fn sync(&mut self) -> FsResult<()> { self.tick()?; self.inner.sync() }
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
        double_indirect: 0 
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

    pub fn assert_clean<D: RawDevice>(fs: &mut Fs<D>) -> FsResult<()> {
     fsck(&mut fs.device, &mut fs.superblock, &fs.pool)?;
     Ok(())
    }