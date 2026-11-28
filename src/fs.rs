use std::collections::HashMap;

use crate::{ alloc::{alloc_inode, free_inode}, directory::{self, add_entry, lookup, remove_entry, replace_in_entry}, error::{FsError, FsResult}, file_io::{read_file, truncate_file, write_file},inode::{Inode, Type, now_ms}, inode_table, journal::Journal, mem::BufferPooll,  mkfs::mkfs, path::{resolve_full, resolve_parent}, perm::{CurrentUser, R, ROOT_USER, W, X, check_access}, raw_device::{BLOCK_SIZE, RawDevice}, superblock::{ROOT_INODE, Superblock},};

const MAX_OPEN_FILES: usize = 64;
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

    /// Write(path, offset, data): повертає кількість записаних байтів.
    /// Якщо місце скінчилося посеред запису, повертає частково записане число;
    /// ENOSPC лише тоді, коли не записано жодного байта.
    pub fn write(&mut self, path: &str, offset: u64, data: &[u8]) -> FsResult<u64> {
        let inode = self.file_for_io(path, W)?;
        self.write_at(inode.id, offset, data)
    }

    /// Read(path, offset, length): повертає до `length` байтів, починаючи з `offset`.
    /// За межею розміру файлу даних немає, тому результат може бути коротшим (або порожнім).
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

#[cfg(test)]
mod tests{
    use super::*;
    use crate::{directory::{list, lookup}, dirent::ENTRY_SIZE, error::FsError, file_system_check::fsck, inode::Type, inode_table, journal::{Journal, MAX_TX_BLOCKS, commit_block, image_block}, mem::{BufferPooll, MEMORY_BUDGET, POOLL_BUFFERS}, raw_device::{BLOCK, BLOCK_SIZE, FileDevice, RawDevice}, superblock::{ROOT_INODE, Superblock}, test_utils::{FaultyDevice, MIB, filled, full_image, mk_node_tree, read_raw, temp_image}};

    const USER: CurrentUser = CurrentUser { uid: 1000, gid: 1000 };
    const OTHER: CurrentUser = CurrentUser { uid: 2000, gid: 2000 };

    fn try_setup(name: &str, size: u64, inodes: Option<u32>) -> FsResult<Fs<FileDevice>> {
        let image = temp_image(name);
        let device = FileDevice::create(image.to_str().unwrap(), size).unwrap();
        Fs::format_fs(device, BufferPooll::new(), inodes)
    }

    fn setup_with(name: &str, size: u64, inodes: Option<u32>) -> Fs<FileDevice> {
        try_setup(name, size, inodes).unwrap()
    }

    fn setup(name: &str) -> Fs<FileDevice> {
        setup_with(name, 4 * MIB, None)
    }

    fn counters<D: RawDevice>(fs: &Fs<D>) -> (u32, u32) {
        (fs.superblock.free_inodes, fs.superblock.free_blocks)
    }

    fn assert_clean(fs: &mut Fs<FileDevice>) {
        let problems = fsck(&mut fs.device, &mut fs.superblock, &fs.pool).unwrap();
        assert!(problems.is_empty(), "{:?}", problems);
        assert_eq!(fs.pool.in_use(), 0);
    }

    fn remount(name: &str) -> FsResult<Fs<FileDevice>> {
        let image = temp_image(name);
        Fs::mount(FileDevice::open(image.to_str().unwrap()).unwrap(), BufferPooll::new())
    }

    fn raw_block(name: &str, n: u32) -> BLOCK {
        let image = temp_image(name);
        let mut d = FileDevice::open(image.to_str().unwrap()).unwrap();
        let mut b = [0u8; BLOCK_SIZE];
        d.read(n, &mut b).unwrap();
        b
    }

    fn raw_sb(name: &str) -> Superblock {
        Superblock::decode(&raw_block(name, 0)).unwrap()
    }

    fn image_with_pending_tx(name: &str, clean: bool) -> (u32, Superblock) {
        let fs = setup(name);
        let sb = fs.superblock.clone();
        let dev = fs.unmount().unwrap();
        let target = sb.data_table_start + 3;

        let pool = BufferPooll::new();
        let mut j = Journal::new(dev, sb.journal_start, sb.journal_blocks, &pool).unwrap();
        j.begin().unwrap();
        j.write(target, &[0xABu8; BLOCK_SIZE]).unwrap();
        j.write_log(&pool).unwrap();

        if !clean {
            let mut s = sb.clone();
            s.clean_unmount = 0;
            let mut buff = [0u8; BLOCK_SIZE];
            s.encode(&mut buff);
            j.inner.write(0, &buff).unwrap();
        }
        (target, sb)
    }

    fn assert_rejected(name: &str, mutate: impl FnOnce(&mut Superblock)) {
        let fs = setup(name);
        drop(fs.unmount().unwrap());

        let mut sb = raw_sb(name);
        mutate(&mut sb);
        let mut buff = [0u8; BLOCK_SIZE];
        sb.encode(&mut buff);
        let image = temp_image(name);
        FileDevice::open(image.to_str().unwrap()).unwrap().write(0, &buff).unwrap();

        let before = raw_block(name, 0);
        assert_eq!(remount(name).err(), Some(FsError::CORRUPT));
        assert_eq!(raw_block(name, 0), before, "mount не повинен писати на диск при відмові");
    }

    #[test]
    fn test_format(){
        let fs = setup_with("test_format", 4 * MIB, Some(128));

        assert_eq!(fs.cwd, 1);
        assert_eq!(fs.superblock.total_inodes, 128);
        assert_eq!(fs.superblock.free_inodes, fs.superblock.total_inodes - 1);
        assert_eq!(fs.superblock.free_blocks, fs.superblock.data_table_blocks - 1);
        assert_eq!(fs.pool.in_use(), 0);
        assert!(fs.opened_files.is_empty());
        assert!(fs.opened_inodes.is_empty());
    }

    #[test]
    fn format_root_inode_is_described_on_disk(){
        let mut fs = setup_with("format_root_inode_is_described_on_disk", 4 * MIB, Some(128));

        let root = inode_table::read(ROOT_INODE, &mut fs.device, &fs.superblock, &fs.pool).unwrap();

        assert_eq!(root.inode_type, Type::Dir);
        assert_eq!(root.nlink, 2);
        assert_eq!(root.size, 2 * ENTRY_SIZE as u64);
        assert_ne!(root.direct[0], 0);
        assert_eq!(fs.pool.in_use(), 0);
    }

    #[test]
    fn format_root_contains_dot_and_dotdot(){
        let mut fs = setup_with("format_root_contains_dot_and_dotdot", 4 * MIB, Some(128));

        let mut root = inode_table::read(ROOT_INODE, &mut fs.device, &fs.superblock, &fs.pool).unwrap();
        let entries = list(&mut fs.device, &mut fs.superblock, &mut root, &fs.pool).unwrap();

        assert_eq!(entries.len(), 2);
        assert_eq!(entries[0], (1, ".".to_string()));
        assert_eq!(entries[1], (1, "..".to_string()));
        assert_eq!(fs.pool.in_use(), 0);
    }

    #[test]
    fn format_too_small_image_returns_err(){
        assert_eq!(try_setup("format_too_small_image_returns_err", MIB, Some(100)).err(), Some(FsError::EINVAL));
    }

    #[test]
    fn format_rounds_inode_count_up_to_full_block(){
        let fs = setup_with("format_rounds_inode_count_up_to_full_block", 4 * MIB, Some(100));

        assert_eq!(fs.superblock.total_inodes, 128);
        assert_eq!(fs.superblock.free_inodes, 127);
    }

    #[test]
    fn format_zero_inodes_returns_err(){
        assert_eq!(try_setup("format_zero_inodes_returns_err", 4 * MIB, Some(0)).err(), Some(FsError::EINVAL));
    }

    #[test]
    fn format_marks_fs_as_mounted(){
        let fs = setup("format_marks_fs_as_mounted");

        assert_eq!(fs.superblock.clean_unmount, 0);
        assert_eq!(raw_sb("format_marks_fs_as_mounted").clean_unmount, 0);
    }

    #[test]
    fn create_adds_name_to_root(){
        let mut fs = setup_with("create_adds_name_to_root", 4 * MIB, Some(128));
        let file_id = fs.create_file("my_file", 0o644).unwrap();

        let mut root = inode_table::read(ROOT_INODE, &mut fs.device, &fs.superblock, &fs.pool).unwrap();
        let entries = list(&mut fs.device, &mut fs.superblock, &mut root, &fs.pool).unwrap();
        assert_eq!(entries[2], (file_id, "my_file".to_string()));
        assert_eq!(fs.pool.in_use(), 0);
    }

    #[test]
    fn create_writes_inode_to_disk(){
        let mut fs = setup_with("create_writes_inode_to_disk", 4 * MIB, Some(128));
        let file_id = fs.create_file("my_file", 0o644).unwrap();

        let inode = inode_table::read(file_id, &mut fs.device, &fs.superblock, &fs.pool).unwrap();
        assert_eq!(inode.inode_type, Type::File);
        assert_eq!(inode.nlink, 1);
        assert_eq!(inode.size, 0);
        assert_eq!(fs.pool.in_use(), 0);
    }

    #[test]
    fn create_correctly_updates_sb_values(){
        let mut fs = setup_with("create_correctly_updates_sb_values", 4 * MIB, Some(128));
        let (inodes_before, blocks_before) = counters(&fs);

        fs.create_file("my_file", 0o644).unwrap();

        assert_eq!(counters(&fs), (inodes_before - 1, blocks_before));
        assert_eq!(fs.pool.in_use(), 0);
    }

    #[test]
    fn create_correctly_handles_error(){
        let mut fs = setup_with("create_correctly_handles_error", 4 * MIB, Some(128));
        let (inodes_before, blocks_before) = counters(&fs);

        let first_id = fs.create_file("my_file", 0o644).unwrap();
        assert_eq!(fs.create_file("my_file", 0o644), Err(FsError::EEXIST));

        let second_id = fs.create_file("my_file2", 0o644).unwrap();
        assert_eq!(first_id, second_id - 1);
        assert_eq!(counters(&fs), (inodes_before - 2, blocks_before));
        assert_eq!(fs.pool.in_use(), 0);
    }

    #[test]
    fn create_with_invalid_name_returns_err(){
        let mut fs = setup_with("create_with_invalid_name_returns_err", 4 * MIB, Some(128));

        assert_eq!(fs.create_file("", 0o644), Err(FsError::EINVAL));
        assert_eq!(fs.create_file(&"a".repeat(65), 0o644), Err(FsError::ENAMETOOLONG));
        assert_eq!(fs.create_file("a/", 0o644), Err(FsError::EINVAL));
    }

    #[test]
    fn create_dot_names_return_eexist(){
        let mut fs = setup_with("create_dot_names_return_eexist", 4 * MIB, Some(128));

        assert_eq!(fs.create_file(".", 0o644), Err(FsError::EEXIST));
        assert_eq!(fs.create_file("..", 0o644), Err(FsError::EEXIST));
    }

    #[test]
    fn create_too_many_files_returns_enospc(){
        let mut fs = setup_with("create_too_many_files_returns_enospc", 4 * MIB, Some(32));

        for i in 0..31 {
            fs.create_file(&format!("file{}", i), 0o644).unwrap();
        }
        assert_eq!(fs.create_file("file32", 0o644), Err(FsError::ENOSPC));
        assert_eq!(fs.pool.in_use(), 0);
        assert_clean(&mut fs);
    }

    #[test]
    fn creates_many_files_without_error(){
        let mut fs = setup_with("creates_many_files_without_error", 4 * MIB, Some(128));

        for i in 0..72 {
            fs.create_file(&format!("file{}", i), 0o644).unwrap();
        }

        let mut root = inode_table::read(ROOT_INODE, &mut fs.device, &fs.superblock, &fs.pool).unwrap();
        let entries = list(&mut fs.device, &mut fs.superblock, &mut root, &fs.pool).unwrap();
        assert_eq!(entries.len(), 74);

        for i in 0..72 {
            let id = lookup(&mut fs.device, &mut fs.superblock, &mut root, &fs.pool, &format!("file{}", i)).unwrap();
            assert_eq!(id, i + 2);
        }

        assert_eq!(fs.superblock.free_inodes, fs.superblock.total_inodes - 73);
        assert_clean(&mut fs);
    }

    #[test]
    fn create_file_with_invalid_mode_returns_einval_and_changes_nothing(){
        let mut fs = setup("create_file_with_invalid_mode");
        let before = counters(&fs);

        assert_eq!(fs.create_file("a", 0o1000), Err(FsError::EINVAL));
        assert_eq!(fs.create_file("b", 0o4755), Err(FsError::EINVAL));
        assert_eq!(fs.create_file("c", 0o10000), Err(FsError::EINVAL));

        assert_eq!(counters(&fs), before);
        assert_eq!(fs.ls("").unwrap().len(), 2);
        assert_eq!(fs.pool.in_use(), 0);
    }

    #[test]
    fn created_inode_gets_mode_and_owner_of_current_user(){
        let mut fs = setup("created_inode_gets_mode_and_owner");
        fs.set_user(USER);

        let f = fs.create_file("f", 0o640).unwrap();
        let d = fs.mkdir("d", 0o750).unwrap();
        let s = fs.symlink("f", "s").unwrap();

        let file = inode_table::read(f, &mut fs.device, &fs.superblock, &fs.pool).unwrap();
        let dir = inode_table::read(d, &mut fs.device, &fs.superblock, &fs.pool).unwrap();
        let sym = inode_table::read(s, &mut fs.device, &fs.superblock, &fs.pool).unwrap();

        assert_eq!((file.mode, file.uid, file.gid), (0o640, 1000, 1000));
        assert_eq!((dir.mode, dir.uid, dir.gid), (0o750, 1000, 1000));
        assert_eq!((sym.uid, sym.gid), (1000, 1000));
        assert_eq!(fs.pool.in_use(), 0);
    }

