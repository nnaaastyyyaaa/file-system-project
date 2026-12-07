use std::collections::HashMap;

use crate::{ alloc::{alloc_inode, free_inode}, directory::{self, add_entry, lookup, remove_entry, replace_in_entry}, error::{FsError, Result}, file_io::{read_file, truncate_file, write_file},indirection::last_allocated_block, inode::{Inode, Type, now_ms}, inode_table, journal::Journal, mem::BufferPool,  mkfs::mkfs, path::{resolve_full, resolve_parent}, perm::{CurrentUser, R, ROOT_USER, W, X, check_access}, raw_device::{BLOCK_SIZE, RawDevice}, superblock::{ROOT_INODE, Superblock},};

pub const MAX_OPEN_FILES: usize = 64;
pub const APPEND: u16 = 8;
const TRUNC_CHUNK_BLOCKS: u64 = 64;
const WRITE_CHUNK_BLOCKS: usize = 64;

#[derive(Debug, PartialEq, Copy, Clone)]
pub struct OpenedFile {
    pub inode_id: u32,
    pub offset: u64,
    pub flags: u16,
}

pub struct Fs<D: RawDevice> {
    pub device: Journal<D>,
    pub superblock: Superblock,
    pub pool: BufferPool,
    pub opened_files: Vec<Option<OpenedFile>>,
    pub opened_inodes: HashMap<u32, u32>,
    pub cwd: u32,
    pub current_user: CurrentUser,
}

impl<D: RawDevice> Fs<D> {
    pub fn format_fs(mut device: D, pool: BufferPool, inode_count: Option<u32>) -> Result<Self> {
        let mut superblock = mkfs(&pool, &mut device, inode_count)?;
        let mut journal = Journal::new(device, superblock.journal_start, superblock.journal_blocks, &pool)?;
        superblock.clean_unmount = 0;
        {
            let mut buff = pool.take()?;
            superblock.encode(&mut buff);
            journal.write(0, &buff)?;
        }
        journal.sync()?;
        Ok(Self {
            device: journal,
            superblock,
            pool,
            opened_files: Vec::new(),
            opened_inodes: HashMap::new(),
            cwd: ROOT_INODE,
            current_user: ROOT_USER,
        })
    }

    pub fn mount(mut device: D, pool: BufferPool) -> Result<Self> {
        let raw_superblock = {
            let mut buff = pool.take()?;
            device.read(0, &mut buff)?;
            let superblock = Superblock::decode(&buff)?;
            superblock.validate(device.total_blocks())?;
            superblock
        };

        let mut journal = Journal::new(device, raw_superblock.journal_start, raw_superblock.journal_blocks, &pool)?;

        if raw_superblock.clean_unmount == 0 {
            journal.replay(&pool)?;
        }

        let mut superblock = {
            let mut buff = pool.take()?;
            journal.read(0, &mut buff)?;
            let sb = Superblock::decode(&buff)?;
            sb.validate(journal.total_blocks())?;
            sb
        };

        superblock.clean_unmount = 0;
        {
            let mut buff = pool.take()?;
            superblock.encode(&mut buff);
            journal.write(0, &buff)?;
        }
        journal.sync()?;

        let mut fs = Self {
            device: journal,
            superblock,
            pool,
            opened_files: Vec::new(),
            opened_inodes: HashMap::new(),
            cwd: ROOT_INODE,
            current_user: ROOT_USER,
        };
        fs.recover_orphans()?;
        Ok(fs)
    }

    pub fn unmount(mut self) -> Result<D> {
        if self.device.poisoned {
            return Err(FsError::EROFS);
        }
        if self.opened_files.iter().any(|f| f.is_some()) || !self.opened_inodes.is_empty() {
            return Err(FsError::EINVAL);
        }
        if self.device.active {
            return Err(FsError::TXACTIVE);
        }

        self.superblock.clean_unmount = 1;
        {
            let mut buff = self.pool.take()?;
            self.superblock.encode(&mut buff);
            self.device.write(0, &buff)?;
        }
        self.device.sync()?;
        Ok(self.device.inner)
    }

    fn transaction_steps<T, F>(&mut self, body: F) -> Result<T>
    where F: FnOnce(&mut Self, &mut Superblock) -> Result<T>,
    {
        let mut checkpoint = self.superblock;
        self.device.begin()?;

        match body(self, &mut checkpoint) {
            Ok(value) => match self.device.commit(&self.pool) {
                Ok(()) => Ok(value),
                Err(e) => {
                    self.superblock = checkpoint;
                    Err(e)
                }
            },
            Err(e) => {
                let _ = self.device.abort();
                self.superblock = checkpoint;
                Err(e)
            }
        }
    }

    fn transaction<T, F>(&mut self, body: F) -> Result<T>
    where F: FnOnce(&mut Self) -> Result<T>,
    {
        self.transaction_steps(|fs, _| body(fs))
    }

