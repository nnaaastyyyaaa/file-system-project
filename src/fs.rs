use std::collections::HashMap;

use crate::{ alloc::{alloc_inode, free_inode}, directory::{self, add_entry, lookup, remove_entry, replace_in_entry}, error::{FsError, FsResult}, file_io::{read_file, truncate_file, write_file},inode::{Inode, Type, now_ms}, inode_table, journal::Journal, mem::BufferPooll,  mkfs::mkfs, path::{resolve_full, resolve_parent}, perm::{CurrentUser, R, ROOT_USER, W, X, check_access}, raw_device::{BLOCK_SIZE, RawDevice}, superblock::{ROOT_INODE, Superblock},};

pub const MAX_OPEN_FILES: usize = 64;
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
    pub pool: BufferPooll,
    pub opened_files: Vec<Option<OpenedFile>>,
    pub opened_inodes: HashMap<u32, u32>,
    pub cwd: u32,
    pub current_user: CurrentUser,
}

impl<D: RawDevice> Fs<D> {
    pub fn format_fs(mut device: D, pool: BufferPooll, inode_count: Option<u32>) -> FsResult<Self> {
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

    pub fn mount(mut device: D, pool: BufferPooll) -> FsResult<Self> {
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

    pub fn unmount(mut self) -> FsResult<D> {
        if self.device.poisoned { 
            return Err(FsError::CORRUPT); 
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

    fn transaction_steps<T, F>(&mut self, body: F) -> FsResult<T>
    where F: FnOnce(&mut Self, &mut Superblock) -> FsResult<T>,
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

    fn transaction<T, F>(&mut self, body: F) -> FsResult<T>
    where F: FnOnce(&mut Self) -> FsResult<T>,
    {
        self.transaction_steps(|fs, _| body(fs))
    }

    fn safe_point(&mut self, checkpoint: &mut Superblock) -> FsResult<()> {
        self.device.safe_point(&self.pool)?;
        *checkpoint = self.superblock;
        Ok(())
    }

    fn release_inode(&mut self, id: u32) -> FsResult<()> {
        inode_table::write(&Inode::empty(id), &mut self.device, &self.superblock, &self.pool)?;
        free_inode(&mut self.superblock, id, &self.pool, &mut self.device)
    }

    fn shrink_to(&mut self, id: u32, target: u64) -> FsResult<()> {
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
                let aligned = cur - cur % bs;
                let next = aligned.saturating_sub(TRUNC_CHUNK_BLOCKS * bs).max(target);
                truncate_file(&mut fs.device, &fs.pool, &mut fs.superblock, &mut inode, next)?;

                if next == target {
                    return Ok(());
                }
                fs.safe_point(cp)?;
            }
        })
    }

    fn maybe_free(&mut self, id: u32) -> FsResult<()> {
        let mut inode = inode_table::read(id, &mut self.device, &self.superblock, &self.pool)?;
        if inode.nlink != 0 || self.opened_inodes.contains_key(&id) {
            return Ok(());
        }
        self.shrink_to(id, 0)?;
        self.transaction(|fs| fs.release_inode(id))
    }

    fn check_path(path: &str) -> FsResult<()> {
        let last = path.trim_end_matches('/').rsplit('/').next().unwrap_or("");
        if last.is_empty() || last == "." || last == ".." {
            return Err(FsError::EINVAL);
        }
        Ok(())
    }

    pub fn set_user(&mut self, user: CurrentUser) {
        self.current_user = user;
    }

    pub fn create_file(&mut self, path: &str, mode: u16) -> FsResult<u32> {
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

    pub fn stat_file(&mut self, path: &str) -> FsResult<Inode> {
        let (name, parent_id) = resolve_parent(&mut self.device, &self.pool, &mut self.superblock, self.cwd, &self.current_user, path)?;
        let mut parent = inode_table::read(parent_id, &mut self.device, &self.superblock, &self.pool)?;
        let id = lookup(&mut self.device, &mut self.superblock, &mut parent, &self.pool, &name)?;
        inode_table::read(id, &mut self.device, &self.superblock, &self.pool)
    }

    pub fn ls(&mut self, path: &str) -> FsResult<Vec<(u32, String)>> {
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

    pub fn link(&mut self, path1: &str, path2: &str) -> FsResult<()> {
        if path2.ends_with('/') {
            return Err(FsError::EPERM);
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
            inode.mtime = now_ms();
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

    fn reclaim_in_tx(&mut self, inode: &mut Inode) -> FsResult<()> {
        truncate_file(&mut self.device, &self.pool, &mut self.superblock, inode, 0)?;
        self.release_inode(inode.id)
    }

    fn unlink_tx(&mut self, path: &str, reclaim: bool) -> FsResult<(u32, bool)> {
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

            if reclaim && fs.can_reclaim_in_tx(&inode) {
                fs.reclaim_in_tx(&mut inode)?;
                return Ok((id, true));
            }
            Ok((id, false))
        })
    }

    pub fn unlink(&mut self, path: &str) -> FsResult<()> {
        let (id, freed) = match self.unlink_tx(path, true) {
            Err(FsError::TXFULL) => self.unlink_tx(path, false)?,
            other => other?,
        };
        if !freed {
            self.maybe_free(id)?;
        }
        Ok(())
    }

    fn file_for_io(&mut self, path: &str, need: u16) -> FsResult<Inode> {
        let inode_id = resolve_full(&mut self.device, &self.pool, &mut self.superblock, self.cwd, &self.current_user, path)?;
        let inode = inode_table::read(inode_id, &mut self.device, &self.superblock, &self.pool)?;

        if inode.inode_type != Type::File && inode.inode_type != Type::Symlink {
            return Err(FsError::EISDIR);
        }
        check_access(&inode, &self.current_user, need)?;
        Ok(inode)
    }

    fn write_at(&mut self, inode_id: u32, offset: u64, buff: &[u8]) -> FsResult<u64> {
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

    pub fn write(&mut self, path: &str, offset: u64, data: &[u8]) -> FsResult<u64> {
        let inode = self.file_for_io(path, W)?;
        self.write_at(inode.id, offset, data)
    }

    pub fn read(&mut self, path: &str, offset: u64, length: usize) -> FsResult<Vec<u8>> {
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

    pub fn rename(&mut self, old_path: &str, new_path: &str) -> FsResult<()> {
        self.move_file(old_path, new_path)
    }

    pub fn open_fd(&mut self, path: &str, flags: u16) -> FsResult<usize> {
        if flags & (R | W) == 0 || flags & !(R | W) != 0 {
            return Err(FsError::EINVAL);
        }

        let inode = self.file_for_io(path, flags)?;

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

    pub fn close_fd(&mut self, fd: usize) -> FsResult<()> {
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

    pub fn seek_fd(&mut self, fd: usize, offset: u64) -> FsResult<()> {
        let file = self.opened_files
            .get_mut(fd)
            .and_then(|slot| slot.as_mut())
            .ok_or(FsError::EINVAL)?;
        file.offset = offset;
        Ok(())
    }

    pub fn write_fd(&mut self, fd: usize, buff: &[u8]) -> FsResult<u64> {
        let file = self.opened_files.get(fd).copied().flatten().ok_or(FsError::EINVAL)?;

        if file.flags & W == 0 {
            return Err(FsError::EACCES);
        }

        let done = self.write_at(file.inode_id, file.offset, buff)?;

        if let Some(Some(f)) = self.opened_files.get_mut(fd) {
            f.offset += done;
        }
        Ok(done)
    }

    pub fn read_fd(&mut self, fd: usize, buff: &mut [u8]) -> FsResult<u64> {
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

    pub fn truncate(&mut self, path: &str, size: u64) -> FsResult<()> {
        let id = resolve_full(&mut self.device, &self.pool, &mut self.superblock, self.cwd, &self.current_user, path)?;
        let inode = inode_table::read(id, &mut self.device, &self.superblock, &self.pool)?;
        if inode.inode_type != Type::File {
            return Err(FsError::EISDIR);
        }
        check_access(&inode, &self.current_user, W)?;
        self.shrink_to(id, size)
    }

    pub fn symlink(&mut self, link: &str, path: &str) -> FsResult<u32> {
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

    pub fn mkdir(&mut self, path: &str, mode: u16) -> FsResult<u32> {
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

    fn rmdir_tx(&mut self, path: &str, reclaim: bool) -> FsResult<(u32, bool)> {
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

            if reclaim && fs.can_reclaim_in_tx(&inode) {
                fs.reclaim_in_tx(&mut inode)?;
                return Ok((id, true));
            }
            Ok((id, false))
        })
    }

    pub fn rmdir(&mut self, path: &str) -> FsResult<()> {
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

    pub fn cd(&mut self, path: &str) -> FsResult<()> {
        let id = resolve_full(&mut self.device, &self.pool, &mut self.superblock, self.cwd, &self.current_user, path)?;
        let inode = inode_table::read(id, &mut self.device, &self.superblock, &self.pool)?;

        if inode.inode_type != Type::Dir {
            return Err(FsError::ENOTDIR);
        }
        check_access(&inode, &self.current_user, X)?;
        self.cwd = id;
        Ok(())
    }

    pub fn move_file(&mut self, old_path: &str, new_path: &str) -> FsResult<()> {
        Self::check_path(old_path)?;
        Self::check_path(new_path)?;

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
                let mut steps = 0;
                loop {
                    if cur == old_id {
                        return Err(FsError::EINVAL);
                    }
                    if cur == ROOT_INODE {
                        break;
                    }
                    steps += 1;
                    if steps > 1000 {
                        return Err(FsError::CORRUPT);
                    }
                    let mut dir = inode_table::read(cur, &mut fs.device, &fs.superblock, &fs.pool)?;
                    cur = lookup(&mut fs.device, &mut fs.superblock, &mut dir, &fs.pool, "..")?;
                }
            }

            {
                let target_parent = match new_parent_own.as_mut() {
                    Some(p) => p,
                    None => &mut old_parent,
                };
                match lookup(&mut fs.device, &mut fs.superblock, target_parent, &fs.pool, &new_name) {
                    Ok(_) => return Err(FsError::EEXIST),
                    Err(FsError::ENOENT) => {}
                    Err(e) => return Err(e),
                }
            }

            match new_parent_own.as_mut() {
                Some(p) => add_entry(&mut fs.device, &mut fs.superblock, p, &fs.pool, old_id, &new_name)?,
                None => add_entry(&mut fs.device, &mut fs.superblock, &mut old_parent, &fs.pool, old_id, &new_name)?,
            }
            remove_entry(&mut fs.device, &mut fs.superblock, &mut old_parent, &fs.pool, &old_name)?;

            if is_dir && !same_parent {
                replace_in_entry(&mut fs.device, &mut fs.superblock, &mut old_inode, &fs.pool, "..", new_parent_id)?;

                old_parent.nlink = old_parent.nlink.checked_sub(1).ok_or(FsError::CORRUPT)?;
                inode_table::write(&old_parent, &mut fs.device, &fs.superblock, &fs.pool)?;

                if let Some(p) = new_parent_own.as_mut() {
                    p.nlink = p.nlink.checked_add(1).ok_or(FsError::CORRUPT)?;
                    inode_table::write(p, &mut fs.device, &fs.superblock, &fs.pool)?;
                }
            }

            let now = now_ms();
            old_inode.ctime = now;
            old_inode.mtime = now;
            inode_table::write(&old_inode, &mut fs.device, &fs.superblock, &fs.pool)?;
            Ok(())
        })
    }
}