    #[test]
    fn stat_file_returns_correct_inode(){
        let mut fs = setup_with("stat_file_returns_correct_inode", 4 * MIB, Some(128));

        fs.create_file("data", 0o644).unwrap();
        let inode = fs.stat_file("data").unwrap();
        assert_eq!(inode.id, 2);
        assert_eq!(inode.inode_type, Type::File);
        assert_eq!(inode.nlink, 1);
        assert_eq!(inode.size, 0);
        assert_eq!(inode.mode, 0o644);
        assert_eq!(fs.pool.in_use(), 0);
    }

    #[test]
    fn stat_file_returns_err_for_nonexistent_file(){
        let mut fs = setup_with("stat_file_returns_err_for_nonexistent_file", 4 * MIB, Some(128));

        assert_eq!(fs.stat_file("data"), Err(FsError::ENOENT));
        assert_eq!(fs.pool.in_use(), 0);
    }

    #[test]
    fn stat_of_dot_and_dotdot(){
        let mut fs = setup_with("stat_of_dot_and_dotdot", 4 * MIB, Some(128));

        assert_eq!(fs.stat_file(".").unwrap().id, 1);
        assert_eq!(fs.stat_file("..").unwrap().id, 1);
        assert_eq!(fs.pool.in_use(), 0);
    }

    #[test]
    fn stat_returns_the_same_data_for_same_inodes(){
        let mut fs = setup_with("stat_returns_the_same_data", 4 * MIB, Some(128));

        let dot_inode = fs.stat_file(".").unwrap();
        let dot_inode_clone = fs.stat_file(".").unwrap();
        assert_eq!(dot_inode, dot_inode_clone);
    }

    #[test]
    fn ls_after_format_returns_dot_and_dotdot(){
        let mut fs = setup_with("ls_after_format_returns_dot_and_dotdot", 4 * MIB, Some(128));

        let entries = fs.ls("").unwrap();

        assert_eq!(entries.len(), 2);
        assert_eq!(entries[0], (1, ".".to_string()));
        assert_eq!(entries[1], (1, "..".to_string()));
        assert_eq!(fs.pool.in_use(), 0);
    }

    #[test]
    fn ls_shows_created_files(){
        let mut fs = setup_with("ls_shows_created_files", 4 * MIB, Some(128));

        let a = fs.create_file("a", 0o644).unwrap();
        let b = fs.create_file("b", 0o644).unwrap();
        let entries = fs.ls("").unwrap();

        assert_eq!(entries.len(), 4);
        assert_eq!(entries[2], (a, "a".to_string()));
        assert_eq!(entries[3], (b, "b".to_string()));
        assert_eq!(fs.pool.in_use(), 0);
    }

    #[test]
    fn link_increases_nlink_and_adds_entry(){
        let mut fs = setup("link_increases_nlink_and_adds_entry");

        let file_id = fs.create_file("data", 0o644).unwrap();
        fs.link("data", "new_data").unwrap();

        let mut root_inode = inode_table::read(ROOT_INODE, &mut fs.device, &fs.superblock, &fs.pool).unwrap();
        assert_eq!(lookup(&mut fs.device, &mut fs.superblock, &mut root_inode, &fs.pool, "data"), lookup(&mut fs.device, &mut fs.superblock, &mut root_inode, &fs.pool, "new_data"));
        let inode = inode_table::read(file_id, &mut fs.device, &fs.superblock, &fs.pool).unwrap();
        assert_eq!(inode.nlink, 2);
        assert_clean(&mut fs);
    }

    #[test]
    fn link_with_unknown_name_return_error(){
        let mut fs = setup("link_with_unknown_name_return_error");

        assert_eq!(fs.link("data", "new_data"), Err(FsError::ENOENT));
        assert_eq!(fs.ls("").unwrap().len(), 2);
        assert_eq!(fs.pool.in_use(), 0);
    }

    #[test]
    fn link_with_already_existing_name2_return_error(){
        let mut fs = setup("link_with_already_existing_name2_return_error");

        fs.create_file("data", 0o644).unwrap();
        fs.create_file("new_data", 0o644).unwrap();
        assert_eq!(fs.link("data", "new_data"), Err(FsError::EEXIST));

        assert_eq!(fs.stat_file("data").unwrap().nlink, 1);
        assert_clean(&mut fs);
    }

    #[test]
    fn link_to_dir_return_error(){
        let mut fs = setup("link_to_dir_return_error");
        fs.mkdir("d", 0o755).unwrap();

        assert_eq!(fs.link(".", "new_data"), Err(FsError::EPERM));
        assert_eq!(fs.link("..", "new_data"), Err(FsError::EPERM));
        assert_eq!(fs.link("d", "new_d"), Err(FsError::EPERM));

        assert_eq!(fs.stat_file("/").unwrap().nlink, 3);
        assert_eq!(fs.stat_file("d").unwrap().nlink, 2);
        assert_eq!(fs.ls("").unwrap().len(), 3);
        assert_eq!(fs.pool.in_use(), 0);
    }

    #[test]
    fn link_with_invalid_name_return_error(){
        let mut fs = setup("link_with_invalid_name_return_error");

        fs.create_file("data", 0o644).unwrap();
        assert_eq!(fs.link("data", "new/data"), Err(FsError::ENOENT));
        assert_eq!(fs.link("data", ""), Err(FsError::EINVAL));

        assert_eq!(fs.stat_file("data").unwrap().nlink, 1);
        assert_eq!(fs.pool.in_use(), 0);
    }

    #[test]
    fn two_links_in_a_row_works(){
        let mut fs = setup("two_links_in_a_row_works");

        fs.create_file("data", 0o644).unwrap();
        fs.link("data", "a").unwrap();
        fs.link("data", "b").unwrap();

        assert_eq!(fs.stat_file("data").unwrap().nlink, 3);
        assert_clean(&mut fs);
    }

    #[test]
    fn link_survives_removal_of_original_name(){
        let mut fs = setup("link_survives_removal_of_original_name");

        fs.create_file("data", 0o644).unwrap();
        let fd = fs.open_fd("data", R | W).unwrap();
        fs.write_fd(fd, b"hello").unwrap();
        fs.close_fd(fd).unwrap();
        fs.link("data", "other").unwrap();
        fs.unlink("data").unwrap();

        let fd = fs.open_fd("other", R).unwrap();
        let mut buf = [0u8; 5];
        assert_eq!(fs.read_fd(fd, &mut buf).unwrap(), 5);
        assert_eq!(&buf, b"hello");
        fs.close_fd(fd).unwrap();
        assert_clean(&mut fs);
    }

    #[test]
    fn works_when_first_block_of_dir_full(){
        let mut fs = setup("works_when_first_block_of_dir_full");

        let entries_per_block = BLOCK_SIZE / ENTRY_SIZE;
        for n in 2..entries_per_block {
            fs.create_file(&format!("data{}",n), 0o644).unwrap();
        }
        fs.link("data3", "a").unwrap();

        let root_inode = inode_table::read(ROOT_INODE, &mut fs.device, &fs.superblock, &fs.pool).unwrap();
        assert_ne!(root_inode.direct[0], 0);
        assert_ne!(root_inode.direct[1], 0);
        assert_eq!(root_inode.size, (BLOCK_SIZE + ENTRY_SIZE) as u64);
        assert_clean(&mut fs);
    }

    #[test]
    fn unlink_remove_name(){
        let mut fs = setup("unlink_remove_name");

        let id = fs.create_file("data", 0o644).unwrap();
        fs.link("data", "one_more_name").unwrap();
        let before = counters(&fs);

        assert_eq!(fs.stat_file("data").unwrap().nlink, 2);
        assert_eq!(fs.stat_file("one_more_name").unwrap().id, id);

        fs.unlink("data").unwrap();
        assert_eq!(fs.stat_file("data"), Err(FsError::ENOENT));
        assert_eq!(fs.stat_file("one_more_name").unwrap().id, id);
        assert_eq!(counters(&fs), before);

        let entries = fs.ls("").unwrap();
        assert_eq!(entries.len(), 3);
        assert_eq!(entries[2], (id, "one_more_name".to_string()));
        assert_clean(&mut fs);
    }

    #[test]
    fn unlink_remove_file(){
        let mut fs = setup("unlink_remove_file");

        let id = fs.create_file("data", 0o644).unwrap();
        let (inodes_before, blocks_before) = counters(&fs);

        fs.unlink("data").unwrap();

        assert_eq!(fs.stat_file("data"), Err(FsError::ENOENT));
        let inode = inode_table::read(id, &mut fs.device, &fs.superblock, &fs.pool).unwrap();
        assert_eq!(inode.inode_type, Type::Free);
        assert_eq!(inode.nlink, 0);

        assert_eq!(counters(&fs), (inodes_before + 1, blocks_before));
        assert_eq!(fs.create_file("other", 0o644).unwrap(), id);
        assert_eq!(fs.pool.in_use(), 0);
    }

    #[test]
    fn unlink_two_names_in_row(){
        let mut fs = setup("unlink_two_names_in_row");
        let before = counters(&fs);

        let id = fs.create_file("data", 0o644).unwrap();
        fs.link("data", "name2").unwrap();
        assert_eq!(fs.stat_file("name2").unwrap().id, id);

        fs.unlink("data").unwrap();
        fs.unlink("name2").unwrap();

        assert_eq!(fs.stat_file("data"), Err(FsError::ENOENT));
        assert_eq!(fs.stat_file("name2"), Err(FsError::ENOENT));
        assert_eq!(counters(&fs), before);
        assert_clean(&mut fs);
    }

    #[test]
    fn unlink_with_unknown_name() {
        let mut fs = setup("unlink_with_unknown_name");

        assert_eq!(fs.unlink("data"), Err(FsError::ENOENT));
        assert_eq!(fs.pool.in_use(), 0);
    }

    #[test]
    fn unlink_root_entries(){
        let mut fs = setup("unlink_root_entries");

        assert_eq!(fs.unlink("."), Err(FsError::EISDIR));
        assert_eq!(fs.unlink(".."), Err(FsError::EISDIR));

        assert_eq!(fs.stat_file(".").unwrap().nlink, 2);
        assert_eq!(fs.pool.in_use(), 0);
    }

    #[test]
    fn open_return_correct_fd(){
        let mut fs = setup("open_return_correct_fd");

        fs.create_file("data", 0o644).unwrap();
        assert_eq!(fs.open_fd("data", R).unwrap(), 0);

        fs.create_file("new_data", 0o644).unwrap();
        assert_eq!(fs.open_fd("new_data", R).unwrap(), 1);
        assert_eq!(fs.pool.in_use(), 0);
    }

    #[test]
    fn open_save_correct_opened_file(){
        let mut fs = setup("open_save_correct_opened_file");

        let id = fs.create_file("data", 0o644).unwrap();
        let fd = fs.open_fd("data", R).unwrap();

        assert_eq!(fs.opened_files[fd], Some(OpenedFile { inode_id: id, offset: 0, flags: R }));
        assert_eq!(fs.pool.in_use(), 0);
    }

    #[test]
    fn open_unknown_name_return_error(){
        let mut fs = setup("open_unknown_name_return_error");

        assert_eq!(fs.open_fd("data", R), Err(FsError::ENOENT));
        assert_eq!(fs.pool.in_use(), 0);
    }

    #[test]
    fn open_dir_name_return_eisdir(){
        let mut fs = setup("open_dir_name_return_eisdir");

        assert_eq!(fs.open_fd(".", R), Err(FsError::EISDIR));
        assert_eq!(fs.open_fd("..", R), Err(FsError::EISDIR));
        assert_eq!(fs.pool.in_use(), 0);
    }

    #[test]
    fn open_more_than_allowed_files_return_error(){
        let mut fs = setup("open_more_than_allowed_files_return_error");

        for n in 0..MAX_OPEN_FILES{
            fs.create_file(&format!("data{}",n), 0o644).unwrap();
            fs.open_fd(&format!("data{}",n), R).unwrap();
        }
        fs.create_file("data64", 0o644).unwrap();

        assert_eq!(fs.open_fd("data64", R), Err(FsError::ENOMEM));
        assert_eq!(fs.pool.in_use(), 0);
    }

    #[test]
    fn open_two_files_have_separate_fds_and_counters(){
        let mut fs = setup("open_two_files_have_separate_fds_and_counters");

        let id_a = fs.create_file("a", 0o644).unwrap();
        let id_b = fs.create_file("b", 0o644).unwrap();

        let fd_a = fs.open_fd("a", R).unwrap();
        let fd_b = fs.open_fd("b", R).unwrap();
        let fd_a2 = fs.open_fd("a", R).unwrap();

        assert_eq!((fd_a, fd_b, fd_a2), (0, 1, 2));

        assert_eq!(fs.opened_files[fd_a], Some(OpenedFile { inode_id: id_a, offset: 0, flags: R }));
        assert_eq!(fs.opened_files[fd_b], Some(OpenedFile { inode_id: id_b, offset: 0, flags: R }));
        assert_eq!(fs.opened_files[fd_a2], Some(OpenedFile { inode_id: id_a, offset: 0, flags: R }));

        assert_eq!(fs.opened_inodes.get(&id_a), Some(&2));
        assert_eq!(fs.opened_inodes.get(&id_b), Some(&1));
        assert_eq!(fs.opened_inodes.len(), 2);
        assert_eq!(fs.pool.in_use(), 0);
    }