    fn safe_point(&mut self, checkpoint: &mut Superblock) -> Result<()> {
        self.device.safe_point(&self.pool)?;
        *checkpoint = self.superblock;
        Ok(())
    }

    fn release_inode(&mut self, id: u32) -> Result<()> {
        inode_table::write(&Inode::empty(id), &mut self.device, &self.superblock, &self.pool)?;
        free_inode(&mut self.superblock, id, &self.pool, &mut self.device)
    }

    fn write_superblock(&mut self) -> Result<()> {
        let mut buff = self.pool.take()?;
        self.superblock.encode(&mut buff);
        self.device.write(0, &buff)
    }


    fn orphan_push(&mut self, inode: &mut Inode) -> Result<()> {
        inode.orphan_next = self.superblock.orphan_head;
        self.superblock.orphan_head = inode.id;
        inode_table::write(inode, &mut self.device, &self.superblock, &self.pool)?;
        self.write_superblock()
    }


    fn orphan_remove(&mut self, id: u32) -> Result<bool> {
        let node = inode_table::read(id, &mut self.device, &self.superblock, &self.pool)?;

        if self.superblock.orphan_head == id {
            self.superblock.orphan_head = node.orphan_next;
            self.write_superblock()?;
            return Ok(true);
        }

        let mut cur = self.superblock.orphan_head;
        for _ in 0..self.superblock.total_inodes {
            if cur == 0 {
                return Ok(false);
            }
            let mut prev = inode_table::read(cur, &mut self.device, &self.superblock, &self.pool)?;
            if prev.orphan_next == id {
                prev.orphan_next = node.orphan_next;
                inode_table::write(&prev, &mut self.device, &self.superblock, &self.pool)?;
                return Ok(true);
            }
            cur = prev.orphan_next;
        }
        Err(FsError::CORRUPT)
    }


    fn recover_orphans(&mut self) -> Result<()> {
        let mut guard = self.superblock.total_inodes;
        while self.superblock.orphan_head != 0 {
            if guard == 0 {
                return Err(FsError::CORRUPT);
            }
            guard -= 1;

            let id = self.superblock.orphan_head;
            let inode = inode_table::read(id, &mut self.device, &self.superblock, &self.pool)?;
            if inode.inode_type != Type::Free && inode.nlink == 0 {
                self.shrink_to(id, 0)?;
                self.transaction(|fs| {
                    fs.orphan_remove(id)?;
                    fs.release_inode(id)
                })?;
            } else {
                self.transaction(|fs| fs.orphan_remove(id).map(|_| ()))?;
            }
        }
        Ok(())
    }


    fn retire_in_tx(&mut self, inode: &mut Inode, reclaim: bool) -> Result<bool> {
        if reclaim && self.can_reclaim_in_tx(inode) {
            self.reclaim_in_tx(inode)?;
            return Ok(true);
        }
        if inode.nlink == 0 {
            self.orphan_push(inode)?;
        }
        Ok(false)
    }

    fn shrink_to(&mut self, id: u32, target: u64) -> Result<()> {
        self.transaction_steps(|fs, cp| {
            loop {
                let mut inode = inode_table::read(id, &mut fs.device, &fs.superblock, &fs.pool)?;
                let cur = inode.size;

                if cur < target {
                    return truncate_file(&mut fs.device, &fs.pool, &mut fs.superblock, &mut inode, target);
                }
                if cur == target {
                    return Ok(());
                }

                let bs = BLOCK_SIZE as u64;
                let data_end = match last_allocated_block(&mut fs.device, &fs.pool, &inode)? {
                    Some(last) => (last + 1) * bs,
                    None => 0,
                };
                let effective = cur.min(data_end);
                if effective <= target {
                    return truncate_file(&mut fs.device, &fs.pool, &mut fs.superblock, &mut inode, target);
                }
                let aligned = effective - effective % bs;
                let next = aligned.saturating_sub(TRUNC_CHUNK_BLOCKS * bs).max(target);
                truncate_file(&mut fs.device, &fs.pool, &mut fs.superblock, &mut inode, next)?;

                if next == target {
                    return Ok(());
                }
                fs.safe_point(cp)?;
            }
        })
    }

    fn maybe_free(&mut self, id: u32) -> Result<()> {
        let inode = inode_table::read(id, &mut self.device, &self.superblock, &self.pool)?;
        if inode.nlink != 0 || self.opened_inodes.contains_key(&id) {
            return Ok(());
        }
        self.shrink_to(id, 0)?;
        self.transaction(|fs| {
            fs.orphan_remove(id)?;
            fs.release_inode(id)
        })
    }

    fn check_path(path: &str) -> Result<()> {
        let last = path.trim_end_matches('/').rsplit('/').next().unwrap_or("");
        if last.is_empty() || last == "." || last == ".." {
            return Err(FsError::EINVAL);
        }
        Ok(())
    }