    #[test]
    fn open_checks_only_requested_bits(){
        let mut fs = setup("open_checks_only_requested_bits");

        fs.create_file("ro", 0o444).unwrap();
        fs.set_user(USER);

        let fd = fs.open_fd("ro", R).unwrap();
        assert_eq!(fs.open_fd("ro", W), Err(FsError::EACCES));
        assert_eq!(fs.open_fd("ro", R | W), Err(FsError::EACCES));
        fs.close_fd(fd).unwrap();
        assert_eq!(fs.pool.in_use(), 0);
    }

    #[test]
    fn open_with_invalid_flags_and_failed_open_change_nothing(){
        let mut fs = setup("open_with_invalid_flags");

        fs.create_file("a", 0o000).unwrap();
        fs.set_user(USER);

        assert_eq!(fs.open_fd("a", 0), Err(FsError::EINVAL));
        assert_eq!(fs.open_fd("a", X), Err(FsError::EINVAL));
        assert_eq!(fs.open_fd("a", R), Err(FsError::EACCES));

        assert!(fs.opened_files.is_empty());
        assert!(fs.opened_inodes.is_empty());
    }

    #[test]
    fn close_correctly_updates_tables(){
        let mut fs = setup("close_correctly_updates_tables");

        let id = fs.create_file("a", 0o644).unwrap();
        let fd = fs.open_fd("a", R).unwrap();

        fs.close_fd(fd).unwrap();
        assert_eq!(fs.opened_files[fd], None);
        assert_eq!(fs.opened_inodes.get(&id), None);
        assert_eq!(fs.pool.in_use(), 0);
    }

    #[test]
    fn close_one_of_two_fds_keeps_counter(){
        let mut fs = setup("close_one_of_two_fds_keeps_counter");

        let id = fs.create_file("a", 0o644).unwrap();
        let fd1 = fs.open_fd("a", R).unwrap();
        let fd2 = fs.open_fd("a", R).unwrap();
        assert_eq!(fs.opened_inodes.get(&id), Some(&2));

        fs.close_fd(fd1).unwrap();
        assert_eq!(fs.opened_files[fd1], None);
        assert_eq!(fs.opened_files[fd2], Some(OpenedFile { inode_id: id, offset: 0, flags: R }));
        assert_eq!(fs.opened_inodes.get(&id), Some(&1));

        fs.close_fd(fd2).unwrap();
        assert_eq!(fs.opened_files[fd2], None);
        assert!(fs.opened_inodes.is_empty());
        assert_eq!(fs.pool.in_use(), 0);
    }

    #[test]
    fn close_invalid_fd_returns_err_and_changes_nothing(){
        let mut fs = setup("close_invalid_fd_returns_err_and_changes_nothing");

        let id = fs.create_file("a", 0o644).unwrap();
        fs.open_fd("a", R).unwrap();
        fs.close_fd(0).unwrap();

        let files_before = fs.opened_files.clone();
        let inodes_before = fs.opened_inodes.clone();
        let counters_before = counters(&fs);

        assert_eq!(fs.close_fd(0), Err(FsError::EINVAL));
        assert_eq!(fs.close_fd(100), Err(FsError::EINVAL));

        assert_eq!(fs.opened_files, files_before);
        assert_eq!(fs.opened_inodes, inodes_before);
        assert_eq!(fs.opened_inodes.get(&id), None);
        assert_eq!(counters(&fs), counters_before);
        assert_eq!(fs.pool.in_use(), 0);
    }

    #[test]
    fn double_close_returns_err(){
        let mut fs = setup("double_close_returns_err");

        fs.create_file("a", 0o644).unwrap();
        let fd = fs.open_fd("a", R).unwrap();

        assert_eq!(fs.close_fd(fd), Ok(()));
        assert_eq!(fs.close_fd(fd), Err(FsError::EINVAL));

        assert_eq!(fs.opened_files[fd], None);
        assert!(fs.opened_inodes.is_empty());
        assert_eq!(fs.pool.in_use(), 0);
    }

    #[test]
    fn close_frees_slot_for_reuse(){
        let mut fs = setup("close_frees_slot_for_reuse");

        let id_a = fs.create_file("a", 0o644).unwrap();
        let id_b = fs.create_file("b", 0o644).unwrap();
        let id_c = fs.create_file("c", 0o644).unwrap();

        assert_eq!(fs.open_fd("a", R).unwrap(), 0);
        assert_eq!(fs.open_fd("b", R).unwrap(), 1);
        assert_eq!(fs.open_fd("c", R).unwrap(), 2);

        fs.close_fd(1).unwrap();
        assert_eq!(fs.opened_files.len(), 3);
        assert_eq!(fs.opened_files[0], Some(OpenedFile { inode_id: id_a, offset: 0, flags: R }));
        assert_eq!(fs.opened_files[1], None);
        assert_eq!(fs.opened_files[2], Some(OpenedFile { inode_id: id_c, offset: 0, flags: R }));
        assert_eq!(fs.opened_inodes.get(&id_b), None);

        assert_eq!(fs.open_fd("c", R).unwrap(), 1);
        assert_eq!(fs.opened_files[1], Some(OpenedFile { inode_id: id_c, offset: 0, flags: R }));
        assert_eq!(fs.opened_inodes.get(&id_c), Some(&2));
        assert_eq!(fs.opened_files.len(), 3);
        assert_eq!(fs.pool.in_use(), 0);
    }

    #[test]
    fn unlink_of_opened_file_frees_it_only_on_close(){
        let mut fs = setup("unlink_of_opened_file_frees_it_only_on_close");

        let id = fs.create_file("a", 0o644).unwrap();
        let (inodes_before, blocks_before) = counters(&fs);

        let fd = fs.open_fd("a", R).unwrap();
        fs.unlink("a").unwrap();

        assert_eq!(fs.stat_file("a"), Err(FsError::ENOENT));
        let mut inode = inode_table::read(id, &mut fs.device, &fs.superblock, &fs.pool).unwrap();
        assert_eq!(inode.nlink, 0);
        assert_eq!(inode.inode_type, Type::File);
        assert_eq!(fs.superblock.free_inodes, inodes_before);
        assert_eq!(fs.opened_inodes.get(&id), Some(&1));

        fs.close_fd(fd).unwrap();

        inode = inode_table::read(id, &mut fs.device, &fs.superblock, &fs.pool).unwrap();
        assert_eq!(inode.inode_type, Type::Free);
        assert_eq!(fs.opened_files[fd], None);
        assert_eq!(fs.opened_inodes.get(&id), None);
        assert_eq!(counters(&fs), (inodes_before + 1, blocks_before));
        assert_clean(&mut fs);
    }

    #[test]
    fn opened_file_with_two_names_is_freed_only_after_close(){
        let mut fs = setup("opened_file_with_two_names_is_freed_only_after_close");

        let id = fs.create_file("a", 0o644).unwrap();
        fs.link("a", "b").unwrap();
        let (inodes_before, blocks_before) = counters(&fs);

        let fd = fs.open_fd("a", R).unwrap();

        fs.unlink("a").unwrap();
        assert_eq!(fs.stat_file("b").unwrap().nlink, 1);
        assert_eq!(fs.superblock.free_inodes, inodes_before);

        fs.unlink("b").unwrap();
        assert_eq!(fs.stat_file("b"), Err(FsError::ENOENT));
        let inode = inode_table::read(id, &mut fs.device, &fs.superblock, &fs.pool).unwrap();
        assert_eq!(inode.nlink, 0);
        assert_eq!(fs.superblock.free_inodes, inodes_before);

        fs.close_fd(fd).unwrap();

        assert!(fs.opened_inodes.is_empty());
        assert_eq!(counters(&fs), (inodes_before + 1, blocks_before));
        assert_eq!(fs.ls("").unwrap().len(), 2);
        assert_clean(&mut fs);
    }

    #[test]
    fn seek_sets_offset_only_for_given_fd(){
        let mut fs = setup("seek_sets_offset_only_for_given_fd");

        let id_a = fs.create_file("a", 0o644).unwrap();
        let id_b = fs.create_file("b", 0o644).unwrap();
        let fd_a = fs.open_fd("a", R).unwrap();
        let fd_b = fs.open_fd("b", R).unwrap();

        fs.seek_fd(fd_a, 100).unwrap();

        assert_eq!(fs.opened_files[fd_a], Some(OpenedFile { inode_id: id_a, offset: 100, flags: R }));
        assert_eq!(fs.opened_files[fd_b], Some(OpenedFile { inode_id: id_b, offset: 0, flags: R }));
        assert_eq!(fs.pool.in_use(), 0);
    }

    #[test]
    fn seek_invalid_fd_returns_err_and_changes_nothing(){
        let mut fs = setup("seek_invalid_fd_returns_err_and_changes_nothing");

        assert_eq!(fs.seek_fd(0, 10), Err(FsError::EINVAL));

        fs.create_file("a", 0o644).unwrap();
        fs.create_file("b", 0o644).unwrap();
        fs.open_fd("a", R).unwrap();
        fs.open_fd("b", R).unwrap();
        fs.close_fd(0).unwrap();

        let files_before = fs.opened_files.clone();
        let inodes_before = fs.opened_inodes.clone();

        assert_eq!(fs.seek_fd(0, 10), Err(FsError::EINVAL));
        assert_eq!(fs.seek_fd(100, 10), Err(FsError::EINVAL));

        assert_eq!(fs.opened_files, files_before);
        assert_eq!(fs.opened_inodes, inodes_before);
        assert_eq!(fs.pool.in_use(), 0);
    }

    #[test]
    fn seek_two_fds_of_same_file_have_independent_offsets(){
        let mut fs = setup("seek_two_fds_of_same_file_have_independent_offsets");

        let id = fs.create_file("a", 0o644).unwrap();
        let fd1 = fs.open_fd("a", R).unwrap();
        let fd2 = fs.open_fd("a", R).unwrap();

        fs.seek_fd(fd1, 5).unwrap();
        fs.seek_fd(fd2, 50).unwrap();

        assert_eq!(fs.opened_files[fd1], Some(OpenedFile { inode_id: id, offset: 5, flags: R }));
        assert_eq!(fs.opened_files[fd2], Some(OpenedFile { inode_id: id, offset: 50, flags: R }));
        assert_eq!(fs.opened_inodes.get(&id), Some(&2));
        assert_eq!(fs.pool.in_use(), 0);
    }

    #[test]
    fn seek_twice_overwrites_offset(){
        let mut fs = setup("seek_twice_overwrites_offset");

        let id = fs.create_file("a", 0o644).unwrap();
        let fd = fs.open_fd("a", R).unwrap();

        fs.seek_fd(fd, 1000).unwrap();
        fs.seek_fd(fd, 7).unwrap();
        assert_eq!(fs.opened_files[fd], Some(OpenedFile { inode_id: id, offset: 7, flags: R }));

        fs.seek_fd(fd, 0).unwrap();
        assert_eq!(fs.opened_files[fd], Some(OpenedFile { inode_id: id, offset: 0, flags: R }));
        assert_eq!(fs.pool.in_use(), 0);
    }

    #[test]
    fn seek_does_not_touch_disk_state(){
        let mut fs = setup("seek_does_not_touch_disk_state");

        let id = fs.create_file("a", 0o644).unwrap();
        let fd = fs.open_fd("a", R).unwrap();

        let inode_before = inode_table::read(id, &mut fs.device, &fs.superblock, &fs.pool).unwrap();
        let counters_before = counters(&fs);
        let opened_before = fs.opened_inodes.clone();

        fs.seek_fd(fd, 12345).unwrap();

        let inode_after = inode_table::read(id, &mut fs.device, &fs.superblock, &fs.pool).unwrap();
        assert_eq!(inode_after, inode_before);
        assert_eq!(counters(&fs), counters_before);
        assert_eq!(fs.opened_inodes, opened_before);
        assert_eq!(fs.pool.in_use(), 0);
    }

    #[test]
    fn reopened_slot_starts_with_zero_offset(){
        let mut fs = setup("reopened_slot_starts_with_zero_offset");

        let id = fs.create_file("a", 0o644).unwrap();
        let fd = fs.open_fd("a", R).unwrap();
        fs.seek_fd(fd, 500).unwrap();
        fs.close_fd(fd).unwrap();

        let fd2 = fs.open_fd("a", R).unwrap();
        assert_eq!(fd2, fd);
        assert_eq!(fs.opened_files[fd2], Some(OpenedFile { inode_id: id, offset: 0, flags: R }));
        assert_eq!(fs.pool.in_use(), 0);
    }

    #[test]
    fn seek_works_on_unlinked_opened_file(){
        let mut fs = setup("seek_works_on_unlinked_opened_file");

        let id = fs.create_file("a", 0o644).unwrap();
        let fd = fs.open_fd("a", R).unwrap();
        fs.unlink("a").unwrap();

        assert_eq!(fs.seek_fd(fd, 42), Ok(()));
        assert_eq!(fs.opened_files[fd], Some(OpenedFile { inode_id: id, offset: 42, flags: R }));

        fs.close_fd(fd).unwrap();
        assert_eq!(fs.seek_fd(fd, 1), Err(FsError::EINVAL));
        assert_eq!(fs.pool.in_use(), 0);
    }

    #[test]
    fn write_file_returns_written_and_moves_offset(){
        let mut fs = setup("write_file_returns_written_and_moves_offset");

        let id = fs.create_file("a", 0o644).unwrap();
        let fd = fs.open_fd("a", R | W).unwrap();
        let text = "Hello, my name is Nastya".as_bytes();
        let written = fs.write_fd(fd, text).unwrap();

        assert_eq!(written, text.len() as u64);
        assert_eq!(fs.opened_files[fd], Some(OpenedFile { inode_id: id, offset: written, flags: R | W }));
        assert_eq!(fs.pool.in_use(), 0);
    }

    #[test]
    fn two_writes_in_row_append_offset(){
        let mut fs = setup("two_writes_in_row_append_offset");

        let id = fs.create_file("a", 0o644).unwrap();
        let fd = fs.open_fd("a", R | W).unwrap();
        let text = "Hello".as_bytes();
        let text2 = "World".as_bytes();

        fs.write_fd(fd, text).unwrap();
        assert_eq!(fs.opened_files[fd], Some(OpenedFile { inode_id: id, offset: text.len() as u64, flags: R | W }));

        fs.write_fd(fd, text2).unwrap();
        assert_eq!(fs.opened_files[fd], Some(OpenedFile { inode_id: id, offset: (text.len() + text2.len()) as u64, flags: R | W }));
        assert_eq!(fs.pool.in_use(), 0);
    }

    #[test]
    fn write_empty_buff_changes_nothing(){
        let mut fs = setup("write_empty_buff_changes_nothing");

        assert_eq!(fs.write_fd(0, b""), Err(FsError::EINVAL));

        fs.create_file("a", 0o644).unwrap();
        fs.create_file("b", 0o644).unwrap();
        fs.open_fd("a", R | W).unwrap();
        fs.open_fd("b", R | W).unwrap();
        fs.close_fd(0).unwrap();

        let files_before = fs.opened_files.clone();
        let blocks_before = fs.superblock.free_blocks;

        assert_eq!(fs.write_fd(0, b"x"), Err(FsError::EINVAL));
        assert_eq!(fs.write_fd(100, b"x"), Err(FsError::EINVAL));

        assert_eq!(fs.opened_files, files_before);
        assert_eq!(fs.superblock.free_blocks, blocks_before);
        assert_eq!(fs.pool.in_use(), 0);
    }

    #[test]
    fn write_invalid_fd_returns_err_and_changes_nothing(){
        let mut fs = setup("write_invalid_fd_returns_err_and_changes_nothing");

        let id = fs.create_file("a", 0o644).unwrap();
        let fd = fs.open_fd("a", R | W).unwrap();
        fs.write_fd(fd, b"").unwrap();

        assert_eq!(fs.opened_files[fd], Some(OpenedFile { inode_id: id, offset: 0, flags: R | W }));
    }

    #[test]
    fn write_to_full_disk_is_partial_then_enospc(){
        let mut fs = setup_with("write_to_full_disk_is_partial_then_enospc", 2 * MIB, Some(32));

        let id = fs.create_file("a", 0o644).unwrap();
        let fd = fs.open_fd("a", R | W).unwrap();
        fs.write_fd(fd, b"old").unwrap();

        let huge = vec![0u8; 500 * BLOCK_SIZE];
        let written = fs.write_fd(fd, &huge).unwrap();

        assert!(written > 0 && written < huge.len() as u64);
        assert_eq!(fs.opened_files[fd], Some(OpenedFile { inode_id: id, offset: 3 + written, flags: R | W }));
        assert_eq!(fs.stat_file("a").unwrap().size, 3 + written);
        assert_eq!(fs.superblock.free_blocks, 0);

        let offset_before = fs.opened_files[fd];
        assert_eq!(fs.write_fd(fd, b"x"), Err(FsError::ENOSPC));
        assert_eq!(fs.opened_files[fd], offset_before);
        assert_eq!(fs.stat_file("a").unwrap().size, 3 + written);
        assert_eq!(fs.pool.in_use(), 0);
    }

    #[test]
    fn write_through_two_fds_has_independent_offsets_shared_size(){
        let mut fs = setup("write_through_two_fds_has_independent_offsets_shared_size");

        let id = fs.create_file("a", 0o644).unwrap();
        let fd1 = fs.open_fd("a", R | W).unwrap();
        let fd2 = fs.open_fd("a", R | W).unwrap();

        fs.write_fd(fd1, b"12345").unwrap();

        assert_eq!(fs.opened_files[fd1], Some(OpenedFile { inode_id: id, offset: 5, flags: R | W }));
        assert_eq!(fs.opened_files[fd2], Some(OpenedFile { inode_id: id, offset: 0, flags: R | W }));
        assert_eq!(fs.stat_file("a").unwrap().size, 5);
        assert_eq!(fs.pool.in_use(), 0);
    }

    #[test]
    fn write_to_unlinked_file_is_freed_on_close(){
        let mut fs = setup("write_to_unlinked_file_is_freed_on_close");
        let (inodes_before, blocks_before) = counters(&fs);

        fs.create_file("a", 0o644).unwrap();
        let fd = fs.open_fd("a", R | W).unwrap();
        fs.unlink("a").unwrap();
        fs.write_fd(fd, &vec![1u8; 3 * BLOCK_SIZE]).unwrap();
        assert_eq!(fs.superblock.free_blocks, blocks_before - 3);

        fs.close_fd(fd).unwrap();
        assert_eq!(counters(&fs), (inodes_before, blocks_before));
        assert_clean(&mut fs);
    }

    #[test]
    fn read_returns_written_data() {
        let mut fs = setup("read_returns_written_data");

        fs.create_file("a", 0o644).unwrap();
        let fd = fs.open_fd("a", R | W).unwrap();
        fs.write_fd(fd, b"Hello").unwrap();

        fs.seek_fd(fd, 0).unwrap();
        let mut buf = [0u8; 5];
        let n = fs.read_fd(fd, &mut buf).unwrap();

        assert_eq!(n, 5);
        assert_eq!(&buf, b"Hello");
        assert_eq!(fs.pool.in_use(), 0);
    }

    #[test]
    fn read_at_eof_returns_zero() {
        let mut fs = setup("read_at_eof_returns_zero");

        fs.create_file("a", 0o644).unwrap();
        let fd = fs.open_fd("a", R).unwrap();
        let mut buf = [0u8; 10];

        assert_eq!(fs.read_fd(fd, &mut buf).unwrap(), 0);
        assert_eq!(fs.pool.in_use(), 0);
    }

    #[test]
    fn read_only_descriptor_cannot_write_and_write_only_cannot_read(){
        let mut fs = setup("read_only_descriptor_cannot_write");

        fs.create_file("a", 0o644).unwrap();
        let ro = fs.open_fd("a", R).unwrap();
        let wo = fs.open_fd("a", W).unwrap();
        let before = counters(&fs);

        assert_eq!(fs.write_fd(ro, b"x"), Err(FsError::EACCES));
        let mut buf = [0u8; 1];
        assert_eq!(fs.read_fd(wo, &mut buf), Err(FsError::EACCES));

        assert_eq!(fs.stat_file("a").unwrap().size, 0);
        assert_eq!(counters(&fs), before);
        assert_eq!(fs.opened_files[ro].unwrap().offset, 0);
        assert_eq!(fs.opened_files[wo].unwrap().offset, 0);
        assert_eq!(fs.pool.in_use(), 0);
    }

    #[test]
    fn permissions_are_fixed_at_open_time(){
        let mut fs = setup("permissions_are_fixed_at_open_time");

        fs.create_file("a", 0o600).unwrap();
        let fd = fs.open_fd("a", R | W).unwrap();
        fs.write_fd(fd, b"hi").unwrap();
        fs.seek_fd(fd, 0).unwrap();

        fs.set_user(USER); 
        let mut buf = [0u8; 2];
        assert_eq!(fs.read_fd(fd, &mut buf), Ok(2));
        assert_eq!(&buf, b"hi");
        assert_eq!(fs.open_fd("a", R), Err(FsError::EACCES));
    }

    #[test]
    fn big_write_does_not_overflow_journal(){
      
        let mut fs = setup("big_write_does_not_overflow_journal");

        fs.create_file("a", 0o644).unwrap();
        let fd = fs.open_fd("a", R | W).unwrap();
        let data = vec![5u8; 100 * BLOCK_SIZE];

        assert_eq!(fs.write_fd(fd, &data).unwrap(), data.len() as u64);
        fs.close_fd(fd).unwrap();
        assert_clean(&mut fs);
    }

    #[test]
    fn truncate_grow_empty_file_creates_no_blocks(){
        let mut fs = setup("truncate_grow_empty_file_creates_no_blocks");

        fs.create_file("a", 0o644).unwrap();
        let blocks_before = fs.superblock.free_blocks;

        fs.truncate("a", 3 * BLOCK_SIZE as u64 + 100).unwrap();

        let inode = fs.stat_file("a").unwrap();
        assert_eq!(inode.size, 3 * BLOCK_SIZE as u64 + 100);
        assert_eq!(inode.direct, [0u32; 12]);
        assert_eq!(fs.superblock.free_blocks, blocks_before);
        assert_clean(&mut fs);
    }

    #[test]
    fn truncate_grow_reads_zeros(){
        let mut fs = setup("truncate_grow_reads_zeros");

        fs.create_file("a", 0o644).unwrap();
        let fd = fs.open_fd("a", R | W).unwrap();
        fs.truncate("a", 2 * BLOCK_SIZE as u64).unwrap();

        let mut buf = [0xFFu8; 2 * BLOCK_SIZE];
        let n = fs.read_fd(fd, &mut buf).unwrap();

        assert_eq!(n, 2 * BLOCK_SIZE as u64);
        assert!(buf.iter().all(|&b| b == 0));
        assert_eq!(fs.pool.in_use(), 0);
    }

    #[test]
    fn truncate_grow_keeps_old_data_and_zero_fills(){
        let mut fs = setup("truncate_grow_keeps_old_data_and_zero_fills");

        fs.create_file("a", 0o644).unwrap();
        let fd = fs.open_fd("a", R | W).unwrap();
        fs.write_fd(fd, "Hello".as_bytes()).unwrap();
        let blocks_after_write = fs.superblock.free_blocks;

        fs.truncate("a", 3 * BLOCK_SIZE as u64).unwrap();
        assert_eq!(fs.superblock.free_blocks, blocks_after_write);

        fs.seek_fd(fd, 0).unwrap();
        let mut buf = [0xFFu8; 3 * BLOCK_SIZE];
        let n = fs.read_fd(fd, &mut buf).unwrap();

        assert_eq!(n, 3 * BLOCK_SIZE as u64);
        assert_eq!(&buf[..5], b"Hello");
        assert!(buf[5..].iter().all(|&b| b == 0));
        assert_eq!(fs.pool.in_use(), 0);
    }

    #[test]
    fn truncate_shrink_frees_blocks_and_keeps_head(){
        let mut fs = setup("truncate_shrink_frees_blocks_and_keeps_head");

        fs.create_file("a", 0o644).unwrap();
        let fd = fs.open_fd("a", R | W).unwrap();
        let blocks_before = fs.superblock.free_blocks;

        let data = [0xAAu8; 3 * BLOCK_SIZE];
        fs.write_fd(fd, &data).unwrap();
        assert_eq!(fs.superblock.free_blocks, blocks_before - 3);

        let new_size = BLOCK_SIZE + 10;
        fs.truncate("a", new_size as u64).unwrap();

        assert_eq!(fs.stat_file("a").unwrap().size, new_size as u64);
        assert_eq!(fs.superblock.free_blocks, blocks_before - 2);

        fs.seek_fd(fd, 0).unwrap();
        let mut buf = [0u8; 3 * BLOCK_SIZE];
        let n = fs.read_fd(fd, &mut buf).unwrap();

        assert_eq!(n, new_size as u64);
        assert_eq!(&buf[..new_size], &data[..new_size]);
        assert_eq!(fs.pool.in_use(), 0);
    }

    #[test]
    fn truncate_to_zero_frees_all_blocks(){
        let mut fs = setup("truncate_to_zero_frees_all_blocks");

        fs.create_file("a", 0o644).unwrap();
        let fd = fs.open_fd("a", R | W).unwrap();
        let blocks_before = fs.superblock.free_blocks;

        fs.write_fd(fd, &vec![7u8; 3 * BLOCK_SIZE]).unwrap();
        fs.truncate("a", 0).unwrap();

        let inode = fs.stat_file("a").unwrap();
        assert_eq!(inode.size, 0);
        assert_eq!(inode.direct, [0u32; 12]);
        assert_eq!(inode.nlink, 1);
        assert_eq!(fs.superblock.free_blocks, blocks_before);
        assert_eq!(fs.pool.in_use(), 0);
    }

    #[test]
    fn truncate_shrink_frees_indirect_block_too(){
        let mut fs = setup("truncate_shrink_frees_indirect_block_too");

        fs.create_file("a", 0o644).unwrap();
        let fd = fs.open_fd("a", R | W).unwrap();
        let blocks_before = fs.superblock.free_blocks;

        fs.write_fd(fd, &[1u8; 20 * BLOCK_SIZE]).unwrap();
        assert_eq!(fs.superblock.free_blocks, blocks_before - 21);

        fs.truncate("a", 5 * BLOCK_SIZE as u64).unwrap();
        assert_eq!(fs.superblock.free_blocks, blocks_before - 5);
        assert_eq!(fs.stat_file("a").unwrap().single_indirect, 0);

        fs.truncate("a", 0).unwrap();
        assert_eq!(fs.superblock.free_blocks, blocks_before);
        assert_eq!(fs.pool.in_use(), 0);
    }

    #[test]
    fn truncate_to_same_size_changes_nothing(){
        let mut fs = setup("truncate_to_same_size_changes_nothing");

        fs.create_file("a", 0o644).unwrap();
        let fd = fs.open_fd("a", R | W).unwrap();
        fs.write_fd(fd, b"Hello").unwrap();

        let inode_before = fs.stat_file("a").unwrap();
        let blocks_before = fs.superblock.free_blocks;

        fs.truncate("a", 5).unwrap();

        assert_eq!(fs.stat_file("a").unwrap(), inode_before);
        assert_eq!(fs.superblock.free_blocks, blocks_before);
        assert_eq!(fs.pool.in_use(), 0);
    }