    pub fn set_user(&mut self, user: CurrentUser) {
        self.current_user = user;
    }

    pub fn create_file(&mut self, path: &str, mode: u16) -> Result<u32> {
        if mode & !0o777 != 0 {
            return Err(FsError::EINVAL);
        }
        if path.ends_with('/') {
            return Err(FsError::EINVAL);
        }

        self.transaction(|fs| {
            let (name, parent_id) = resolve_parent(&mut fs.device, &fs.pool, &mut fs.superblock, fs.cwd, &fs.current_user, path)?;
            let mut parent = inode_table::read(parent_id, &mut fs.device, &fs.superblock, &fs.pool)?;
            check_access(&parent, &fs.current_user, W | X)?;

            let inode_id = alloc_inode(&mut fs.superblock, &fs.pool, &mut fs.device)?;
            let now = now_ms();

            let mut inode = Inode::empty(inode_id);
            inode.nlink = 1;
            inode.inode_type = Type::File;
            inode.mode = mode;
            inode.uid = fs.current_user.uid;
            inode.gid = fs.current_user.gid;
            inode.mtime = now;
            inode.ctime = now;

            inode_table::write(&inode, &mut fs.device, &fs.superblock, &fs.pool)?;
            add_entry(&mut fs.device, &mut fs.superblock, &mut parent, &fs.pool, inode_id, &name)?;
            Ok(inode_id)
        })
    }

    pub fn stat_file(&mut self, path: &str) -> Result<Inode> {
        if path.ends_with('/') {
            let id = resolve_full(&mut self.device, &self.pool, &mut self.superblock, self.cwd, &self.current_user, path)?;
            return inode_table::read(id, &mut self.device, &self.superblock, &self.pool);
        }
        let (name, parent_id) = resolve_parent(&mut self.device, &self.pool, &mut self.superblock, self.cwd, &self.current_user, path)?;
        let mut parent = inode_table::read(parent_id, &mut self.device, &self.superblock, &self.pool)?;
        let id = lookup(&mut self.device, &mut self.superblock, &mut parent, &self.pool, &name)?;
        inode_table::read(id, &mut self.device, &self.superblock, &self.pool)
    }

    pub fn ls(&mut self, path: &str) -> Result<Vec<(u32, String)>> {
        let id = if path.is_empty() {
            self.cwd
        } else {
            resolve_full(&mut self.device, &self.pool, &mut self.superblock, self.cwd, &self.current_user, path)?
        };
        let mut dir = inode_table::read(id, &mut self.device, &self.superblock, &self.pool)?;

        if dir.inode_type != Type::Dir {
            return Err(FsError::ENOTDIR);
        }
        check_access(&dir, &self.current_user, R)?;

        directory::list(&mut self.device, &mut self.superblock, &mut dir, &self.pool)
    }

    pub fn link(&mut self, path1: &str, path2: &str) -> Result<()> {
        if path2.ends_with('/') {
            return Err(FsError::EINVAL);
        }

        self.transaction(|fs| {
            let (name2, parent2_id) = resolve_parent(&mut fs.device, &fs.pool, &mut fs.superblock, fs.cwd, &fs.current_user, path2)?;
            let mut parent2 = inode_table::read(parent2_id, &mut fs.device, &fs.superblock, &fs.pool)?;
            check_access(&parent2, &fs.current_user, W | X)?;

            let mut inode = fs.stat_file(path1)?;
            if inode.inode_type == Type::Dir {
                return Err(FsError::EPERM);
            }
            if inode.inode_type == Type::Free {
                return Err(FsError::CORRUPT);
            }

            inode.nlink = inode.nlink.checked_add(1).ok_or(FsError::CORRUPT)?;
            inode.ctime = now_ms();
            inode_table::write(&inode, &mut fs.device, &fs.superblock, &fs.pool)?;
            add_entry(&mut fs.device, &mut fs.superblock, &mut parent2, &fs.pool, inode.id, &name2)?;
            Ok(())
        })
    }

    fn can_reclaim_in_tx(&self, inode: &Inode) -> bool {
        inode.nlink == 0
            && !self.opened_inodes.contains_key(&inode.id)
            && inode.size <= TRUNC_CHUNK_BLOCKS * BLOCK_SIZE as u64
    }

    fn reclaim_in_tx(&mut self, inode: &mut Inode) -> Result<()> {
        truncate_file(&mut self.device, &self.pool, &mut self.superblock, inode, 0)?;
        self.release_inode(inode.id)
    }