    #[test]
    fn truncate_returns_errors_and_changes_nothing(){
        let mut fs = setup("truncate_returns_errors_and_changes_nothing");

        fs.create_file("a", 0o644).unwrap();
        let fd = fs.open_fd("a", R | W).unwrap();
        fs.write_fd(fd, b"Hello").unwrap();

        let inode_before = fs.stat_file("a").unwrap();
        let root_before = fs.stat_file(".").unwrap();
        let blocks_before = fs.superblock.free_blocks;

        assert_eq!(fs.truncate("nope", 10), Err(FsError::ENOENT));
        assert_eq!(fs.truncate(".", 0), Err(FsError::EISDIR));
        assert_eq!(fs.truncate("..", 0), Err(FsError::EISDIR));
        assert_eq!(fs.truncate("a", u64::MAX), Err(FsError::EFBIG));

        assert_eq!(fs.stat_file("a").unwrap(), inode_before);
        assert_eq!(fs.stat_file(".").unwrap(), root_before);
        assert_eq!(fs.superblock.free_blocks, blocks_before);
        assert_eq!(fs.pool.in_use(), 0);
    }

    #[test]
    fn truncate_with_two_names_changes_both(){
        let mut fs = setup("truncate_with_two_names_changes_both");

        fs.create_file("a", 0o644).unwrap();
        fs.link("a", "b").unwrap();

        fs.truncate("b", 777).unwrap();

        assert_eq!(fs.stat_file("a").unwrap().size, 777);
        assert_eq!(fs.stat_file("b").unwrap().size, 777);
        assert_eq!(fs.pool.in_use(), 0);
    }

    #[test]
    fn unlink_and_close_after_truncate_free_everything(){
        let mut fs = setup("unlink_and_close_after_truncate_free_everything");
        let before = counters(&fs);

        fs.create_file("a", 0o644).unwrap();
        let fd = fs.open_fd("a", R | W).unwrap();
        fs.write_fd(fd, &[3u8; 4 * BLOCK_SIZE]).unwrap();
        fs.truncate("a", 2 * BLOCK_SIZE as u64).unwrap();
        fs.truncate("a", 6 * BLOCK_SIZE as u64).unwrap();

        fs.unlink("a").unwrap();
        fs.close_fd(fd).unwrap();

        assert_eq!(counters(&fs), before);
        assert_clean(&mut fs);
    }

    #[test]
    fn big_file_with_double_indirect_is_freed_by_truncate_and_unlink(){
        let mut fs = setup_with("big_file_double_indirect", 16 * MIB, None);
        let before = counters(&fs);

        fs.create_file("big", 0o644).unwrap();
        let fd = fs.open_fd("big", R | W).unwrap();
        let blocks = 12 + 1024 + 5;
        assert_eq!(fs.write_fd(fd, &vec![1u8; blocks * BLOCK_SIZE]).unwrap(), (blocks * BLOCK_SIZE) as u64);
        assert_ne!(fs.stat_file("big").unwrap().double_indirect, 0);
        assert_clean(&mut fs);

        fs.truncate("big", 0).unwrap();
        assert_eq!(fs.stat_file("big").unwrap().double_indirect, 0);
        assert_eq!(counters(&fs), (before.0 - 1, before.1));

        fs.close_fd(fd).unwrap();
        fs.unlink("big").unwrap();
        assert_eq!(counters(&fs).1, before.1);
        assert_clean(&mut fs);
    }

    #[test]
    fn symlink_created_correctly(){
        let mut fs = setup("symlink_created_correctly");

        mk_node_tree(&mut fs.device, &fs.pool, &mut fs.superblock);

        fs.create_file("/a/file", 0o644).unwrap();
        fs.symlink("/a/file", "/a/b/symlink").unwrap();

        let mut inode = fs.stat_file("/a/b/symlink").unwrap();
        assert_eq!(inode.inode_type, Type::Symlink);
        assert_ne!(inode.direct[0], 0);
        let mut buff = [0u8; "/a/file".len()];
        read_file(&mut fs.device, &fs.pool, &mut fs.superblock, &mut inode, 0, &mut buff[..]).unwrap();
        assert_eq!(&buff, b"/a/file");
        assert_eq!(fs.pool.in_use(), 0)
    }

    #[test]
    fn symlink_target_length_limits(){
        let mut fs = setup("symlink_target_length_limits");
        let before = counters(&fs);

        assert_eq!(fs.symlink("", "empty"), Err(FsError::EINVAL));
        assert_eq!(fs.symlink(&"a".repeat(BLOCK_SIZE + 1), "long"), Err(FsError::ENAMETOOLONG));

        assert_eq!(counters(&fs), before);
        assert_eq!(fs.ls(".").unwrap().len(), 2);

        fs.symlink(&"a".repeat(BLOCK_SIZE), "max").unwrap();
        assert_eq!(fs.stat_file("max").unwrap().size, BLOCK_SIZE as u64);
        assert_clean(&mut fs);
    }

    #[test]
    fn symlink_with_existing_name_returns_eexist_and_changes_nothing(){
        let mut fs = setup("symlink_with_existing_name_returns_eexist");

        fs.create_file("file", 0o644).unwrap();
        fs.symlink("target", "link").unwrap();
        let before = counters(&fs);

        assert_eq!(fs.symlink("other", "file"), Err(FsError::EEXIST));
        assert_eq!(fs.symlink("other", "link"), Err(FsError::EEXIST));

        assert_eq!(counters(&fs), before);
        assert_eq!(fs.stat_file("link").unwrap().size, "target".len() as u64);
        assert_clean(&mut fs);
    }

    #[test]
    fn symlink_with_invalid_path_changes_nothing(){
        let mut fs = setup("symlink_with_invalid_path_changes_nothing");
        let before = counters(&fs);

        assert_eq!(fs.symlink("target", "link/"), Err(FsError::EINVAL));
        assert_eq!(fs.symlink("target", ""), Err(FsError::EINVAL));
        assert_eq!(fs.symlink("target", "nope/link"), Err(FsError::ENOENT));

        assert_eq!(counters(&fs), before);
        assert_eq!(fs.ls(".").unwrap().len(), 2);
        assert_eq!(fs.pool.in_use(), 0);
    }

    #[test]
    fn unlink_symlink_frees_inode_and_block(){
        let mut fs = setup("unlink_symlink_frees_inode_and_block");
        let before = counters(&fs);

        let id = fs.symlink("target", "link").unwrap();
        fs.unlink("link").unwrap();

        assert_eq!(fs.stat_file("link"), Err(FsError::ENOENT));
        let inode = inode_table::read(id, &mut fs.device, &fs.superblock, &fs.pool).unwrap();
        assert_eq!(inode.inode_type, Type::Free);
        assert_eq!(counters(&fs), before);
        assert_eq!(fs.ls(".").unwrap().len(), 2);
        assert_clean(&mut fs);
    }

    #[test]
    fn symlink_loop_returns_eloop_and_dangling_symlink_is_created(){
        let mut fs = setup("symlink_loop_returns_eloop");

        fs.symlink("b", "a").unwrap();
        fs.symlink("a", "b").unwrap();
        fs.symlink("/nowhere", "dangling").unwrap();

        assert_eq!(fs.open_fd("a", R), Err(FsError::ELOOP));
        assert_eq!(fs.open_fd("dangling", R), Err(FsError::ENOENT));
        assert_eq!(fs.pool.in_use(), 0);
    }

    #[test]
    fn ls_after_mkdir_returns_dot_and_dotdot() {
        let mut fs = setup("ls_after_mkdir_returns_dot_and_dotdot");

        let created = fs.mkdir("dir", 0o755).unwrap();
        let list = fs.ls("dir").unwrap();
        assert_eq!(list.len(), 2);
        assert_eq!(list[0], (created, ".".to_string()));
        assert_eq!(list[1], (ROOT_INODE, "..".to_string()));
        assert_eq!(fs.pool.in_use(), 0);
    }

    #[test]
    fn nested_paths_works() {
        let mut fs = setup("nested_paths_works");

        fs.mkdir("dir", 0o755).unwrap();
        let id2 = fs.mkdir("/dir/a", 0o755).unwrap();
        assert_eq!(fs.mkdir("dir/a/", 0o755), Err(FsError::EEXIST));

        let list = fs.ls("dir").unwrap();
        assert_eq!(list.len(), 3);
        assert_eq!(list[2], (id2, "a".to_string()));
    }

    #[test]
    fn creating_existing_dir_returns_err() {
        let mut fs = setup("creating_existing_dir_returns_err");

        fs.mkdir("dir", 0o755).unwrap();
        fs.mkdir("/dir/a", 0o755).unwrap();
        let nlink_before = fs.stat_file("dir").unwrap().nlink;

        assert_eq!(fs.mkdir("dir/a/", 0o755), Err(FsError::EEXIST));
        assert_eq!(fs.mkdir("/", 0o755), Err(FsError::EEXIST));
        assert_eq!(fs.mkdir(".", 0o755), Err(FsError::EEXIST));
        assert_eq!(fs.mkdir("..", 0o755), Err(FsError::EEXIST));

        assert_eq!(fs.stat_file("dir").unwrap().nlink, nlink_before);
        assert_eq!(fs.ls("dir").unwrap().len(), 3);
    }

    #[test]
    fn mkdir_returns_correct_errors(){
        let mut fs = setup("mkdir_returns_correct_errors");

        fs.mkdir("dir", 0o755).unwrap();
        fs.mkdir("dir/a", 0o755).unwrap();
        fs.mkdir("dir/a/b", 0o755).unwrap();
        fs.create_file("file", 0o644).unwrap();

        assert_eq!(fs.mkdir("/dir/c/b/k", 0o755), Err(FsError::ENOENT));
        assert_eq!(fs.mkdir("file/a/b", 0o755), Err(FsError::ENOTDIR));
        assert_eq!(fs.mkdir("", 0o755), Err(FsError::EINVAL));
    }

    #[test]
    fn rollback_works(){
        let mut fs = setup("rollback_works");

        fs.mkdir("dir", 0o755).unwrap();
        let before = counters(&fs);
        let nlink_before = fs.stat_file("dir").unwrap().nlink;

        assert_eq!(fs.mkdir(&format!("/dir/{}", "a".repeat(60)), 0o755), Err(FsError::ENAMETOOLONG));
        assert_eq!(counters(&fs), before);
        assert_eq!(fs.stat_file("dir").unwrap().nlink, nlink_before);
        assert_clean(&mut fs);
    }

    #[test]
    fn rmdir_removes_dir_and_restores_state(){
        let mut fs = setup("rmdir_removes_dir_and_restores_state");

        let before = counters(&fs);
        let nlink_before = fs.stat_file("/").unwrap().nlink;

        let id = fs.mkdir("dir", 0o755).unwrap();
        fs.rmdir("dir").unwrap();

        assert_eq!(fs.stat_file("dir"), Err(FsError::ENOENT));
        let inode = inode_table::read(id, &mut fs.device, &fs.superblock, &fs.pool).unwrap();
        assert_eq!(inode.inode_type, Type::Free);
        assert_eq!(counters(&fs), before);
        assert_eq!(fs.stat_file("/").unwrap().nlink, nlink_before);
        assert_eq!(fs.ls(".").unwrap().len(), 2);
        assert_clean(&mut fs);
    }

    #[test]
    fn rmdir_allows_recreating_same_name(){
        let mut fs = setup("rmdir_allows_recreating_same_name");

        fs.mkdir("dir", 0o755).unwrap();
        fs.rmdir("dir").unwrap();
        let id = fs.mkdir("dir", 0o755).unwrap();

        assert_eq!(fs.ls("dir").unwrap().len(), 2);
        assert_eq!(fs.stat_file("dir").unwrap().inode_type, Type::Dir);
        assert_eq!(fs.ls(".").unwrap().last().unwrap(), &(id, "dir".to_string()));
        assert_eq!(fs.pool.in_use(), 0);
    }

    #[test]
    fn rmdir_non_empty_returns_enotempty_and_changes_nothing(){
        let mut fs = setup("rmdir_non_empty_returns_enotempty_and_changes_nothing");

        fs.mkdir("dir", 0o755).unwrap();
        fs.mkdir("dir/sub", 0o755).unwrap();
        fs.create_file("dir/file", 0o644).unwrap();
        fs.symlink("target", "dir/link").unwrap();

        let (inodes_before, blocks_before) = counters(&fs);
        let nlink_before = fs.stat_file("/").unwrap().nlink;

        assert_eq!(fs.rmdir("dir"), Err(FsError::ENOTEMPTY));
        assert_eq!(fs.rmdir("dir/sub"), Ok(()));
        assert_eq!(fs.rmdir("dir"), Err(FsError::ENOTEMPTY));

        assert_eq!(counters(&fs), (inodes_before + 1, blocks_before + 1));
        assert_eq!(fs.stat_file("/").unwrap().nlink, nlink_before);
        assert_eq!(fs.ls("dir").unwrap().len(), 4);
        assert_clean(&mut fs);
    }

    #[test]
    fn rmdir_on_file_and_symlink_returns_enotdir(){
        let mut fs = setup("rmdir_on_file_and_symlink_returns_enotdir");

        fs.mkdir("dir", 0o755).unwrap();
        fs.create_file("file", 0o644).unwrap();
        fs.symlink("dir", "link").unwrap();
        let before = counters(&fs);

        assert_eq!(fs.rmdir("file"), Err(FsError::ENOTDIR));
        assert_eq!(fs.rmdir("link"), Err(FsError::ENOTDIR));

        assert_eq!(counters(&fs), before);
        assert_eq!(fs.ls(".").unwrap().len(), 5);
        assert_eq!(fs.pool.in_use(), 0);
    }