    fn unlink_tx(&mut self, path: &str, reclaim: bool) -> Result<(u32, bool)> {
        self.transaction(|fs| {
            let (name, parent_id) = resolve_parent(&mut fs.device, &fs.pool, &mut fs.superblock, fs.cwd, &fs.current_user, path)?;
            let mut parent = inode_table::read(parent_id, &mut fs.device, &fs.superblock, &fs.pool)?;
            check_access(&parent, &fs.current_user, W | X)?;

            let id = lookup(&mut fs.device, &mut fs.superblock, &mut parent, &fs.pool, &name)?;
            let mut inode = inode_table::read(id, &mut fs.device, &fs.superblock, &fs.pool)?;
            if inode.inode_type == Type::Dir {
                return Err(FsError::EISDIR);
            }

            inode.nlink = inode.nlink.checked_sub(1).ok_or(FsError::CORRUPT)?;
            inode.ctime = now_ms();

            remove_entry(&mut fs.device, &mut fs.superblock, &mut parent, &fs.pool, &name)?;
            inode_table::write(&inode, &mut fs.device, &fs.superblock, &fs.pool)?;

            let freed = fs.retire_in_tx(&mut inode, reclaim)?;
            Ok((id, freed))
        })
    }

    pub fn unlink(&mut self, path: &str) -> Result<()> {
        if path.ends_with('/') {
            let inode = self.stat_file(path)?;
            return Err(if inode.inode_type == Type::Dir { FsError::EISDIR } else { FsError::ENOTDIR });
        }
        let (id, freed) = match self.unlink_tx(path, true) {
            Err(FsError::TXFULL) => self.unlink_tx(path, false)?,
            other => other?,
        };
        if !freed {
            self.maybe_free(id)?;
        }
        Ok(())
    }

    fn file_for_io(&mut self, path: &str, need: u16) -> Result<Inode> {
        let inode_id = resolve_full(&mut self.device, &self.pool, &mut self.superblock, self.cwd, &self.current_user, path)?;
        let inode = inode_table::read(inode_id, &mut self.device, &self.superblock, &self.pool)?;

        if inode.inode_type != Type::File && inode.inode_type != Type::Symlink {
            return Err(FsError::EISDIR);
        }
        check_access(&inode, &self.current_user, need)?;
        Ok(inode)
    }

    fn write_at(&mut self, inode_id: u32, offset: u64, buff: &[u8]) -> Result<u64> {
        offset.checked_add(buff.len() as u64).ok_or(FsError::EFBIG)?;

        let bs = BLOCK_SIZE as u64;
        let mut done = 0usize;

        while done < buff.len() {
            let off = offset + done as u64;
            let room = WRITE_CHUNK_BLOCKS * BLOCK_SIZE - (off % bs) as usize;
            let n = room.min(buff.len() - done);
            let part = &buff[done..done + n];

            let res = self.transaction(|fs| {
                let mut inode = inode_table::read(inode_id, &mut fs.device, &fs.superblock, &fs.pool)?;
                write_file(&mut fs.device, &fs.pool, &mut fs.superblock, &mut inode, off, part)
            });

            match res {
                Ok(w) => {
                    done += w as usize;
                    if w < n as u64 {
                        break;
                    }
                }
                Err(e) if done == 0 => return Err(e),
                Err(_) => break,
            }
        }
        Ok(done as u64)
    }

    pub fn write(&mut self, path: &str, offset: u64, data: &[u8]) -> Result<u64> {
        let inode = self.file_for_io(path, W)?;
        self.write_at(inode.id, offset, data)
    }

    pub fn read(&mut self, path: &str, offset: u64, length: usize) -> Result<Vec<u8>> {
        let mut inode = self.file_for_io(path, R)?;
        offset.checked_add(length as u64).ok_or(FsError::EFBIG)?;

        let available = inode.size.saturating_sub(offset);
        let n = (length as u64).min(available) as usize;
        if n == 0 {
            return Ok(Vec::new());
        }

        let mut out = vec![0u8; n];
        let read = read_file(&mut self.device, &self.pool, &mut self.superblock, &mut inode, offset, &mut out)?;
        out.truncate(read as usize);
        Ok(out)
    }

    pub fn rename(&mut self, old_path: &str, new_path: &str) -> Result<()> {
        self.move_file(old_path, new_path)
    }

    pub fn open_fd(&mut self, path: &str, flags: u16) -> Result<usize> {
        if flags & (R | W) == 0 || flags & !(R | W | APPEND) != 0 || (flags & APPEND != 0 && flags & W == 0) {
            return Err(FsError::EINVAL);
        }

        let inode = self.file_for_io(path, flags & (R | W))?;

        let fd = match self.opened_files.iter().position(|el| el.is_none()) {
            Some(fd) => fd,
            None => {
                if self.opened_files.len() >= MAX_OPEN_FILES {
                    return Err(FsError::ENOMEM);
                }
                self.opened_files.push(None);
                self.opened_files.len() - 1
            }
        };

        self.opened_files[fd] = Some(OpenedFile { inode_id: inode.id, offset: 0, flags });
        *self.opened_inodes.entry(inode.id).or_insert(0) += 1;
        Ok(fd)
    }