    #[test]
    fn rmdir_missing_path_returns_enoent(){
        let mut fs = setup("rmdir_missing_path_returns_enoent");

        fs.mkdir("dir", 0o755).unwrap();

        assert_eq!(fs.rmdir("nope"), Err(FsError::ENOENT));
        assert_eq!(fs.rmdir("dir/nope"), Err(FsError::ENOENT));
        assert_eq!(fs.rmdir("nope/a/b"), Err(FsError::ENOENT));

        assert_eq!(fs.ls(".").unwrap().len(), 3);
        assert_eq!(fs.pool.in_use(), 0);
    }

    #[test]
    fn rmdir_invalid_targets_return_einval_and_change_nothing(){
        let mut fs = setup("rmdir_invalid_targets_return_einval_and_change_nothing");

        fs.mkdir("dir", 0o755).unwrap();
        fs.mkdir("dir/a", 0o755).unwrap();
        fs.rmdir("dir/a").unwrap();

        let before = counters(&fs);
        let nlink_before = fs.stat_file("/").unwrap().nlink;

        for path in ["", "/", ".", "..", "dir/.", "dir/.."] {
            assert_eq!(fs.rmdir(path), Err(FsError::EINVAL), "{}", path);
        }

        assert_eq!(counters(&fs), before);
        assert_eq!(fs.stat_file("/").unwrap().nlink, nlink_before);
        assert_eq!(fs.ls("/").unwrap().len(), 3);
        assert_eq!(fs.pool.in_use(), 0);
    }

    #[test]
    fn cd_relative_path_changes_where_files_are_created(){
        let mut fs = setup("cd_relative_path_changes_where_files_are_created");

        let a = fs.mkdir("a", 0o755).unwrap();
        fs.cd("a").unwrap();
        assert_eq!(fs.cwd, a);

        let b = fs.create_file("b", 0o644).unwrap();

        assert_eq!(fs.ls("/a").unwrap().last().unwrap(), &(b, "b".to_string()));
        assert_eq!(fs.ls("/").unwrap().len(), 3);
        assert_eq!(fs.pool.in_use(), 0);
    }

    #[test]
    fn cd_dotdot_and_root_work(){
        let mut fs = setup("cd_dotdot_and_root_work");

        let a = fs.mkdir("a", 0o755).unwrap();
        fs.mkdir("a/b", 0o755).unwrap();

        fs.cd("/a/b").unwrap();
        fs.cd("..").unwrap();
        assert_eq!(fs.cwd, a);

        fs.cd("..").unwrap();
        assert_eq!(fs.cwd, ROOT_INODE);

        fs.cd("a/b").unwrap();
        fs.cd("/").unwrap();
        assert_eq!(fs.cwd, ROOT_INODE);
        assert_eq!(fs.pool.in_use(), 0);
    }

    #[test]
    fn cd_through_symlink_to_dir(){
        let mut fs = setup("cd_through_symlink_to_dir");

        let dir = fs.mkdir("dir", 0o755).unwrap();
        fs.symlink("/dir", "link").unwrap();

        fs.cd("link").unwrap();
        assert_eq!(fs.cwd, dir);

        let f = fs.create_file("f", 0o644).unwrap();
        assert_eq!(fs.ls("/dir").unwrap().last().unwrap(), &(f, "f".to_string()));
        assert_eq!(fs.pool.in_use(), 0);
    }

    #[test]
    fn cd_invalid_path_returns_err_and_keeps_cwd(){
        let mut fs = setup("cd_invalid_path_returns_err_and_keeps_cwd");

        let a = fs.mkdir("a", 0o755).unwrap();
        fs.create_file("a/file", 0o644).unwrap();
        fs.cd("a").unwrap();

        assert_eq!(fs.cd("file"), Err(FsError::ENOTDIR));
        assert_eq!(fs.cwd, a);
        assert_eq!(fs.cd("nope"), Err(FsError::ENOENT));
        assert_eq!(fs.cwd, a);
        assert_eq!(fs.cd("/a/nope/b"), Err(FsError::ENOENT));
        assert_eq!(fs.cwd, a);
        assert_eq!(fs.pool.in_use(), 0);
    }

    #[test]
    fn absolute_paths_work_after_cd(){
        let mut fs = setup("absolute_paths_work_after_cd");

        fs.mkdir("a", 0o755).unwrap();
        let b = fs.mkdir("a/b", 0o755).unwrap();
        fs.cd("a/b").unwrap();

        let x = fs.create_file("/x", 0o644).unwrap();

        assert_eq!(fs.stat_file("/a/b").unwrap().id, b);
        assert_eq!(fs.stat_file("/x").unwrap().id, x);
        assert_eq!(fs.ls("/").unwrap().last().unwrap(), &(x, "x".to_string()));
        assert_eq!(fs.ls("").unwrap().len(), 2);
        assert_eq!(fs.pool.in_use(), 0);
    }

    #[test]
    fn modifying_dir_without_write_returns_eacces_and_changes_nothing(){
        let mut fs = setup("modifying_dir_without_write");
        fs.mkdir("ro", 0o755).unwrap();
        fs.create_file("ro/f", 0o666).unwrap();
        fs.create_file("outside", 0o666).unwrap();

        fs.set_user(USER);
        let before = counters(&fs);

        assert_eq!(fs.create_file("ro/new", 0o644), Err(FsError::EACCES));
        assert_eq!(fs.mkdir("ro/d", 0o755), Err(FsError::EACCES));
        assert_eq!(fs.symlink("target", "ro/l"), Err(FsError::EACCES));
        assert_eq!(fs.link("outside", "ro/hard"), Err(FsError::EACCES));
        assert_eq!(fs.unlink("ro/f"), Err(FsError::EACCES));
        assert_eq!(fs.rmdir("ro/sub"), Err(FsError::EACCES));

        assert_eq!(counters(&fs), before);
        assert_eq!(fs.stat_file("outside").unwrap().nlink, 1);
        fs.set_user(ROOT_USER);
        assert_eq!(fs.ls("ro").unwrap().len(), 3);
        assert_clean(&mut fs);
    }

    #[test]
    fn ls_needs_read_and_cd_needs_exec(){
        let mut fs = setup("ls_needs_read_and_cd_needs_exec");
        let no_read = fs.mkdir("no_read", 0o711).unwrap();
        fs.mkdir("no_exec", 0o744).unwrap();

        fs.set_user(USER);

        assert_eq!(fs.ls("no_read"), Err(FsError::EACCES));
        assert_eq!(fs.cd("no_read"), Ok(()));
        assert_eq!(fs.cwd, no_read);
        fs.cd("/").unwrap();

        assert_eq!(fs.ls("no_exec").unwrap().len(), 2);
        assert_eq!(fs.cd("no_exec"), Err(FsError::EACCES));
        assert_eq!(fs.cwd, ROOT_INODE);
        assert_eq!(fs.pool.in_use(), 0);
    }

    #[test]
    fn cd_checks_type_before_permission(){
        let mut fs = setup("cd_checks_type_before_permission");
        fs.create_file("f", 0o000).unwrap();
        fs.set_user(USER);

        assert_eq!(fs.cd("f"), Err(FsError::ENOTDIR));
        assert_eq!(fs.cwd, ROOT_INODE);
    }

    #[test]
    fn path_through_dir_without_exec_is_denied(){
        let mut fs = setup("path_through_dir_without_exec");
        fs.mkdir("secret", 0o700).unwrap();
        fs.create_file("secret/f", 0o666).unwrap();

        fs.set_user(USER);

        assert_eq!(fs.stat_file("secret/f"), Err(FsError::EACCES));
        assert_eq!(fs.open_fd("secret/f", R), Err(FsError::EACCES));
        assert_eq!(fs.truncate("secret/f", 0), Err(FsError::EACCES));
        assert_eq!(fs.create_file("secret/g", 0o644), Err(FsError::EACCES));
        assert_eq!(fs.pool.in_use(), 0);
    }

    #[test]
    fn file_access_depends_on_owner_and_other_class(){
        let mut fs = setup("file_access_depends_on");
        fs.mkdir("home", 0o777).unwrap();

        fs.set_user(USER);
        fs.create_file("home/f", 0o600).unwrap();
        fs.truncate("home/f", 100).unwrap();
        let fd = fs.open_fd("home/f", R).unwrap();
        fs.close_fd(fd).unwrap();

        fs.set_user(OTHER);
        assert_eq!(fs.truncate("home/f", 0), Err(FsError::EACCES));
        assert_eq!(fs.open_fd("home/f", R), Err(FsError::EACCES));
        assert_eq!(fs.stat_file("home/f").unwrap().size, 100);
        assert!(fs.opened_files.iter().all(|f| f.is_none()));
        assert!(fs.opened_inodes.is_empty());
        assert_eq!(fs.pool.in_use(), 0);
    }

    #[test]
    fn rmdir_without_read_on_target_works(){
        let mut fs = setup("rmdir_without_read_on_target");
        fs.set_user(USER);
        fs.mkdir("d", 0o300).unwrap();

        assert_eq!(fs.rmdir("d"), Ok(()));
        assert_eq!(fs.stat_file("d"), Err(FsError::ENOENT));
    }

    #[test]
    fn unlink_does_not_need_rights_on_the_file_itself(){
        let mut fs = setup("unlink_does_not_need_rights_on_the_file");
        fs.set_user(USER);
        fs.mkdir("d", 0o777).unwrap();
        fs.create_file("d/f", 0o000).unwrap();

        assert_eq!(fs.unlink("d/f"), Ok(()));
    }

    #[test]
    fn root_ignores_permission_bits(){
        let mut fs = setup("root_ignores_permission_bits");
        fs.mkdir("locked", 0o000).unwrap();

        fs.create_file("locked/f", 0o000).unwrap();
        fs.truncate("locked/f", 10).unwrap();
        let fd = fs.open_fd("locked/f", R | W).unwrap();
        fs.close_fd(fd).unwrap();
        fs.cd("locked").unwrap();
        assert_eq!(fs.ls("").unwrap().len(), 3);

        fs.cd("/").unwrap();
        fs.unlink("locked/f").unwrap();
        fs.rmdir("locked").unwrap();
        assert_eq!(fs.pool.in_use(), 0);
    }

    #[test]
    fn transaction_is_closed_after_success_and_after_error(){
        let mut fs = setup("transaction_is_closed");

        fs.create_file("a", 0o644).unwrap();
        assert!(!fs.device.active);

        assert_eq!(fs.create_file("a", 0o644), Err(FsError::EEXIST));
        assert!(!fs.device.active);
    }

    #[test]
    fn failed_operation_restores_superblock_in_memory_and_leaves_disk_clean(){
        let mut fs = setup("failed_operation_restores_superblock");
        fs.create_file("a", 0o644).unwrap();
        let sb_before = fs.superblock.clone();

        assert_eq!(fs.create_file(&"n".repeat(60), 0o644), Err(FsError::ENAMETOOLONG));
        assert_eq!(fs.symlink("t", &"n".repeat(60)), Err(FsError::ENAMETOOLONG));

        assert_eq!(fs.superblock, sb_before);
        assert_clean(&mut fs);
    }

    #[test]
    fn journal_slot_is_cleared_after_operation(){
        let mut fs = setup("journal_slot_is_cleared");
        let tx0 = fs.device.tx_id;
        fs.mkdir("d", 0o755).unwrap();
        fs.create_file("d/f", 0o644).unwrap();

        let js = fs.superblock.journal_start;
        let mut b = [0xFFu8; BLOCK_SIZE];
        fs.device.inner.read(commit_block(js), &mut b).unwrap();
        assert_eq!(b, [0u8; BLOCK_SIZE]);
        assert_eq!(fs.device.tx_id, tx0 + 2);
    }

    #[test]
    fn move_file_in_same_dir_renames_it(){
        let mut fs = setup("move_file_in_same_dir");

        let id = fs.create_file("a", 0o644).unwrap();
        let fd = fs.open_fd("a", R | W).unwrap();
        fs.write_fd(fd, b"data").unwrap();
        fs.close_fd(fd).unwrap();
        let before = counters(&fs);

        fs.move_file("a", "b").unwrap();

        assert_eq!(fs.stat_file("a"), Err(FsError::ENOENT));
        let inode = fs.stat_file("b").unwrap();
        assert_eq!((inode.id, inode.nlink, inode.size), (id, 1, 4));
        assert_eq!(counters(&fs), before);
        assert_clean(&mut fs);
    }

    #[test]
    fn move_file_returns_errors_and_changes_nothing(){
        let mut fs = setup("move_file_returns_errors");
        fs.create_file("a", 0o644).unwrap();
        fs.create_file("b", 0o644).unwrap();
        fs.create_file("file", 0o644).unwrap();
        fs.mkdir("d", 0o755).unwrap();
        let before = counters(&fs);

        assert_eq!(fs.move_file("nope", "x"), Err(FsError::ENOENT));
        assert_eq!(fs.move_file("a", "b"), Err(FsError::EEXIST));
        assert_eq!(fs.move_file("a", "d"), Err(FsError::EEXIST));
        assert_eq!(fs.move_file("a", "a"), Err(FsError::EEXIST));
        assert_eq!(fs.move_file("a", "nope/x"), Err(FsError::ENOENT));
        assert_eq!(fs.move_file("a", "file/x"), Err(FsError::ENOTDIR));
        assert_eq!(fs.move_file("a", &"n".repeat(60)), Err(FsError::ENAMETOOLONG));
        assert_eq!(fs.move_file("/", "x"), Err(FsError::EINVAL));
        assert_eq!(fs.move_file(".", "x"), Err(FsError::EINVAL));
        assert_eq!(fs.move_file("a", ".."), Err(FsError::EINVAL));

        assert_eq!(counters(&fs), before);
        assert_eq!(fs.ls("").unwrap().len(), 6);
        assert!(fs.stat_file("a").is_ok());
        assert_clean(&mut fs);
    }

    #[test]
    fn move_file_between_dirs_keeps_parents_nlink(){
        let mut fs = setup("move_file_between_dirs");
        let a = fs.mkdir("a", 0o755).unwrap();
        let b = fs.mkdir("b", 0o755).unwrap();
        let f = fs.create_file("a/f", 0o644).unwrap();
        let a_nlink = fs.stat_file("a").unwrap().nlink;
        let b_nlink = fs.stat_file("b").unwrap().nlink;

        fs.move_file("a/f", "b/g").unwrap();

        assert_eq!(fs.stat_file("a/f"), Err(FsError::ENOENT));
        assert_eq!(fs.stat_file("b/g").unwrap().id, f);
        assert_eq!(fs.stat_file("a").unwrap().nlink, a_nlink);
        assert_eq!(fs.stat_file("b").unwrap().nlink, b_nlink);
        assert_eq!(fs.ls("a").unwrap().len(), 2);
        assert_eq!(fs.ls("b").unwrap().last().unwrap(), &(f, "g".to_string()));
        assert_eq!((fs.stat_file("a").unwrap().id, fs.stat_file("b").unwrap().id), (a, b));
        assert_clean(&mut fs);
    }

    #[test]
    fn move_dir_between_parents_updates_dotdot_and_nlink(){
        let mut fs = setup("move_dir_between_parents");
        fs.mkdir("a", 0o755).unwrap();
        let b = fs.mkdir("b", 0o755).unwrap();
        let c = fs.mkdir("a/c", 0o755).unwrap();
        fs.create_file("a/c/f", 0o644).unwrap();
        let a_nlink = fs.stat_file("a").unwrap().nlink;
        let b_nlink = fs.stat_file("b").unwrap().nlink;

        fs.move_file("a/c", "b/c").unwrap();

        assert_eq!(fs.stat_file("a").unwrap().nlink, a_nlink - 1);
        assert_eq!(fs.stat_file("b").unwrap().nlink, b_nlink + 1);
        assert_eq!(fs.stat_file("a/c"), Err(FsError::ENOENT));
        assert_eq!(fs.stat_file("b/c").unwrap().id, c);
        assert!(fs.stat_file("b/c/f").is_ok());
        assert_eq!(fs.ls("b/c").unwrap()[1], (b, "..".to_string()));

        fs.cd("b/c").unwrap();
        fs.cd("..").unwrap();
        assert_eq!(fs.cwd, b);
        assert_clean(&mut fs);
    }

    #[test]
    fn move_dir_inside_same_parent_keeps_nlink(){
        let mut fs = setup("move_dir_inside_same_parent");
        let a = fs.mkdir("a", 0o755).unwrap();
        fs.mkdir("a/c", 0o755).unwrap();
        let root_nlink = fs.stat_file("/").unwrap().nlink;

        fs.move_file("a", "z").unwrap();

        assert_eq!(fs.stat_file("z").unwrap().id, a);
        assert_eq!(fs.stat_file("/").unwrap().nlink, root_nlink);
        assert_eq!(fs.ls("z").unwrap()[1], (ROOT_INODE, "..".to_string()));
        assert_clean(&mut fs);
    }

    #[test]
    fn move_dir_into_own_descendant_is_rejected(){
        let mut fs = setup("move_dir_into_own_descendant");
        fs.mkdir("a", 0o755).unwrap();
        fs.mkdir("a/b", 0o755).unwrap();
        fs.mkdir("a/b/c", 0o755).unwrap();
        fs.symlink("/a/b", "sl").unwrap();
        let before = counters(&fs);
        let a_nlink = fs.stat_file("a").unwrap().nlink;

        assert_eq!(fs.move_file("a", "a/x"), Err(FsError::EINVAL));
        assert_eq!(fs.move_file("a", "a/b/x"), Err(FsError::EINVAL));
        assert_eq!(fs.move_file("a", "a/b/c/x"), Err(FsError::EINVAL));
        assert_eq!(fs.move_file("a", "sl/x"), Err(FsError::EINVAL));

        assert_eq!(counters(&fs), before);
        assert_eq!(fs.stat_file("a").unwrap().nlink, a_nlink);
        assert_eq!(fs.ls("a").unwrap().len(), 3);
        assert_clean(&mut fs);
    }

    #[test]
    fn move_dir_to_name_with_same_prefix_is_allowed(){
        let mut fs = setup("move_dir_same_prefix");
        let a = fs.mkdir("a", 0o755).unwrap();

        fs.move_file("a", "ab").unwrap();

        assert_eq!(fs.stat_file("ab").unwrap().id, a);
        assert_clean(&mut fs);
    }

    #[test]
    fn move_dir_up_works(){
        let mut fs = setup("move_dir_up");
        fs.mkdir("a", 0o755).unwrap();
        fs.mkdir("a/b", 0o755).unwrap();
        let c = fs.mkdir("a/b/c", 0o755).unwrap();

        fs.move_file("a/b/c", "c").unwrap();

        assert_eq!(fs.stat_file("c").unwrap().id, c);
        assert_eq!(fs.ls("c").unwrap()[1], (ROOT_INODE, "..".to_string()));
        assert_clean(&mut fs);
    }

    #[test]
    fn move_symlink_moves_link_itself_and_hard_link_keeps_other_name(){
        let mut fs = setup("move_symlink_and_hardlink");
        fs.create_file("target", 0o644).unwrap();
        let s = fs.symlink("target", "sl").unwrap();
        fs.link("target", "hard").unwrap();

        fs.move_file("sl", "sl2").unwrap();
        fs.move_file("hard", "hard2").unwrap();

        assert_eq!(fs.stat_file("sl2").unwrap().id, s);
        assert_eq!(fs.stat_file("sl2").unwrap().inode_type, Type::Symlink);
        assert_eq!(fs.stat_file("target").unwrap().nlink, 2);
        assert_eq!(fs.stat_file("hard"), Err(FsError::ENOENT));
        assert_clean(&mut fs);
    }

    #[test]
    fn opened_fd_keeps_working_after_move(){
        let mut fs = setup("opened_fd_after_move");
        fs.create_file("a", 0o644).unwrap();
        let fd = fs.open_fd("a", R | W).unwrap();
        fs.write_fd(fd, b"hello").unwrap();

        fs.move_file("a", "b").unwrap();

        fs.seek_fd(fd, 0).unwrap();
        let mut buf = [0u8; 5];
        assert_eq!(fs.read_fd(fd, &mut buf).unwrap(), 5);
        assert_eq!(&buf, b"hello");
        fs.close_fd(fd).unwrap();
        assert_clean(&mut fs);
    }

    #[test]
    fn move_in_full_dir_block_does_not_lose_entries(){
        let mut fs = setup("move_in_full_dir_block");
        for n in 2..(BLOCK_SIZE / ENTRY_SIZE) {
            fs.create_file(&format!("data{}", n), 0o644).unwrap();
        }
        let entries_before = fs.ls("").unwrap().len();

        fs.move_file("data2", "renamed").unwrap();

        assert_eq!(fs.ls("").unwrap().len(), entries_before);
        assert_eq!(fs.stat_file("data2"), Err(FsError::ENOENT));
        assert!(fs.stat_file("renamed").is_ok());
        assert!(fs.stat_file("data3").is_ok());
        assert_clean(&mut fs);
    }

    #[test]
    fn move_without_write_on_parents_returns_eacces_and_changes_nothing(){
        let mut fs = setup("move_without_write_on_parents");
        fs.mkdir("ro", 0o755).unwrap();
        fs.create_file("ro/f", 0o666).unwrap();
        fs.create_file("x", 0o666).unwrap();
        let before = counters(&fs);

        fs.set_user(USER);
        assert_eq!(fs.move_file("ro/f", "ro/g"), Err(FsError::EACCES)); 
        assert_eq!(fs.move_file("x", "ro/x"), Err(FsError::EACCES));  

        fs.set_user(ROOT_USER);
        assert_eq!(counters(&fs), before);
        assert_eq!(fs.ls("ro").unwrap().len(), 3);
        assert!(fs.stat_file("x").is_ok());
        assert_clean(&mut fs);
    }

    #[test]
    fn unmount_sets_clean_flag_and_mount_clears_it(){
        let name = "unmount_sets_clean_flag";
        let fs = setup(name);
        drop(fs.unmount().unwrap());
        assert_eq!(raw_sb(name).clean_unmount, 1);

        let fs = remount(name).unwrap();
        assert_eq!(fs.superblock.clean_unmount, 0);
        assert_eq!(raw_sb(name).clean_unmount, 0);
        assert_eq!(fs.pool.in_use(), 0);
    }

    #[test]
    fn data_survives_unmount_and_mount(){
        let name = "data_survives_unmount_and_mount";
        let mut fs = setup(name);
        fs.mkdir("d", 0o755).unwrap();
        fs.create_file("d/f", 0o644).unwrap();
        let fd = fs.open_fd("d/f", R | W).unwrap();
        fs.write_fd(fd, b"hello").unwrap();
        fs.close_fd(fd).unwrap();
        fs.symlink("/d/f", "sl").unwrap();
        let sb_before = fs.superblock.clone();
        drop(fs.unmount().unwrap());

        let mut fs = remount(name).unwrap();
        assert_eq!(counters(&fs), (sb_before.free_inodes, sb_before.free_blocks));
        assert_eq!(fs.ls("d").unwrap().len(), 3);

        let fd = fs.open_fd("d/f", R).unwrap();
        let mut buf = [0u8; 5];
        assert_eq!(fs.read_fd(fd, &mut buf).unwrap(), 5);
        assert_eq!(&buf, b"hello");
        fs.close_fd(fd).unwrap();
        assert_clean(&mut fs);
    }

    #[test]
    fn mount_twice_in_a_row_is_stable(){
        let name = "mount_twice_in_a_row";
        let fs = setup(name);
        drop(fs.unmount().unwrap());

        let fs = remount(name).unwrap();
        let sb1 = fs.superblock.clone();
        drop(fs.unmount().unwrap());

        let mut fs = remount(name).unwrap();
        assert_eq!(fs.superblock, sb1);
        assert_clean(&mut fs);
    }

    #[test]
    fn crash_without_unmount_is_mountable_and_clean(){
        let name = "crash_without_unmount";
        let mut fs = setup(name);
        fs.create_file("a", 0o644).unwrap();
        fs.mkdir("b", 0o755).unwrap();
        drop(fs);
        assert_eq!(raw_sb(name).clean_unmount, 0);

        let mut fs = remount(name).unwrap();
        assert_eq!(fs.ls("").unwrap().len(), 4);
        assert_clean(&mut fs);
    }

    #[test]
    fn unmount_with_open_file_fails_and_keeps_dirty_flag(){
        let name = "unmount_with_open_file";
        let mut fs = setup(name);
        fs.create_file("a", 0o644).unwrap();
        let _fd = fs.open_fd("a", R).unwrap();

        assert!(fs.unmount().is_err());
        assert_eq!(raw_sb(name).clean_unmount, 0);
    }

    #[test]
    fn mount_rejects_bad_magic(){
        assert_rejected("mount_bad_magic", |sb| sb.magic = 1);
    }

    #[test]
    fn mount_rejects_bad_block_size(){
        assert_rejected("mount_bad_block_size", |sb| sb.block_size = 512);
    }

    #[test]
    fn mount_rejects_overlapping_zones(){
        assert_rejected("mount_overlapping_zones", |sb| sb.inode_bitmap_blocks_start += 1);
    }

    #[test]
    fn mount_rejects_wrong_data_end(){
        assert_rejected("mount_wrong_data_end", |sb| sb.data_table_blocks += 1);
    }

    #[test]
    fn mount_rejects_root_out_of_range(){
        assert_rejected("mount_root_zero", |sb| sb.root_inode = 0);
        assert_rejected("mount_root_too_big", |sb| sb.root_inode = sb.total_inodes + 1);
    }

    #[test]
    fn mount_rejects_too_few_bitmap_blocks(){
        assert_rejected("mount_few_bitmap", |sb| {
            sb.inode_bitmap_blocks = 0;
            sb.data_bitmap_blocks_start -= 1;
        });
    }

    #[test]
    fn mount_rejects_image_larger_than_device(){
        assert_rejected("mount_total_too_big", |sb| sb.total_blocks += 1);
    }

    #[test]
    fn mount_replays_pending_transaction_after_crash(){
        let name = "mount_replays_pending";
        let (target, _) = image_with_pending_tx(name, false);
        assert_eq!(raw_block(name, target), [0u8; BLOCK_SIZE]);

        let mut fs = remount(name).unwrap();
        let mut b = [0u8; BLOCK_SIZE];
        fs.device.read(target, &mut b).unwrap();
        assert_eq!(b, [0xABu8; BLOCK_SIZE]);
        assert_eq!(fs.pool.in_use(), 0);
    }

    #[test]
    fn mount_with_clean_flag_skips_replay(){
        let name = "mount_clean_skips_replay";
        let (target, _) = image_with_pending_tx(name, true);

        let _fs = remount(name).unwrap();
        assert_eq!(raw_block(name, target), [0u8; BLOCK_SIZE]);
    }