    pub fn close_fd(&mut self, fd: usize) -> Result<()> {
        let id = self.opened_files
            .get_mut(fd)
            .and_then(|slot| slot.take())
            .ok_or(FsError::EINVAL)?
            .inode_id;

        match self.opened_inodes.get_mut(&id) {
            Some(c) if *c > 1 => *c -= 1,
            Some(_) => { self.opened_inodes.remove(&id); }
            None => return Err(FsError::CORRUPT),
        }

        self.maybe_free(id)
    }

    pub fn seek_fd(&mut self, fd: usize, offset: u64) -> Result<()> {
        let file = self.opened_files
            .get_mut(fd)
            .and_then(|slot| slot.as_mut())
            .ok_or(FsError::EINVAL)?;
        file.offset = offset;
        Ok(())
    }

    pub fn write_fd(&mut self, fd: usize, buff: &[u8]) -> Result<u64> {
        let file = self.opened_files.get(fd).copied().flatten().ok_or(FsError::EINVAL)?;

        if file.flags & W == 0 {
            return Err(FsError::EACCES);
        }

        let start = if file.flags & APPEND != 0 {
            inode_table::read(file.inode_id, &mut self.device, &self.superblock, &self.pool)?.size
        } else {
            file.offset
        };
        let done = self.write_at(file.inode_id, start, buff)?;

        if let Some(Some(f)) = self.opened_files.get_mut(fd) {
            f.offset = start + done;
        }
        Ok(done)
    }

    pub fn read_fd(&mut self, fd: usize, buff: &mut [u8]) -> Result<u64> {
        let file = self.opened_files.get(fd).copied().flatten().ok_or(FsError::EINVAL)?;

        if file.flags & R == 0 {
            return Err(FsError::EACCES);
        }
        file.offset.checked_add(buff.len() as u64).ok_or(FsError::EFBIG)?;

        let mut inode = inode_table::read(file.inode_id, &mut self.device, &self.superblock, &self.pool)?;
        let read = read_file(&mut self.device, &self.pool, &mut self.superblock, &mut inode, file.offset, buff)?;

        if let Some(Some(f)) = self.opened_files.get_mut(fd) {
            f.offset += read;
        }
        Ok(read)
    }

    pub fn truncate(&mut self, path: &str, size: u64) -> Result<()> {
        let id = resolve_full(&mut self.device, &self.pool, &mut self.superblock, self.cwd, &self.current_user, path)?;
        let inode = inode_table::read(id, &mut self.device, &self.superblock, &self.pool)?;
        if inode.inode_type != Type::File {
            return Err(FsError::EISDIR);
        }
        check_access(&inode, &self.current_user, W)?;
        self.shrink_to(id, size)
    }

    pub fn symlink(&mut self, link: &str, path: &str) -> Result<u32> {
        if path.ends_with('/') {
            return Err(FsError::EINVAL);
        }
        let target = link.as_bytes();
        if target.len() > BLOCK_SIZE {
            return Err(FsError::ENAMETOOLONG);
        }
        if target.is_empty() {
            return Err(FsError::EINVAL);
        }

        self.transaction(|fs| {
            let (name, parent_id) = resolve_parent(&mut fs.device, &fs.pool, &mut fs.superblock, fs.cwd, &fs.current_user, path)?;
            let mut parent = inode_table::read(parent_id, &mut fs.device, &fs.superblock, &fs.pool)?;
            check_access(&parent, &fs.current_user, W | X)?;

            let new_id = alloc_inode(&mut fs.superblock, &fs.pool, &mut fs.device)?;
            let now = now_ms();

            let mut inode = Inode::empty(new_id);
            inode.inode_type = Type::Symlink;
            inode.mode = 0o777;
            inode.uid = fs.current_user.uid;
            inode.gid = fs.current_user.gid;
            inode.nlink = 1;
            inode.ctime = now;
            inode.mtime = now;
            inode_table::write(&inode, &mut fs.device, &fs.superblock, &fs.pool)?;

            let written = write_file(&mut fs.device, &fs.pool, &mut fs.superblock, &mut inode, 0, target)?;
            if written < target.len() as u64 {
                return Err(FsError::CORRUPT);
            }

            add_entry(&mut fs.device, &mut fs.superblock, &mut parent, &fs.pool, new_id, &name)?;
            Ok(new_id)
        })
    }

    pub fn mkdir(&mut self, path: &str, mode: u16) -> Result<u32> {
        if mode & !0o777 != 0 {
            return Err(FsError::EINVAL);
        }
        if path.is_empty() {
            return Err(FsError::EINVAL);
        }

        self.transaction(|fs| {
            let (name, parent_id) = resolve_parent(&mut fs.device, &fs.pool, &mut fs.superblock, fs.cwd, &fs.current_user, path)?;
            let mut parent = inode_table::read(parent_id, &mut fs.device, &fs.superblock, &fs.pool)?;
            check_access(&parent, &fs.current_user, W | X)?;

            match lookup(&mut fs.device, &mut fs.superblock, &mut parent, &fs.pool, &name) {
                Ok(_) => return Err(FsError::EEXIST),
                Err(FsError::ENOENT) => {}
                Err(e) => return Err(e),
            }

            let inode_id = alloc_inode(&mut fs.superblock, &fs.pool, &mut fs.device)?;
            let now = now_ms();

            let mut dir = Inode::empty(inode_id);
            dir.inode_type = Type::Dir;
            dir.mode = mode;
            dir.uid = fs.current_user.uid;
            dir.gid = fs.current_user.gid;
            dir.ctime = now;
            dir.mtime = now;
            dir.nlink = 2;
            inode_table::write(&dir, &mut fs.device, &fs.superblock, &fs.pool)?;

            add_entry(&mut fs.device, &mut fs.superblock, &mut dir, &fs.pool, inode_id, ".")?;
            add_entry(&mut fs.device, &mut fs.superblock, &mut dir, &fs.pool, parent_id, "..")?;

            parent.nlink = parent.nlink.checked_add(1).ok_or(FsError::CORRUPT)?;
            inode_table::write(&parent, &mut fs.device, &fs.superblock, &fs.pool)?;
            add_entry(&mut fs.device, &mut fs.superblock, &mut parent, &fs.pool, inode_id, &name)?;

            Ok(inode_id)
        })
    }

    fn rmdir_tx(&mut self, path: &str, reclaim: bool) -> Result<(u32, bool)> {
        self.transaction(|fs| {
            let (name, parent_id) = resolve_parent(&mut fs.device, &fs.pool, &mut fs.superblock, fs.cwd, &fs.current_user, path)?;
            let mut parent = inode_table::read(parent_id, &mut fs.device, &fs.superblock, &fs.pool)?;
            check_access(&parent, &fs.current_user, W | X)?;

            let id = lookup(&mut fs.device, &mut fs.superblock, &mut parent, &fs.pool, &name)?;
            let mut inode = inode_table::read(id, &mut fs.device, &fs.superblock, &fs.pool)?;
            if inode.inode_type != Type::Dir {
                return Err(FsError::ENOTDIR);
            }

            let not_empty = directory::list(&mut fs.device, &mut fs.superblock, &mut inode, &fs.pool)?
                .into_iter()
                .any(|(_, n)| n != "." && n != "..");
            if not_empty {
                return Err(FsError::ENOTEMPTY);
            }
            if fs.cwd == id {
                return Err(FsError::EINVAL);
            }
            remove_entry(&mut fs.device, &mut fs.superblock, &mut parent, &fs.pool, &name)?;
            inode.nlink = 0;
            inode_table::write(&inode, &mut fs.device, &fs.superblock, &fs.pool)?;

            parent.nlink = parent.nlink.checked_sub(1).ok_or(FsError::CORRUPT)?;
            inode_table::write(&parent, &mut fs.device, &fs.superblock, &fs.pool)?;

            let freed = fs.retire_in_tx(&mut inode, reclaim)?;
            Ok((id, freed))
        })
    }

    pub fn rmdir(&mut self, path: &str) -> Result<()> {
        Self::check_path(path)?;

        let (id, freed) = match self.rmdir_tx(path, true) {
            Err(FsError::TXFULL) => self.rmdir_tx(path, false)?,
            other => other?,
        };
        if !freed {
            self.maybe_free(id)?;
        }
        Ok(())
    }

    pub fn cd(&mut self, path: &str) -> Result<()> {
        let id = resolve_full(&mut self.device, &self.pool, &mut self.superblock, self.cwd, &self.current_user, path)?;
        let inode = inode_table::read(id, &mut self.device, &self.superblock, &self.pool)?;

        if inode.inode_type != Type::Dir {
            return Err(FsError::ENOTDIR);
        }
        check_access(&inode, &self.current_user, X)?;
        self.cwd = id;
        Ok(())
    }

    pub fn move_file(&mut self, old_path: &str, new_path: &str) -> Result<()> {
        self.move_tx(old_path, new_path, false, false).map(|_| ())
    }
    pub fn rename_replace(&mut self, old_path: &str, new_path: &str) -> Result<()> {
        let victim = match self.move_tx(old_path, new_path, true, true) {
            Err(FsError::TXFULL) => self.move_tx(old_path, new_path, true, false)?,
            other => other?,
        };
        if let Some((id, false)) = victim {
            self.maybe_free(id)?;
        }
        Ok(())
    }