    #[test]
    fn mount_discards_transaction_with_bad_checksum(){
        let name = "mount_bad_checksum";
        let (target, sb) = image_with_pending_tx(name, false);

        let img = image_block(sb.journal_start, 0);
        let image = temp_image(name);
        let mut raw = FileDevice::open(image.to_str().unwrap()).unwrap();
        let mut b = [0u8; BLOCK_SIZE];
        raw.read(img, &mut b).unwrap();
        b[10] ^= 1;
        raw.write(img, &b).unwrap();

        let mut fs = remount(name).unwrap();
        let mut got = [0u8; BLOCK_SIZE];
        fs.device.read(target, &mut got).unwrap();
        assert_eq!(got, [0u8; BLOCK_SIZE]);
        assert_clean(&mut fs);
    }

    #[test]
    fn mount_uses_superblock_written_by_replay(){
        let name = "mount_superblock_from_replay";
        let fs = setup(name);
        let sb = fs.superblock.clone();
        let dev = fs.unmount().unwrap();

        let mut changed = sb.clone();
        changed.free_blocks = sb.free_blocks - 5;
        changed.clean_unmount = 0;
        let mut image = [0u8; BLOCK_SIZE];
        changed.encode(&mut image);

        let pool = BufferPooll::new();
        let mut j = Journal::new(dev, sb.journal_start, sb.journal_blocks, &pool).unwrap();
        j.begin().unwrap();
        j.write(0, &image).unwrap();
        j.write_log(&pool).unwrap();

        let mut old = sb.clone();
        old.clean_unmount = 0;
        let mut buff = [0u8; BLOCK_SIZE];
        old.encode(&mut buff);
        j.inner.write(0, &buff).unwrap();

        let fs = remount(name).unwrap();
        assert_eq!(fs.superblock.free_blocks, sb.free_blocks - 5);
    }

    #[test]
    fn big_truncate_and_unlink_use_several_transactions() {
        let mut fs = setup_with("big_split", 64 * MIB, None);
        let before = counters(&fs);

        fs.create_file("big", 0o644).unwrap();
        let fd = fs.open_fd("big", R | W).unwrap();
        let mut left = 12 + 1024 + 2 * 1024 + 5;    
        while left > 0 {
            let n = left.min(256);
            fs.write_fd(fd, &vec![1u8; n * BLOCK_SIZE]).unwrap();
            left -= n;
        }
        assert_clean(&mut fs);

        let mid = ((12 + 1024 + 700) * BLOCK_SIZE + 123) as u64;
        fs.truncate("big", mid).unwrap();
        assert_eq!(fs.stat_file("big").unwrap().size, mid);
        assert_clean(&mut fs);

        let tx0 = fs.device.tx_id;
        fs.truncate("big", 0).unwrap();
        assert!(fs.device.tx_id - tx0 >= 2, "очікували кілька транзакцій");
        assert_eq!(counters(&fs), (before.0 - 1, before.1));

        fs.close_fd(fd).unwrap();
        fs.unlink("big").unwrap();
        assert_eq!(counters(&fs), before);
        assert_clean(&mut fs);
    }

    #[test]
    fn unlink_of_big_closed_file_frees_in_chunks() {
        let mut fs = setup_with("big_unlink", 64 * MIB, None);
        let before = counters(&fs);
        fs.create_file("big", 0o644).unwrap();
        let fd = fs.open_fd("big", R | W).unwrap();
        let mut left = 12 + 1024 + 2 * 1024;
        while left > 0 {
            let n = left.min(256);
            fs.write_fd(fd, &vec![1u8; n * BLOCK_SIZE]).unwrap();
            left -= n;
        }
        fs.close_fd(fd).unwrap();

        let tx0 = fs.device.tx_id;
        fs.unlink("big").unwrap();
        assert!(fs.device.tx_id - tx0 >= 3);  
        assert_eq!(counters(&fs), before);
        assert_clean(&mut fs);
    }

    #[test]
    fn big_write_is_split_and_stays_consistent() {
        let mut fs = setup_with("big_write", 128 * MIB, None);
        let before = counters(&fs);
        fs.create_file("big", 0o644).unwrap();
        let fd = fs.open_fd("big", R | W).unwrap();

        let blocks = 12 + 1024 + 13 * 1024;              
        let data: Vec<u8> = (0..blocks * BLOCK_SIZE).map(|i| (i % 251) as u8).collect();

        let tx0 = fs.device.tx_id;
        assert_eq!(fs.write_fd(fd, &data).unwrap(), data.len() as u64);
        assert!(fs.device.tx_id - tx0 >= 2);
        assert_clean(&mut fs);

        fs.seek_fd(fd, 0).unwrap();
        let mut back = vec![0u8; data.len()];
        assert_eq!(fs.read_fd(fd, &mut back).unwrap(), data.len() as u64);
        assert!(back == data);

        fs.close_fd(fd).unwrap();
        fs.unlink("big").unwrap();
        assert_eq!(counters(&fs), before);
    }

    #[test]
    fn unaligned_write_across_chunks_keeps_data() {
        let mut fs = setup("unaligned_chunks");
        fs.create_file("f", 0o644).unwrap();
        let fd = fs.open_fd("f", R | W).unwrap();
        fs.seek_fd(fd, 100).unwrap();
        let data: Vec<u8> = (0..(200 * BLOCK_SIZE + 77)).map(|i| (i % 253) as u8).collect();
        assert_eq!(fs.write_fd(fd, &data).unwrap(), data.len() as u64);

        fs.seek_fd(fd, 100).unwrap();
        let mut back = vec![0u8; data.len()];
        fs.read_fd(fd, &mut back).unwrap();
        assert!(back == data);
        assert_clean(&mut fs);
    }

    #[test]
    fn worst_case_move_dir_across_parents_fits_in_one_tx() {
        let mut fs = setup("worst_move");
        fs.mkdir("a", 0o755).unwrap();
        fs.mkdir("b", 0o755).unwrap();
        fs.mkdir("a/x", 0o755).unwrap();
        let per_block = BLOCK_SIZE / 64;
        for i in 0..per_block {
            fs.create_file(&format!("b/f{i}"), 0o644).unwrap();
        }
        fs.move_file("a/x", "b/x").unwrap();
    }

    #[test]
    fn memory_budget_holds_after_heavy_ops() {
        let mut fs = setup_with("mem_budget", 64 * MIB, None);
        fs.create_file("big", 0o644).unwrap();
        let fd = fs.open_fd("big", R | W).unwrap();
        let mut left = 12 + 1024 + 1024 + 5;
        while left > 0 {
            let n = left.min(256);
            fs.write_fd(fd, &vec![1u8; n * BLOCK_SIZE]).unwrap();
            left -= n;
        }
        fs.close_fd(fd).unwrap();
        fs.unlink("big").unwrap();

        assert_eq!(fs.pool.in_use(), 0);
        assert!(fs.pool.peak_in_use() <= POOLL_BUFFERS);
        assert!(fs.pool.peak_bytes() <= MEMORY_BUDGET);
        assert_eq!(fs.pool.allocated_bytes(), MEMORY_BUDGET);
        println!("peak pool buffers: {}", fs.pool.peak_in_use());
    }

    #[test]
    fn path_write_then_read_roundtrip(){
        let mut fs = setup("path_rw_roundtrip");
        fs.create_file("f", 0o644).unwrap();

        assert_eq!(fs.write("f", 0, b"hello").unwrap(), 5);
        assert_eq!(fs.read("f", 0, 5).unwrap(), b"hello".to_vec());
        assert_eq!(fs.read("f", 1, 3).unwrap(), b"ell".to_vec());
        assert_eq!(fs.stat_file("f").unwrap().size, 5);

        assert!(fs.opened_files.is_empty());
        assert!(fs.opened_inodes.is_empty());
        assert_clean(&mut fs);
    }

    #[test]
    fn path_write_overwrites_in_middle_and_keeps_rest(){
        let mut fs = setup("path_write_middle");
        fs.create_file("f", 0o644).unwrap();
        fs.write("f", 0, b"abcdef").unwrap();
        fs.write("f", 2, b"XY").unwrap();

        assert_eq!(fs.read("f", 0, 6).unwrap(), b"abXYef".to_vec());
        assert_eq!(fs.stat_file("f").unwrap().size, 6);
        assert_clean(&mut fs);
    }

    #[test]
    fn path_read_is_cut_at_eof_and_empty_past_it(){
        let mut fs = setup("path_read_eof");
        fs.create_file("f", 0o644).unwrap();
        fs.write("f", 0, b"abc").unwrap();

        assert_eq!(fs.read("f", 0, 100).unwrap(), b"abc".to_vec());
        assert_eq!(fs.read("f", 3, 10).unwrap(), Vec::<u8>::new());
        assert_eq!(fs.read("f", 1000, 10).unwrap(), Vec::<u8>::new());
        assert_eq!(fs.read("f", 0, 0).unwrap(), Vec::<u8>::new());
        assert_eq!(fs.read("f", 0, usize::MAX).unwrap(), b"abc".to_vec());
        assert_eq!(fs.pool.in_use(), 0);
    }

    #[test]
    fn path_write_past_eof_leaves_zero_hole(){
        let mut fs = setup("path_write_hole");
        fs.create_file("f", 0o644).unwrap();
        let off = (3 * BLOCK_SIZE) as u64;

        assert_eq!(fs.write("f", off, b"x").unwrap(), 1);
        assert_eq!(fs.stat_file("f").unwrap().size, off + 1);
        assert_eq!(fs.read("f", 0, 16).unwrap(), vec![0u8; 16]);
        assert_eq!(fs.read("f", off, 4).unwrap(), b"x".to_vec());
        assert_eq!(fs.pool.in_use(), 0);
    }

    #[test]
    fn path_write_and_read_across_several_chunks(){
        let mut fs = setup_with("path_rw_chunks", 8 * MIB, None);
        fs.create_file("f", 0o644).unwrap();
        let data: Vec<u8> = (0..70 * BLOCK_SIZE).map(|i| (i % 251) as u8).collect();

        assert_eq!(fs.write("f", 100, &data).unwrap(), data.len() as u64);
        assert_eq!(fs.read("f", 100, data.len()).unwrap(), data);
        assert_eq!(fs.stat_file("f").unwrap().size, 100 + data.len() as u64);
        assert_clean(&mut fs);
    }

    #[test]
    fn path_write_and_read_return_errors_and_change_nothing(){
        let mut fs = setup("path_rw_errors");
        fs.mkdir("d", 0o755).unwrap();
        fs.create_file("f", 0o644).unwrap();
        let before = counters(&fs);

        assert_eq!(fs.write("nope", 0, b"x"), Err(FsError::ENOENT));
        assert_eq!(fs.read("nope", 0, 1), Err(FsError::ENOENT));
        assert_eq!(fs.write("d", 0, b"x"), Err(FsError::EISDIR));
        assert_eq!(fs.read("d", 0, 1), Err(FsError::EISDIR));
        assert_eq!(fs.write("f/x", 0, b"x"), Err(FsError::ENOTDIR));
        assert_eq!(fs.write("f", u64::MAX, b"x"), Err(FsError::EFBIG));
        assert_eq!(fs.read("f", u64::MAX, 1), Err(FsError::EFBIG));

        assert_eq!(fs.stat_file("f").unwrap().size, 0);
        assert_eq!(counters(&fs), before);
        assert_clean(&mut fs);
    }

    #[test]
    fn path_write_and_read_check_permissions_on_every_call(){
        let mut fs = setup("path_rw_perms");
        fs.mkdir("home", 0o777).unwrap();

        fs.set_user(USER);
        fs.create_file("home/rw", 0o600).unwrap();
        fs.create_file("home/ro", 0o444).unwrap();
        fs.write("home/rw", 0, b"secret").unwrap();
        assert_eq!(fs.write("home/ro", 0, b"x"), Err(FsError::EACCES));
        assert_eq!(fs.read("home/ro", 0, 1).unwrap(), Vec::<u8>::new());

        fs.set_user(OTHER);
        assert_eq!(fs.read("home/rw", 0, 6), Err(FsError::EACCES));
        assert_eq!(fs.write("home/rw", 0, b"x"), Err(FsError::EACCES));
        assert_eq!(fs.write("home/ro", 0, b"x"), Err(FsError::EACCES));

        fs.set_user(USER);
        assert_eq!(fs.read("home/rw", 0, 6).unwrap(), b"secret".to_vec());
        assert_eq!(fs.pool.in_use(), 0);
    }

    #[test]
    fn path_write_to_full_disk_is_partial_then_enospc(){
        let mut fs = setup_with("path_write_full_disk", 2 * MIB, Some(32));
        fs.create_file("a", 0o644).unwrap();
        fs.write("a", 0, b"old").unwrap();

        let huge = vec![0u8; 500 * BLOCK_SIZE];
        let written = fs.write("a", 3, &huge).unwrap();

        assert!(written > 0 && written < huge.len() as u64);
        assert_eq!(fs.stat_file("a").unwrap().size, 3 + written);
        assert_eq!(fs.superblock.free_blocks, 0);
        assert_eq!(fs.write("a", 3 + written, b"x"), Err(FsError::ENOSPC));
        assert_eq!(fs.stat_file("a").unwrap().size, 3 + written);
        assert_eq!(fs.pool.in_use(), 0);
    }

    #[test]
    fn rename_keeps_data_and_returns_errors(){
        let mut fs = setup("rename_basic");
        fs.create_file("a", 0o644).unwrap();
        fs.write("a", 0, b"data").unwrap();

        fs.rename("a", "b").unwrap();
        assert_eq!(fs.stat_file("a"), Err(FsError::ENOENT));
        assert_eq!(fs.read("b", 0, 4).unwrap(), b"data".to_vec());

        assert_eq!(fs.rename("nope", "c"), Err(FsError::ENOENT));
        fs.create_file("c", 0o644).unwrap();
        assert_eq!(fs.rename("b", "c"), Err(FsError::EEXIST));
        assert_eq!(fs.read("b", 0, 4).unwrap(), b"data".to_vec());
        assert_clean(&mut fs);
    }
}