    fn move_tx(&mut self, old_path: &str, new_path: &str, replace: bool, reclaim: bool) -> Result<Option<(u32, bool)>> {
        Self::check_path(old_path)?;
        Self::check_path(new_path)?;
        if old_path.ends_with('/') || new_path.ends_with('/') {
            let moved = self.stat_file(old_path.trim_end_matches('/'))?;
            if moved.inode_type != Type::Dir {
                return Err(FsError::ENOTDIR);
            }
        }

        self.transaction(|fs| {
            let (old_name, old_parent_id) = resolve_parent(&mut fs.device, &fs.pool, &mut fs.superblock, fs.cwd, &fs.current_user, old_path)?;
            let (new_name, new_parent_id) = resolve_parent(&mut fs.device, &fs.pool, &mut fs.superblock, fs.cwd, &fs.current_user, new_path)?;
            let same_parent = old_parent_id == new_parent_id;

            let mut old_parent = inode_table::read(old_parent_id, &mut fs.device, &fs.superblock, &fs.pool)?;
            check_access(&old_parent, &fs.current_user, W | X)?;

            let mut new_parent_own;
            if !same_parent {
                new_parent_own = Some(inode_table::read(new_parent_id, &mut fs.device, &fs.superblock, &fs.pool)?);
                check_access(new_parent_own.as_ref().unwrap(), &fs.current_user, W | X)?;
            } else {
                new_parent_own = None;
            }

            let old_id = lookup(&mut fs.device, &mut fs.superblock, &mut old_parent, &fs.pool, &old_name)?;
            let mut old_inode = inode_table::read(old_id, &mut fs.device, &fs.superblock, &fs.pool)?;
            let is_dir = old_inode.inode_type == Type::Dir;

            if is_dir {
                let mut cur = new_parent_id;
                let max_steps = fs.superblock.total_inodes;
                let mut steps = 0u32;
                loop {
                    if cur == old_id {
                        return Err(FsError::EINVAL);
                    }
                    if cur == ROOT_INODE {
                        break;
                    }
                    steps += 1;
                    if steps > max_steps {
                        return Err(FsError::CORRUPT);
                    }
                    let mut dir = inode_table::read(cur, &mut fs.device, &fs.superblock, &fs.pool)?;
                    cur = lookup(&mut fs.device, &mut fs.superblock, &mut dir, &fs.pool, "..")?;
                }
            }

            let mut victim: Option<Inode> = None;
            {
                let target_parent = match new_parent_own.as_mut() {
                    Some(p) => p,
                    None => &mut old_parent,
                };
                match lookup(&mut fs.device, &mut fs.superblock, target_parent, &fs.pool, &new_name) {
                    Ok(victim_id) => {
                        if !replace {
                            return Err(FsError::EEXIST);
                        }
                        if victim_id == old_id {
                            return Ok(None);
                        }
                        let mut v = inode_table::read(victim_id, &mut fs.device, &fs.superblock, &fs.pool)?;
                        let victim_is_dir = v.inode_type == Type::Dir;
                        if is_dir && !victim_is_dir {
                            return Err(FsError::ENOTDIR);
                        }
                        if !is_dir && victim_is_dir {
                            return Err(FsError::EISDIR);
                        }
                        if victim_is_dir {
                            if fs.cwd == victim_id {
                                return Err(FsError::EINVAL);
                            }
                            let not_empty = directory::list(&mut fs.device, &mut fs.superblock, &mut v, &fs.pool)?
                                .into_iter()
                                .any(|(_, n)| n != "." && n != "..");
                            if not_empty {
                                return Err(FsError::ENOTEMPTY);
                            }
                        }
                        victim = Some(v);
                    }
                    Err(FsError::ENOENT) => {}
                    Err(e) => return Err(e),
                }
            }

            {
                let target_parent = match new_parent_own.as_mut() {
                    Some(p) => p,
                    None => &mut old_parent,
                };
                if victim.is_some() {
                    replace_in_entry(&mut fs.device, &mut fs.superblock, target_parent, &fs.pool, &new_name, old_id)?;
                } else {
                    add_entry(&mut fs.device, &mut fs.superblock, target_parent, &fs.pool, old_id, &new_name)?;
                }
            }
            remove_entry(&mut fs.device, &mut fs.superblock, &mut old_parent, &fs.pool, &old_name)?;

            let moved_dir_across = is_dir && !same_parent;
            let victim_is_dir = matches!(&victim, Some(v) if v.inode_type == Type::Dir);

            if moved_dir_across {
                replace_in_entry(&mut fs.device, &mut fs.superblock, &mut old_inode, &fs.pool, "..", new_parent_id)?;
            }

            if same_parent {
                if victim_is_dir {
                    old_parent.nlink = old_parent.nlink.checked_sub(1).ok_or(FsError::CORRUPT)?;
                    inode_table::write(&old_parent, &mut fs.device, &fs.superblock, &fs.pool)?;
                }
            } else {
                if moved_dir_across {
                    old_parent.nlink = old_parent.nlink.checked_sub(1).ok_or(FsError::CORRUPT)?;
                    inode_table::write(&old_parent, &mut fs.device, &fs.superblock, &fs.pool)?;
                }
                if let Some(p) = new_parent_own.as_mut() {
                    let mut changed = false;
                    if moved_dir_across {
                        p.nlink = p.nlink.checked_add(1).ok_or(FsError::CORRUPT)?;
                        changed = true;
                    }
                    if victim_is_dir {
                        p.nlink = p.nlink.checked_sub(1).ok_or(FsError::CORRUPT)?;
                        changed = true;
                    }
                    if changed {
                        inode_table::write(p, &mut fs.device, &fs.superblock, &fs.pool)?;
                    }
                }
            }

            let now = now_ms();
            old_inode.ctime = now;
            old_inode.mtime = now;
            inode_table::write(&old_inode, &mut fs.device, &fs.superblock, &fs.pool)?;

            let mut result = None;
            if let Some(mut v) = victim {
                v.nlink = if victim_is_dir { 0 } else { v.nlink.checked_sub(1).ok_or(FsError::CORRUPT)? };
                v.ctime = now;
                inode_table::write(&v, &mut fs.device, &fs.superblock, &fs.pool)?;
                let freed = fs.retire_in_tx(&mut v, reclaim)?;
                result = Some((v.id, freed));
            }
            Ok(result)
        })
    }

    pub fn sync(&mut self) -> Result<()> {
        self.device.checkpoint()
    }

    pub fn repair(&mut self) -> Result<crate::repair::RepairReport> {
        if self.device.poisoned {
            return Err(FsError::EROFS);
        }
        if self.device.active {
            return Err(FsError::TXACTIVE);
        }
        crate::repair::repair(&mut self.device, &mut self.superblock, &self.pool)
    }

    fn require_owner(&self, inode: &Inode) -> Result<()> {
        if self.current_user.uid == ROOT_USER.uid || self.current_user.uid == inode.uid {
            Ok(())
        } else {
            Err(FsError::EPERM)
        }
    }

    pub fn chmod(&mut self, path: &str, mode: u16) -> Result<()> {
        if mode & !0o777 != 0 {
            return Err(FsError::EINVAL);
        }
        self.transaction(|fs| {
            let id = resolve_full(&mut fs.device, &fs.pool, &mut fs.superblock, fs.cwd, &fs.current_user, path)?;
            let mut inode = inode_table::read(id, &mut fs.device, &fs.superblock, &fs.pool)?;
            fs.require_owner(&inode)?;
            inode.mode = mode;
            inode.ctime = now_ms();
            inode_table::write(&inode, &mut fs.device, &fs.superblock, &fs.pool)
        })
    }

    pub fn chown(&mut self, path: &str, uid: u32, gid: u32) -> Result<()> {
        if self.current_user.uid != ROOT_USER.uid {
            return Err(FsError::EPERM);
        }
        self.transaction(|fs| {
            let id = resolve_full(&mut fs.device, &fs.pool, &mut fs.superblock, fs.cwd, &fs.current_user, path)?;
            let mut inode = inode_table::read(id, &mut fs.device, &fs.superblock, &fs.pool)?;
            inode.uid = uid;
            inode.gid = gid;
            inode.ctime = now_ms();
            inode_table::write(&inode, &mut fs.device, &fs.superblock, &fs.pool)
        })
    }

    pub fn utimes(&mut self, path: &str, mtime: u64) -> Result<()> {
        self.transaction(|fs| {
            let id = resolve_full(&mut fs.device, &fs.pool, &mut fs.superblock, fs.cwd, &fs.current_user, path)?;
            let mut inode = inode_table::read(id, &mut fs.device, &fs.superblock, &fs.pool)?;
            fs.require_owner(&inode)?;
            inode.mtime = mtime;
            inode.ctime = now_ms();
            inode_table::write(&inode, &mut fs.device, &fs.superblock, &fs.pool)
        })
    }

    pub fn readlink(&mut self, path: &str) -> Result<String> {
        let mut inode = self.stat_file(path)?;
        if inode.inode_type != Type::Symlink {
            return Err(FsError::EINVAL);
        }
        let size = inode.size as usize;
        if size > BLOCK_SIZE {
            return Err(FsError::CORRUPT);
        }
        let mut buff = vec![0u8; size];
        let read = read_file(&mut self.device, &self.pool, &mut self.superblock, &mut inode, 0, &mut buff)?;
        if read < size as u64 {
            return Err(FsError::CORRUPT);
        }
        String::from_utf8(buff).map_err(|_| FsError::CORRUPT)
    }
}
