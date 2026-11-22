use std::{collections::HashMap};

use crate::{alloc::{alloc_inode, free_inode}, directory::{self, add_entry, lookup, remove_entry, replace_in_entry}, error::{FsError, FsResult}, file_io::{read_file, truncate_file, write_file}, inode::{self, Inode, Type, now_ms}, inode_table, mem::BufferPooll, mkfs::mkfs, path::{resolve_full, resolve_parent}, perm::{CurrentUser, R, ROOT_USER, W, X, check_access}, raw_device::{BLOCK_SIZE, RawDevice}, superblock::{ROOT_INODE, Superblock}};

const MAX_OPEN_FILES: usize = 64; 

#[derive(Debug, PartialEq, Copy, Clone)]
pub struct OpenedFile {
    pub inode_id: u32,
    pub offset: u64,
    pub flags: u16,
}
pub struct Fs <D: RawDevice> {
    pub device: D,
    pub superblock: Superblock,
    pub pool: BufferPooll,
    pub opened_files: Vec<Option<OpenedFile>>,
    pub opened_inodes: HashMap<u32, u32>,
    pub cwd: u32,
    pub current_user: CurrentUser
}

impl <D: RawDevice> Fs<D> {
    pub fn format_fs(mut device: D, pool: BufferPooll, inode_count: Option<u32>) -> FsResult<Self> {
       let superblock = mkfs(&pool, &mut device, inode_count)?;
        Ok(Self {device, superblock, pool, opened_files: Vec::new(), opened_inodes: HashMap::new(), cwd: ROOT_INODE, current_user: ROOT_USER })
    }

    fn make_inode_free(&mut self, id: u32){
        let _ = free_inode(&mut self.superblock, id, &self.pool, &mut self.device);
        let inode = Inode::empty(id);
        let _ = inode_table::write(&inode, &mut self.device, &self.superblock, &self.pool);
    }

    pub fn set_user(&mut self, user: CurrentUser) {
        self.current_user = user;
    }

    pub fn create_file(&mut self, path: &str, mode: u16) -> FsResult<u32> {
        if mode & !0o777 != 0 { 
            return Err(FsError::EINVAL); 
        }

        if path.ends_with("/"){
            return Err(FsError::EINVAL)
        }

        let (name, id) = resolve_parent(&mut self.device, &self.pool, &mut self.superblock, self.cwd, &self.current_user, path)?;

        let mut parent_inode = inode_table::read(id, &mut self.device, &self.superblock, &self.pool)?;

        check_access(&parent_inode, &self.current_user, W | X)?;

        let inode_id = alloc_inode(&mut self.superblock, &self.pool, &mut self.device)?;
        let now = now_ms();

        let mut inode = Inode::empty(inode_id);
        inode.nlink = 1;
        inode.inode_type = Type::File;
        inode.mode = mode;
        inode.uid = self.current_user.uid;
        inode.gid = self.current_user.gid;
        inode.mtime = now;
        inode.ctime = now;

        inode_table::write(&inode, &mut self.device, &self.superblock, &self.pool)?;
        let result = add_entry(&mut self.device, &mut self.superblock, &mut parent_inode, &self.pool, inode_id, &name);

        match result {
            Ok(_) => {},
            Err(e) => {
                self.make_inode_free(inode_id);
                return Err(e);
            }
        }
        Ok(inode_id)
    }

    pub fn stat_file(&mut self, path: &str) -> FsResult<Inode> {
        let (name, parent_id) = resolve_parent(&mut self.device, &self.pool, &mut self.superblock, self.cwd, &self.current_user, path)?;
        let mut parent_inode = inode_table::read(parent_id, &mut self.device, &self.superblock, &self.pool)?;
        let id = match lookup(&mut self.device, &mut self.superblock, &mut parent_inode, &self.pool, &name) {
            Ok(id) => id,
            Err(e) => return Err(e),
            
        };
        let inode = inode_table::read(id, &mut self.device, &self.superblock, &self.pool)?;
        Ok(inode)
    }

    pub fn ls(&mut self, path: &str) -> FsResult<Vec<(u32, String)>> {
        let mut parent_inode;

        if path.is_empty() {
            parent_inode = inode_table::read(self.cwd, &mut self.device, &self.superblock, &self.pool)?;
        } else {
            let id = resolve_full(&mut self.device, &self.pool, &mut self.superblock, self.cwd, &self.current_user, path)?;
            parent_inode = inode_table::read(id, &mut self.device, &self.superblock, &self.pool)?;
        }

        if parent_inode.inode_type != Type::Dir {
            return Err(FsError::ENOTDIR);
        }

        check_access(&parent_inode, &self.current_user, R)?;

        let entries = crate::directory::list(&mut self.device, &mut self.superblock, &mut parent_inode, &self.pool)?;
        Ok(entries)
    }

    pub fn link(&mut self, path1: &str, path2: &str) -> FsResult<()> {
        if path2.ends_with("/"){
            return Err(FsError::EPERM);
        }

        let (name2, parent2_id) = resolve_parent(&mut self.device, &self.pool, &mut self.superblock, self.cwd, &self.current_user, path2)?;

        let mut parent2_inode = inode_table::read(parent2_id, &mut self.device, &self.superblock, &self.pool)?;
        check_access(&parent2_inode, &self.current_user, W | X)?;

        let mut inode = match self.stat_file(path1){
            Ok(inode) => inode,
            Err(e) => return Err(e),
        };

        if inode.inode_type == Type::Dir {
            return Err(FsError::EPERM);
        }
        if inode.inode_type == Type::Free {
            return Err(FsError::CORRUPT);
        }

        let prev_mtime = inode.mtime;
        let prev_nlink = inode.nlink;
        inode.nlink = inode.nlink.checked_add(1).ok_or(FsError::CORRUPT)?;
        inode.mtime = now_ms();
        inode_table::write(&inode, &mut self.device, &self.superblock, &self.pool)?;
        let result = add_entry(&mut self.device, &mut self.superblock, &mut parent2_inode, &self.pool, inode.id, &name2);

        match result {
            Ok(_) => {},
            Err(e) => {
                inode.nlink = prev_nlink;
                inode.mtime = prev_mtime;
                let _ = inode_table::write(&inode, &mut self.device, &self.superblock, &self.pool);
                return Err(e)
            },
        }

        Ok(())
    }

    fn maybe_free(&mut self, id: u32) -> FsResult<()>{
        let mut inode = inode_table::read(id, &mut self.device, &mut self.superblock, &self.pool)?;
        let opened = self.opened_inodes.contains_key(&inode.id);

        if inode.nlink == 0 && !opened {
            self.opened_inodes.remove(&id);
            truncate_file(&mut self.device, &self.pool, &mut self.superblock, &mut inode, 0)?;
            inode_table::write(&Inode::empty(inode.id), &mut self.device, &mut self.superblock,  &self.pool)?;
            free_inode(&mut self.superblock, inode.id, &self.pool, &mut self.device)?;
        }

        Ok(())
    }

    pub fn unlink(&mut self, path: &str) -> FsResult<()>{
        let (name, parent_id) = resolve_parent(&mut self.device, &self.pool, &mut self.superblock, self.cwd, &self.current_user, path)?;

        let mut parent_inode = inode_table::read(parent_id, &mut self.device, &mut self.superblock, &self.pool)?;
        check_access(&parent_inode, &self.current_user, W | X)?;

        let mut inode = self.stat_file(path)?;
        if inode.inode_type == Type::Dir {
            return Err(FsError::EISDIR);
        }
        let now = now_ms();

        inode.nlink = inode.nlink.checked_sub(1).ok_or(FsError::CORRUPT)?;
        inode.ctime = now;
        remove_entry(&mut self.device, &mut self.superblock, &mut parent_inode, &self.pool, &name)?;
        inode_table::write(&inode, &mut self.device, &mut self.superblock,  &self.pool)?;

        self.maybe_free(inode.id)?;

        Ok(())
    }

    pub fn open(&mut self, path: &str, flags: u16) -> FsResult<usize>{
        if flags & (R | W) == 0 || flags & !(R | W) != 0 {
            return Err(FsError::EINVAL);
        }

        let inode_id = resolve_full(&mut self.device, &self.pool, &mut self.superblock, self.cwd, &self.current_user, path)?;
        let inode = inode_table::read(inode_id, &mut self.device, &mut self.superblock, &self.pool)?;

        if inode.inode_type != Type::File && inode.inode_type != Type::Symlink{
            return Err(FsError::EISDIR)
        }
        check_access(&inode, &self.current_user, flags)?;

        let fd = match self.opened_files.iter().position(|el| el.is_none()){
            Some(fd) => fd,
            None => {
                if self.opened_files.len() >= MAX_OPEN_FILES {
                    return Err(FsError::ENOMEM);            
                }
                self.opened_files.push(None);                
                self.opened_files.len() - 1                 
            }
        };
        let opened_file = OpenedFile{
            inode_id: inode.id,
            offset: 0, 
            flags
        };
        self.opened_files[fd] = Some(opened_file);
        *self.opened_inodes.entry(inode.id).or_insert(0) += 1;
        Ok(fd)
    }

    pub fn close(&mut self, fd: usize) -> FsResult<()> {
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

    pub fn seek(&mut self, fd:usize, offset:u64) -> FsResult<()>{
        let file = self.opened_files
            .get_mut(fd)
            .and_then(|slot| slot.as_mut())
            .ok_or(FsError::EINVAL)?;

        file.offset = offset;
        Ok(())
    }

    pub fn write(&mut self, fd: usize, buff: &[u8]) -> FsResult<u64>{
        let file =  self.opened_files
            .get(fd)
            .copied().flatten().ok_or(FsError::EINVAL)?;

        file.offset.checked_add(buff.len() as u64).ok_or(FsError::EFBIG)?;

        let mut inode = inode_table::read(file.inode_id, &mut self.device, &mut self.superblock, &self.pool)?;
        if file.flags & W == 0 { 
            return Err(FsError::EACCES); 
        }

        let written = write_file(&mut self.device, &self.pool, &mut self.superblock, &mut inode, file.offset, buff)?;
        
        if let Some(Some(f)) = self.opened_files.get_mut(fd) {
            f.offset += written;
        }
        Ok(written)
    }

    pub fn read(&mut self, fd: usize, buff: &mut [u8]) -> FsResult<u64>{
        let file =  self.opened_files
            .get(fd)
            .copied().flatten().ok_or(FsError::EINVAL)?;

        file.offset.checked_add(buff.len() as u64).ok_or(FsError::EFBIG)?;

        let mut inode = inode_table::read(file.inode_id, &mut self.device, &mut self.superblock, &self.pool)?;
        if file.flags & R == 0 { 
            return Err(FsError::EACCES); 
        }

        let read = read_file(&mut self.device, &self.pool, &mut self.superblock, &mut inode, file.offset, buff)?;
        
        if let Some(Some(f)) = self.opened_files.get_mut(fd) {
            f.offset += read;
        }
        Ok(read)
    }

    pub fn truncate(&mut self, path: &str, size: u64) -> FsResult<()>{
        let inode_id = resolve_full(&mut self.device, &self.pool, &mut self.superblock, self.cwd, &self.current_user, path)?;
        let mut inode = inode_table::read(inode_id, &mut self.device, &mut self.superblock, &self.pool)?;

        if inode.inode_type != Type::File{
            return Err(FsError::EISDIR);
        }

        check_access(&inode, &self.current_user, W)?;

        truncate_file(&mut self.device, &self.pool, &mut self.superblock, &mut inode, size)?;

        Ok(())
    }

    pub fn symlink(&mut self,link:&str, path:&str) -> FsResult<u32>{
        if path.ends_with("/"){
            return Err(FsError::EINVAL);
        }

        let buff = link.as_bytes();
        if buff.len() > BLOCK_SIZE {
            return Err(FsError::ENAMETOOLONG);
        }
        if buff.is_empty() {
            return Err(FsError::EINVAL);
        }

        let (name, parent_id) = resolve_parent(&mut self.device, &self.pool, &mut self.superblock, self.cwd, &self.current_user, path)?;
        let mut parent_inode = inode_table::read(parent_id, &mut self.device, &mut self.superblock, &self.pool)?;
        check_access(&parent_inode, &self.current_user, W | X)?;

        let new_id = alloc_inode(&mut self.superblock, &self.pool, &mut self.device)?;
        let mut new_inode = Inode::empty(new_id);
        let now = now_ms();
        new_inode.ctime = now;
        new_inode.mtime = now;
        new_inode.nlink = 1;
        new_inode.mode = 0o777;
        new_inode.inode_type = Type::Symlink;

        inode_table::write(&new_inode, &mut self.device, &mut self.superblock, &self.pool)?;

        let written = write_file(&mut self.device, &self.pool, &mut self.superblock, &mut new_inode, 0, buff);
        match written{
            Ok(val) => {
                if val < buff.len() as u64 {
                    let _ = truncate_file(&mut self.device, &self.pool, &mut self.superblock, &mut new_inode, 0);
                    self.make_inode_free(new_id);
                    return Err(FsError::CORRUPT);
                }
            },
            Err(e) => {
                let _ = truncate_file(&mut self.device, &self.pool, &mut self.superblock, &mut new_inode, 0);
                self.make_inode_free(new_id);
                return Err(e);
            }
        }

        let result = add_entry(&mut self.device, &mut self.superblock, &mut parent_inode, &self.pool, new_id, &name);
        match result {
            Ok(_) => {},
            Err(e) => {
                let _ = truncate_file(&mut self.device, &self.pool, &mut self.superblock, &mut new_inode, 0);
                self.make_inode_free(new_id);
                return Err(e);
            }
        }

        Ok(new_id)
    }

    pub fn mkdir(&mut self, path:&str, mode: u16) -> FsResult<u32>{
        if mode & !0o777 != 0 { 
            return Err(FsError::EINVAL); 
        }

        if path.is_empty() {
            return Err(FsError::EINVAL)
        }

        let (name, parent_dir_id) = resolve_parent(&mut self.device, &self.pool, &mut self.superblock, self.cwd, &self.current_user, path)?;

        let mut parent_inode = inode_table::read(parent_dir_id, &mut self.device, &mut self.superblock, &self.pool)?;
        check_access(&parent_inode, &self.current_user, W | X)?;

        match lookup(&mut self.device, &mut self.superblock, &mut parent_inode, &self.pool, &name) {
            Ok(_) => {
                return Err(FsError::EEXIST);
            },
            Err(FsError::ENOENT) => {},
            Err(e) => return Err(e),
        }

        let inode_id = alloc_inode(&mut self.superblock, &self.pool, &mut self.device)?;
        let mut dir_inode = Inode::empty(inode_id);
        let now = now_ms();
        dir_inode.inode_type = Type::Dir;
        dir_inode.mode = mode;
        dir_inode.uid = self.current_user.uid;
        dir_inode.gid = self.current_user.gid;
        dir_inode.ctime = now;
        dir_inode.mtime = now;
        dir_inode.nlink = 2;

        inode_table::write(&mut dir_inode, &mut self.device, &mut self.superblock, &self.pool)?;

        match add_entry(&mut self.device, &mut self.superblock, &mut dir_inode, &self.pool, inode_id, &".") {
            Ok(_) => {},
            Err(e) => {
                let _ = truncate_file(&mut self.device, &self.pool, &mut self.superblock, &mut dir_inode, 0);
                self.make_inode_free(inode_id);
                return Err(e);
            }
        }

        match add_entry(&mut self.device, &mut self.superblock, &mut dir_inode, &self.pool, parent_dir_id, &"..") {
            Ok(_) => {
                parent_inode.nlink += 1;
                inode_table::write(&mut parent_inode, &mut self.device, &mut self.superblock, &self.pool)?;
            },
            Err(e) => {
                let _ = truncate_file(&mut self.device, &self.pool, &mut self.superblock, &mut dir_inode, 0);
                self.make_inode_free(inode_id);
                return Err(e);
            }
        }

        match add_entry(&mut self.device, &mut self.superblock, &mut parent_inode, &self.pool, inode_id, &name) {
            Ok(_) => {},
            Err(e) => {
                parent_inode.nlink = parent_inode.nlink.saturating_sub(1);
                inode_table::write(&mut parent_inode, &mut self.device, &mut self.superblock, &self.pool)?;
                let _ = truncate_file(&mut self.device, &self.pool, &mut self.superblock, &mut dir_inode, 0);
                self.make_inode_free(inode_id);
                return Err(e);
            }
        }
        Ok(inode_id)
    }

    fn check_path(&mut self, path: &str) -> FsResult<()>{
        let last = path.trim_end_matches('/').rsplit('/').next().unwrap_or("");
        if last.is_empty() || last == "." || last == ".." {
            return Err(FsError::EINVAL);
        }
        Ok(())
    }

    pub fn rmdir(&mut self, path: &str) -> FsResult<()>{
        self.check_path(path)?;

        let (name, parent_id) = resolve_parent(&mut self.device, &self.pool, &mut self.superblock, self.cwd, &self.current_user, path)?;
        let mut parent_inode = inode_table::read(parent_id, &mut self.device, &mut self.superblock, &self.pool)?;
        check_access(&parent_inode, &self.current_user, W | X)?;

        let id = lookup(&mut self.device, &mut self.superblock, &mut parent_inode, &self.pool, &name)?;

        let mut inode = inode_table::read(id, &mut self.device, &mut self.superblock, &self.pool)?;
        if inode.inode_type != Type::Dir {
            return Err(FsError::ENOTDIR);
        }

        let list: Vec<(u32, String)> = directory::list(&mut self.device, &mut self.superblock, &mut inode, &self.pool)?.into_iter().filter(|(_, name)| name != "." && name != "..").collect();
        if list.len() > 0 {
            return Err(FsError::ENOTEMPTY);
        }

        if self.cwd == id {
            return Err(FsError::EINVAL);
        }

        remove_entry(&mut self.device, &mut self.superblock, &mut parent_inode, &self.pool, &name)?;
        truncate_file(&mut self.device, &self.pool, &mut self.superblock, &mut inode, 0)?;
        self.make_inode_free(id);

        parent_inode.nlink = parent_inode.nlink.checked_sub(1).ok_or(FsError::CORRUPT)?;
        inode_table::write(&parent_inode, &mut self.device, &mut self.superblock, &self.pool)?;
        Ok(())
    }

    pub fn cd(&mut self, path: &str) -> FsResult<()>{
        let id = resolve_full(&mut self.device, &self.pool, &mut self.superblock, self.cwd, &self.current_user, path)?;
        let inode = inode_table::read(id, &mut self.device, &mut self.superblock, &self.pool)?;
        
        if inode.inode_type != Type::Dir {
            return Err(FsError::ENOTDIR);
        }

        check_access(&inode, &self.current_user, X)?;
        self.cwd = id;
        Ok(())
    }

    pub fn move_file(&mut self, new_path: &str, old_path: &str) -> FsResult<()> {
        self.check_path(old_path)?;
        self.check_path(new_path)?;

        let (old_name, old_parent_node_id) = resolve_parent(&mut self.device, &self.pool, &mut self.superblock, self.cwd, &self.current_user, old_path)?;
        let mut old_parent_inode = inode_table::read(old_parent_node_id, &mut self.device, &mut self.superblock, &self.pool)?;

        let (new_name, new_parent_node_id) = resolve_parent(&mut self.device, &self.pool, &mut self.superblock, self.cwd, &self.current_user, new_path)?;
        let mut new_parent_inode = inode_table::read(new_parent_node_id, &mut self.device, &mut self.superblock, &self.pool)?;

        check_access(&new_parent_inode, &self.current_user, W | X)?;
        check_access(&old_parent_inode, &self.current_user, W | X)?;

        let old_id = lookup(&mut self.device, &mut self.superblock, &mut old_parent_inode, &self.pool, &old_name)?;
        let mut old_inode = inode_table::read(old_id, &mut self.device, &mut self.superblock, &self.pool)?;

        if old_inode.inode_type == Type::Dir {
            let mut next_inode = new_parent_inode;
            let mut loop_counter = 0;
            while next_inode.id != ROOT_INODE {
                if next_inode.id == old_id {
                    return Err(FsError::EINVAL);
                }

                if loop_counter > 100 {
                    return Err(FsError::CORRUPT);
                }
                let list = directory::list(&mut self.device, &mut self.superblock, &mut next_inode, &self.pool)?;
                let dot_dot_entry: Vec<&(u32, String)> = list.iter().filter(|(_, string)| string == "..").collect();
                if dot_dot_entry.is_empty() {
                    return Err(FsError::EINVAL);
                }
                next_inode = inode_table::read(dot_dot_entry[0].0,&mut self.device, &mut self.superblock, &self.pool)?;
                loop_counter +=1;
            }
        }

        match lookup(&mut self.device, &mut self.superblock, &mut new_parent_inode, &self.pool, &new_name){
            Ok(_) => {
                return Err(FsError::EEXIST);
            },
            Err(FsError::ENOENT) => {},
            Err(e) => {
                return Err(e);
            }
        };

        let same_parent = new_parent_node_id == old_parent_node_id; 

        add_entry(&mut self.device, &mut self.superblock, &mut new_parent_inode, &self.pool, old_id, &new_name)?;

        let remove_res = if same_parent { 
            remove_entry(&mut self.device, &mut self.superblock, &mut new_parent_inode, &self.pool, &old_name)
        }else{
            remove_entry(&mut self.device, &mut self.superblock, &mut old_parent_inode, &self.pool, &old_name)
        };
        if let Err(e) = remove_res {
            let _ = remove_entry(&mut self.device, &mut self.superblock, &mut new_parent_inode, &self.pool, &new_name);
            return Err(e);
        }

        if old_inode.inode_type == Type::Dir{
            if let Err(e) = replace_in_entry(&mut self.device, &mut self.superblock, &mut old_inode, &self.pool, "..", new_parent_node_id) { 
                if same_parent {
                    let _ = add_entry(&mut self.device, &mut self.superblock, &mut new_parent_inode, &self.pool, old_id, &old_name);
                }else{
                    let _ = add_entry(&mut self.device, &mut self.superblock, &mut old_parent_inode, &self.pool, old_id, &old_name);
                }
                let _ = remove_entry(&mut self.device, &mut self.superblock, &mut new_parent_inode, &self.pool, &new_name);
                return Err(e);
            }

            if !same_parent {
                old_parent_inode.nlink = old_parent_inode.nlink.checked_sub(1).ok_or(FsError::CORRUPT)?;
                new_parent_inode.nlink = new_parent_inode.nlink.checked_add(1).ok_or(FsError::CORRUPT)?;
                inode_table::write(&old_parent_inode, &mut self.device, &mut self.superblock, &self.pool)?;
                inode_table::write(&new_parent_inode, &mut self.device, &mut self.superblock, &self.pool)?;
            }
        }

        let now = now_ms();
        old_inode.ctime = now;
        old_inode.mtime = now;

        inode_table::write(&old_inode, &mut self.device, &mut self.superblock, &self.pool)?;
        Ok(())
    }
}

#[cfg(test)]
mod tests{
    use super::*;
    use crate::{directory::{list, lookup}, dirent::{ENTRY_SIZE}, error::FsError, inode::Type, inode_table, mem::BufferPooll, raw_device::{BLOCK_SIZE, FileDevice}, superblock::ROOT_INODE, test_utils::{MIB, mk_node_tree, temp_image}};

    #[test]
    fn test_format(){
        let image = temp_image("test_format");
        let device = FileDevice::create(image.to_str().unwrap(), 4 * MIB).unwrap();
        let pool = BufferPooll::new();
        let fs = Fs::format_fs(device, pool, Some(128)).unwrap();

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
        let image = temp_image("format_root_inode_is_described_on_disk");
        let device = FileDevice::create(image.to_str().unwrap(), 4 * MIB).unwrap();
        let pool = BufferPooll::new();
        let mut fs = Fs::format_fs(device, pool, Some(128)).unwrap();

        let root = inode_table::read(ROOT_INODE, &mut fs.device, &fs.superblock, &fs.pool).unwrap();

        assert_eq!(root.inode_type, Type::Dir);
        assert_eq!(root.nlink, 2);
        assert_eq!(root.size, 2 * ENTRY_SIZE as u64);
        assert_ne!(root.direct[0], 0);
        assert_eq!(fs.pool.in_use(), 0);
    }

    #[test]
    fn format_root_contains_dot_and_dotdot(){
        let image = temp_image("format_root_contains_dot_and_dotdot");
        let device = FileDevice::create(image.to_str().unwrap(), 4 * MIB).unwrap();
        let pool = BufferPooll::new();
        let mut fs = Fs::format_fs(device, pool, Some(128)).unwrap();

        let mut root = inode_table::read(ROOT_INODE, &mut fs.device, &fs.superblock, &fs.pool).unwrap();
        let entries = list(&mut fs.device, &mut fs.superblock, &mut root, &fs.pool).unwrap();

        assert_eq!(entries.len(), 2);
        assert_eq!(entries[0], (1, ".".to_string()));
        assert_eq!(entries[1], (1, "..".to_string()));
        assert_eq!(fs.pool.in_use(), 0);
    }

    #[test]
    fn format_too_small_image_returns_err(){
        let image = temp_image("format_too_small_image_returns_err");
        let device = FileDevice::create(image.to_str().unwrap(), MIB).unwrap();
        let pool = BufferPooll::new();
        assert_eq!(Fs::format_fs(device, pool, Some(100)).err(), Some(FsError::EINVAL));
    }

    #[test]
    fn format_rounds_inode_count_up_to_full_block(){
        let image = temp_image("format_rounds_inode_count_up_to_full_block");
        let device = FileDevice::create(image.to_str().unwrap(), 4 * MIB).unwrap();
        let pool = BufferPooll::new();
        let fs = Fs::format_fs(device, pool, Some(100)).unwrap();

        assert_eq!(fs.superblock.total_inodes, 128);
        assert_eq!(fs.superblock.free_inodes, 127);
    }

    #[test]
    fn format_zero_inodes_returns_err(){
        let image = temp_image("format_zero_inodes_returns_err");
        let device = FileDevice::create(image.to_str().unwrap(), 4 * MIB).unwrap();
        let pool = BufferPooll::new();

        assert_eq!(Fs::format_fs(device, pool, Some(0)).err(), Some(FsError::EINVAL));
    }


    #[test]
    fn create_adds_name_to_root(){
        let image = temp_image("create_adds_name_to_root");
        let device = FileDevice::create(image.to_str().unwrap(), 4 * MIB).unwrap();
        let pool = BufferPooll::new();
        let mut fs = Fs::format_fs(device, pool, Some(128)).unwrap();
        let file_id = fs.create_file("my_file", 0o644).unwrap();

        let mut root = inode_table::read(ROOT_INODE, &mut fs.device, &fs.superblock, &fs.pool).unwrap();
        let entries = list(&mut fs.device, &mut fs.superblock, &mut root, &fs.pool).unwrap();
        assert_eq!(entries[2], (file_id, "my_file".to_string()));
        assert_eq!(fs.pool.in_use(), 0);
    }

    #[test]
    fn create_writes_inode_to_disk(){
        let image = temp_image("create_writes_inode_to_disk");
        let device = FileDevice::create(image.to_str().unwrap(), 4 * MIB).unwrap();
        let pool = BufferPooll::new();
        let mut fs =Fs::format_fs(device, pool, Some(128)).unwrap();
        let file_id = fs.create_file("my_file", 0o644).unwrap();

        let inode =  inode_table::read(file_id, &mut fs.device, &fs.superblock, &fs.pool).unwrap();
        assert_eq!(inode.inode_type, Type::File);
        assert_eq!(inode.nlink, 1);
        assert_eq!(inode.size, 0);
        assert_eq!(fs.pool.in_use(), 0);
    }

    #[test]
    fn create_correctly_updates_sb_values(){
        let image = temp_image("create_correctly_updates_sb_values");
        let device = FileDevice::create(image.to_str().unwrap(), 4 * MIB).unwrap();
        let pool = BufferPooll::new();
        let mut fs =Fs::format_fs(device, pool, Some(128)).unwrap();

        let free_blocks_before = fs.superblock.free_blocks;
        let free_inodes_before = fs.superblock.free_inodes;

        fs.create_file("my_file", 0o644).unwrap();

        assert_eq!(fs.superblock.free_blocks, free_blocks_before);
        assert_eq!(fs.superblock.free_inodes, free_inodes_before - 1);
        assert_eq!(fs.pool.in_use(), 0);
    }

    #[test]
    fn create_correctly_handles_error(){
        let image = temp_image("create_correctly_handles_error");
        let device = FileDevice::create(image.to_str().unwrap(), 4 * MIB).unwrap();
        let pool = BufferPooll::new();
        let mut fs =Fs::format_fs(device, pool, Some(128)).unwrap();

        let free_blocks_before = fs.superblock.free_blocks;
        let free_inodes_before = fs.superblock.free_inodes;

        let first_id = fs.create_file("my_file", 0o644).unwrap();
        assert_eq!(fs.create_file("my_file", 0o644), Err(FsError::EEXIST));

        let second_id = fs.create_file("my_file2", 0o644).unwrap();
        assert_eq!(first_id, second_id - 1);
        assert_eq!(fs.superblock.free_blocks, free_blocks_before);
        assert_eq!(fs.superblock.free_inodes, free_inodes_before - 2);
        assert_eq!(fs.pool.in_use(), 0);
    }

    #[test]
    fn create_with_invalid_name_returns_err(){
        let image = temp_image("create_with_invalid_name_returns_err");
        let device = FileDevice::create(image.to_str().unwrap(), 4 * MIB).unwrap();
        let pool = BufferPooll::new();
        let mut fs =Fs::format_fs(device, pool, Some(128)).unwrap();

        assert_eq!(fs.create_file("", 0o644), Err(FsError::EINVAL));
        assert_eq!(fs.create_file(&"a".repeat(65), 0o644), Err(FsError::ENAMETOOLONG));
        assert_eq!(fs.create_file("a/", 0o644), Err(FsError::EINVAL));
    }

    #[test]
    fn create_dot_names_return_eexist(){
        let image = temp_image("create_dot_names_return_eexist");
        let device = FileDevice::create(image.to_str().unwrap(), 4 * MIB).unwrap();
        let pool = BufferPooll::new();
        let mut fs =Fs::format_fs(device, pool, Some(128)).unwrap();

        assert_eq!(fs.create_file(".", 0o644), Err(FsError::EEXIST));
        assert_eq!(fs.create_file("..", 0o644), Err(FsError::EEXIST));
    }

    #[test]
    fn create_too_many_files_returns_enospc(){
        let image = temp_image("create_too_many_files_returns_enospc");
        let device = FileDevice::create(image.to_str().unwrap(), 4 * MIB).unwrap();
        let pool = BufferPooll::new();
        let mut fs =Fs::format_fs(device, pool, Some(32)).unwrap(); 

        for i in 0..31 {
            let name = format!("file{}", i);
            fs.create_file(&name, 0o644).unwrap();
        }
        assert_eq!(fs.create_file("file32", 0o644), Err(FsError::ENOSPC));
        assert_eq!(fs.pool.in_use(), 0);
    }

    #[test]
    fn creates_many_files_without_error(){
        let image = temp_image("creates_many_files_without_error");
        let device = FileDevice::create(image.to_str().unwrap(), 4 * MIB).unwrap();
        let pool = BufferPooll::new();
        let mut fs =Fs::format_fs(device, pool, Some(128)).unwrap(); 

        for i in 0..72 {
            let name = format!("file{}", i);
            fs.create_file(&name, 0o644).unwrap();
        }

        let mut root = inode_table::read(ROOT_INODE, &mut fs.device, &fs.superblock, &fs.pool).unwrap();
        let entries = list(&mut fs.device, &mut fs.superblock, &mut root, &fs.pool).unwrap();
        assert_eq!(entries.len(), 74);

        for i in 0..72 {
            let id = lookup(&mut fs.device, &mut fs.superblock, &mut root, &fs.pool, &format!("file{}", i)).unwrap();
            assert_eq!(id, i + 2);
        }

        assert_eq!(fs.superblock.free_inodes, fs.superblock.total_inodes - 73);
        assert_eq!(fs.pool.in_use(), 0);

    }

    #[test]
    fn stat_file_returns_correct_inode(){
        let image = temp_image("stat_file_returns_correct_inode");
        let device = FileDevice::create(image.to_str().unwrap(), 4 * MIB).unwrap();
        let pool = BufferPooll::new();
        let mut fs =Fs::format_fs(device, pool, Some(128)).unwrap();
    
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
        let image = temp_image("stat_file_returns_err_for_nonexistent_file");
        let device = FileDevice::create(image.to_str().unwrap(), 4 * MIB).unwrap();
        let pool = BufferPooll::new();
        let mut fs =Fs::format_fs(device, pool, Some(128)).unwrap();  

        assert_eq!(fs.stat_file("data"), Err(FsError::ENOENT));
        assert_eq!(fs.pool.in_use(), 0);
    }

    #[test]
    fn stat_of_dot_and_dotdot(){
        let image = temp_image("stat_of_dot_and_dotdot");
        let device = FileDevice::create(image.to_str().unwrap(), 4 * MIB).unwrap();
        let pool = BufferPooll::new();
        let mut fs =Fs::format_fs(device, pool, Some(128)).unwrap();  

        let dot_inode = fs.stat_file(".").unwrap();
        let dotdot_inode = fs.stat_file("..").unwrap();
        assert_eq!(dot_inode.id, 1);
        assert_eq!(dotdot_inode.id, 1);
        assert_eq!(fs.pool.in_use(), 0);
    }

    #[test]
    fn stat_returns_the_same_data_for_same_inodes(){
        let image = temp_image("returns_the_same_data_for_same_inodes");
        let device = FileDevice::create(image.to_str().unwrap(), 4 * MIB).unwrap();
        let pool = BufferPooll::new();
        let mut fs =Fs::format_fs(device, pool, Some(128)).unwrap();  

        let dot_inode = fs.stat_file(".").unwrap();
        let dot_inode_clone = fs.stat_file(".").unwrap();
        assert_eq!(dot_inode, dot_inode_clone);
    }

    #[test]
    fn ls_after_format_returns_dot_and_dotdot(){
        let image = temp_image("ls_after_format_returns_dot_and_dotdot");
        let device = FileDevice::create(image.to_str().unwrap(), 4 * MIB).unwrap();
        let pool = BufferPooll::new();
        let mut fs = Fs::format_fs(device, pool, Some(128)).unwrap();

        let entries = fs.ls("").unwrap();

        assert_eq!(entries.len(), 2);
        assert_eq!(entries[0], (1, ".".to_string()));
        assert_eq!(entries[1], (1, "..".to_string()));
        assert_eq!(fs.pool.in_use(), 0);
    }

    #[test]
    fn ls_shows_created_files(){
        let image = temp_image("ls_shows_created_files");
        let device = FileDevice::create(image.to_str().unwrap(), 4 * MIB).unwrap();
        let pool = BufferPooll::new();
        let mut fs = Fs::format_fs(device, pool, Some(128)).unwrap();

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
        let image = temp_image("link_increases_nlink_and_adds_entry");
        let device = FileDevice::create(image.to_str().unwrap(), 4 * MIB).unwrap();
        let pool = BufferPooll::new();
        let mut fs = Fs::format_fs(device, pool, None).unwrap();

        let file_id = fs.create_file("data", 0o644).unwrap();
        fs.link("data", "new_data").unwrap();

        let mut root_inode = inode_table::read(ROOT_INODE, &mut fs.device, &mut fs.superblock, &fs.pool).unwrap();
        assert_eq!(lookup(&mut fs.device, &mut fs.superblock, &mut root_inode, &fs.pool, "data"), lookup(&mut fs.device, &mut fs.superblock, &mut root_inode, &fs.pool, "new_data"));
        let inode = inode_table::read(file_id, &mut fs.device, &mut fs.superblock, &fs.pool).unwrap();
        assert_eq!(inode.nlink, 2);
        assert_eq!(fs.pool.in_use(), 0);
    }

    #[test]
    fn link_with_unknown_name_return_error(){
        let image = temp_image("link_with_unknown_name_return_error");
        let device = FileDevice::create(image.to_str().unwrap(), 4 * MIB).unwrap();
        let pool = BufferPooll::new();
        let mut fs = Fs::format_fs(device, pool, None).unwrap();

        assert_eq!(fs.link("data", "new_data"), Err(FsError::ENOENT));
        let entries = fs.ls("").unwrap();
        assert_eq!(entries.len(), 2);
        assert_eq!(fs.pool.in_use(), 0);
    }

    #[test]
    fn link_with_already_existing_name2_return_error(){
        let image = temp_image("link_with_already_existing_name2_return_error");
        let device = FileDevice::create(image.to_str().unwrap(), 4 * MIB).unwrap();
        let pool = BufferPooll::new();
        let mut fs = Fs::format_fs(device, pool, None).unwrap();

        fs.create_file("data", 0o644).unwrap();
        fs.create_file("new_data", 0o644).unwrap();
        assert_eq!(fs.link("data", "new_data"), Err(FsError::EEXIST));

        let inode = fs.stat_file("data").unwrap();
        assert_eq!(inode.nlink, 1);
        assert_eq!(fs.pool.in_use(), 0);
    }

    #[test]
    fn link_to_dir_return_error(){
        let image = temp_image("link_to_dir_return_error");
        let device = FileDevice::create(image.to_str().unwrap(), 4 * MIB).unwrap();
        let pool = BufferPooll::new();
        let mut fs = Fs::format_fs(device, pool, None).unwrap();
        
        assert_eq!(fs.link(".", "new_data"), Err(FsError::EPERM));
        assert_eq!(fs.link("..", "new_data"), Err(FsError::EPERM));

        let root_inode = inode_table::read(ROOT_INODE, &mut fs.device, &mut fs.superblock, &fs.pool).unwrap();
        assert_eq!(root_inode.nlink, 2);
        assert_eq!(fs.pool.in_use(), 0);
    }

    #[test]
    fn link_with_invalid_name_return_error(){
        let image = temp_image("link_with_invalid_name_return_error");
        let device = FileDevice::create(image.to_str().unwrap(), 4 * MIB).unwrap();
        let pool = BufferPooll::new();
        let mut fs = Fs::format_fs(device, pool, None).unwrap();

        fs.create_file("data", 0o644).unwrap();
        assert_eq!(fs.link("data", "new/data"), Err(FsError::ENOENT));
        assert_eq!(fs.link("data", ""), Err(FsError::EINVAL));

        let inode = fs.stat_file("data").unwrap();
        assert_eq!(inode.nlink, 1);
        assert_eq!(fs.pool.in_use(), 0);
    }

    #[test]
    fn two_links_in_a_row_works(){
        let image = temp_image("two_links_in_a_row_works");
        let device = FileDevice::create(image.to_str().unwrap(), 4 * MIB).unwrap();
        let pool = BufferPooll::new();
        let mut fs = Fs::format_fs(device, pool, None).unwrap();

        fs.create_file("data", 0o644).unwrap();
        fs.link("data", "a").unwrap();
        fs.link("data", "b").unwrap();

        let inode = fs.stat_file("data").unwrap();
        assert_eq!(inode.nlink, 3);
        assert_eq!(fs.pool.in_use(), 0);
    }

    #[test]
    fn works_when_first_block_of_dir_full(){
        let image = temp_image("works_when_first_block_of_dir_full");
        let device = FileDevice::create(image.to_str().unwrap(), 4 * MIB).unwrap();
        let pool = BufferPooll::new();
        let mut fs = Fs::format_fs(device, pool, None).unwrap();

        let entries_per_block = BLOCK_SIZE / ENTRY_SIZE;
        for n in 2..entries_per_block {
            fs.create_file(&format!("data{}",n), 0o644).unwrap();
        }
        fs.link("data3", "a").unwrap();

        let root_inode = inode_table::read(ROOT_INODE, &mut fs.device, &mut fs.superblock, &fs.pool).unwrap();
        assert_ne!(root_inode.direct[0], 0);
        assert_ne!(root_inode.direct[1], 0);
        assert_eq!(root_inode.size, (BLOCK_SIZE + ENTRY_SIZE) as u64);
        assert_eq!(fs.pool.in_use(), 0);
    }

    #[test]
    fn unlink_remove_name(){
        let image = temp_image("unlink_remove_name");
        let device = FileDevice::create(image.to_str().unwrap(), 4 * MIB).unwrap();
        let pool = BufferPooll::new();
        let mut fs = Fs::format_fs(device, pool, None).unwrap();

        let id = fs.create_file("data", 0o644).unwrap();
        fs.link("data", "one_more_name").unwrap();

        let inodes_before = fs.superblock.free_inodes;
        let blocks_before = fs.superblock.free_blocks;

        let mut inode = fs.stat_file("data").unwrap();
        assert_eq!(inode.nlink, 2);
        assert_eq!(fs.stat_file("one_more_name").unwrap().id, id);

        fs.unlink("data").unwrap();
        assert_eq!(fs.stat_file("data"), Err(FsError::ENOENT));

        inode = fs.stat_file("one_more_name").unwrap();
        assert_eq!(inode.id, id);

        assert_eq!(fs.superblock.free_blocks, blocks_before);
        assert_eq!(fs.superblock.free_inodes, inodes_before);

        let entries = fs.ls("").unwrap();
        assert_eq!(entries.len(), 3);
        assert_eq!(entries[2], (id, "one_more_name".to_string()));
        assert_eq!(fs.pool.in_use(), 0);

    }

    #[test]
    fn unlink_remove_file(){
        let image = temp_image("unlink_remove_file");
        let device = FileDevice::create(image.to_str().unwrap(), 4 * MIB).unwrap();
        let pool = BufferPooll::new();
        let mut fs = Fs::format_fs(device, pool, None).unwrap();

        let id = fs.create_file("data", 0o644).unwrap();

        let inodes_before = fs.superblock.free_inodes;
        let blocks_before = fs.superblock.free_blocks;

        fs.unlink("data").unwrap();

        assert_eq!(fs.stat_file("data"), Err(FsError::ENOENT));

        let inode = inode_table::read(id, &mut fs.device, &mut fs.superblock, &fs.pool).unwrap();
        assert_eq!(inode.inode_type, Type::Free);
        assert_eq!(inode.nlink, 0);

        assert_eq!(fs.superblock.free_blocks, blocks_before);
        assert_eq!(fs.superblock.free_inodes - 1, inodes_before);
        assert_eq!(fs.create_file("other", 0o644).unwrap(), id);
        assert_eq!(fs.pool.in_use(), 0);
    }

    #[test]
    fn unlink_two_names_in_row(){
        let image = temp_image("unlink_two_names_in_row");
        let device = FileDevice::create(image.to_str().unwrap(), 4 * MIB).unwrap();
        let pool = BufferPooll::new();
        let mut fs = Fs::format_fs(device, pool, None).unwrap();
        let inodes_before = fs.superblock.free_inodes;
        let blocks_before = fs.superblock.free_blocks;

        let id =fs.create_file("data", 0o644).unwrap();
        fs.link("data", "name2").unwrap();
        assert_eq!(fs.stat_file("name2").unwrap().id, id);

        fs.unlink("data").unwrap();
        fs.unlink("name2").unwrap();

        assert_eq!(fs.stat_file("data"), Err(FsError::ENOENT));
        assert_eq!(fs.stat_file("name2"), Err(FsError::ENOENT));

        assert_eq!(fs.superblock.free_blocks, blocks_before);
        assert_eq!(fs.superblock.free_inodes, inodes_before);
        assert_eq!(fs.pool.in_use(), 0);
    }

    #[test]
    fn unlink_with_unknown_name() {
        let image = temp_image("unlink_with_unknown_name");
        let device = FileDevice::create(image.to_str().unwrap(), 4 * MIB).unwrap();
        let pool = BufferPooll::new();
        let mut fs = Fs::format_fs(device, pool, None).unwrap();

        assert_eq!(fs.unlink("data"), Err(FsError::ENOENT));
        assert_eq!(fs.pool.in_use(), 0);
    }

    #[test]
    fn unlink_root_entries(){
        let image = temp_image("unlink_root_entries");
        let device = FileDevice::create(image.to_str().unwrap(), 4 * MIB).unwrap();
        let pool = BufferPooll::new();
        let mut fs = Fs::format_fs(device, pool, None).unwrap();

        assert_eq!(fs.unlink("."), Err(FsError::EISDIR));
        assert_eq!(fs.unlink(".."), Err(FsError::EISDIR));

        let inode = fs.stat_file(".").unwrap();
        assert_eq!(inode.nlink, 2);
        assert_eq!(fs.pool.in_use(), 0);
    }

    #[test]
    fn open_return_correct_fd(){
        let image = temp_image("open_return_correct_fd");
        let device = FileDevice::create(image.to_str().unwrap(), 4 * MIB).unwrap();
        let pool = BufferPooll::new();
        let mut fs = Fs::format_fs(device, pool, None).unwrap();

        fs.create_file("data", 0o644).unwrap();
        assert_eq!(fs.open("data", R).unwrap(), 0);

        fs.create_file("new_data", 0o644).unwrap();
        assert_eq!(fs.open("new_data", R).unwrap(), 1);
        assert_eq!(fs.pool.in_use(), 0);
    }

    #[test]
    fn open_save_correct_opened_file(){
        let image = temp_image("open_save_correct_opened_file");
        let device = FileDevice::create(image.to_str().unwrap(), 4 * MIB).unwrap();
        let pool = BufferPooll::new();
        let mut fs = Fs::format_fs(device, pool, None).unwrap();

        let id = fs.create_file("data", 0o644).unwrap();
        let fd = fs.open("data", R).unwrap();

        assert_eq!(fs.opened_files[fd], Some(OpenedFile { inode_id: id, offset: 0, flags: R}));
        assert_eq!(fs.pool.in_use(), 0);
    }
    
    #[test]
    fn open_unknown_name_return_error(){
        let image = temp_image("open_unknown_name_return_error");
        let device = FileDevice::create(image.to_str().unwrap(), 4 * MIB).unwrap();
        let pool = BufferPooll::new();
        let mut fs = Fs::format_fs(device, pool, None).unwrap();

        assert_eq!(fs.open("data", R), Err(FsError::ENOENT));
        assert_eq!(fs.pool.in_use(), 0);
    }

    #[test]
    fn open_dir_name_return_eisdir(){
        let image = temp_image("open_dir_name_return_eisdir");
        let device = FileDevice::create(image.to_str().unwrap(), 4 * MIB).unwrap();
        let pool = BufferPooll::new();
        let mut fs = Fs::format_fs(device, pool, None).unwrap();

        assert_eq!(fs.open(".", R), Err(FsError::EISDIR));
        assert_eq!(fs.open("..", R), Err(FsError::EISDIR));
        assert_eq!(fs.pool.in_use(), 0);
    }

    #[test]
    fn open_more_than_allowed_files_return_error(){
        let image = temp_image("open_more_than_allowed_files_return_error");
        let device = FileDevice::create(image.to_str().unwrap(), 4 * MIB).unwrap();
        let pool = BufferPooll::new();
        let mut fs = Fs::format_fs(device, pool, None).unwrap();

        for n in 0..MAX_OPEN_FILES{
            fs.create_file(&format!("data{}",n), 0o644).unwrap();
            fs.open(&format!("data{}",n), R).unwrap();
        }
        fs.create_file("data64", 0o644).unwrap();

        assert_eq!(fs.open("data64", R), Err(FsError::ENOMEM));
        assert_eq!(fs.pool.in_use(), 0);
    }

    #[test]
    fn open_two_files_have_separate_fds_and_counters(){
        let image = temp_image("open_two_files_have_separate_fds_and_counters");
        let device = FileDevice::create(image.to_str().unwrap(), 4 * MIB).unwrap();
        let pool = BufferPooll::new();
        let mut fs = Fs::format_fs(device, pool, None).unwrap();

        let id_a = fs.create_file("a", 0o644).unwrap();
        let id_b = fs.create_file("b", 0o644).unwrap();

        let fd_a = fs.open("a", R).unwrap();
        let fd_b = fs.open("b", R).unwrap();
        let fd_a2 = fs.open("a", R).unwrap();

        assert_eq!(fd_a, 0);
        assert_eq!(fd_b, 1);
        assert_eq!(fd_a2, 2);

        assert_eq!(fs.opened_files[fd_a], Some(OpenedFile { inode_id: id_a, offset: 0, flags: R }));
        assert_eq!(fs.opened_files[fd_b], Some(OpenedFile { inode_id: id_b, offset: 0, flags: R }));
        assert_eq!(fs.opened_files[fd_a2], Some(OpenedFile { inode_id: id_a, offset: 0, flags: R }));

        assert_eq!(fs.opened_inodes.get(&id_a), Some(&2));
        assert_eq!(fs.opened_inodes.get(&id_b), Some(&1));
        assert_eq!(fs.opened_inodes.len(), 2);
        assert_eq!(fs.pool.in_use(), 0);
    }

    #[test]
    fn close_correctly_updates_tables(){
        let image = temp_image("close_correctly_updates_tables");
        let device = FileDevice::create(image.to_str().unwrap(), 4 * MIB).unwrap();
        let pool = BufferPooll::new();
        let mut fs = Fs::format_fs(device, pool, None).unwrap();

        let id = fs.create_file("a", 0o644).unwrap();
        let fd = fs.open("a", R).unwrap();

        fs.close(fd).unwrap();
        assert_eq!(fs.opened_files[fd], None);
        assert_eq!(fs.opened_inodes.get(&id), None);
        assert_eq!(fs.pool.in_use(), 0);
    }

    #[test]
    fn close_one_of_two_fds_keeps_counter(){
        let image = temp_image("close_one_of_two_fds_keeps_counter");
        let device = FileDevice::create(image.to_str().unwrap(), 4 * MIB).unwrap();
        let pool = BufferPooll::new();
        let mut fs = Fs::format_fs(device, pool, None).unwrap();

        let id = fs.create_file("a", 0o644).unwrap();
        let fd1 = fs.open("a", R).unwrap();
        let fd2 = fs.open("a", R).unwrap();
        assert_eq!(fs.opened_inodes.get(&id), Some(&2));

        fs.close(fd1).unwrap();
        assert_eq!(fs.opened_files[fd1], None);
        assert_eq!(fs.opened_files[fd2], Some(OpenedFile { inode_id: id, offset: 0, flags: R }));
        assert_eq!(fs.opened_inodes.get(&id), Some(&1));

        fs.close(fd2).unwrap();
        assert_eq!(fs.opened_files[fd2], None);
        assert_eq!(fs.opened_inodes.get(&id), None);
        assert!(fs.opened_inodes.is_empty());
        assert_eq!(fs.pool.in_use(), 0);
    }

    #[test]
    fn close_invalid_fd_returns_err_and_changes_nothing(){
        let image = temp_image("close_invalid_fd_returns_err_and_changes_nothing");
        let device = FileDevice::create(image.to_str().unwrap(), 4 * MIB).unwrap();
        let pool = BufferPooll::new();
        let mut fs = Fs::format_fs(device, pool, None).unwrap();

        let id = fs.create_file("a", 0o644).unwrap();
        fs.open("a", R).unwrap();
        fs.close(0).unwrap();

        let files_before = fs.opened_files.clone();
        let inodes_before = fs.opened_inodes.clone();
        let free_inodes_before = fs.superblock.free_inodes;

        assert_eq!(fs.close(0), Err(FsError::EINVAL));
        assert_eq!(fs.close(100), Err(FsError::EINVAL));

        assert_eq!(fs.opened_files, files_before);
        assert_eq!(fs.opened_inodes, inodes_before);
        assert_eq!(fs.opened_inodes.get(&id), None);
        assert_eq!(fs.superblock.free_inodes, free_inodes_before);
        assert_eq!(fs.pool.in_use(), 0);
    }

    #[test]
    fn double_close_returns_err(){
        let image = temp_image("double_close_returns_err");
        let device = FileDevice::create(image.to_str().unwrap(), 4 * MIB).unwrap();
        let pool = BufferPooll::new();
        let mut fs = Fs::format_fs(device, pool, None).unwrap();

        fs.create_file("a", 0o644).unwrap();
        let fd = fs.open("a", R).unwrap();

        assert_eq!(fs.close(fd), Ok(()));
        assert_eq!(fs.close(fd), Err(FsError::EINVAL));

        assert_eq!(fs.opened_files[fd], None);
        assert!(fs.opened_inodes.is_empty());
        assert_eq!(fs.pool.in_use(), 0);
    }

    #[test]
    fn close_frees_slot_for_reuse(){
        let image = temp_image("close_frees_slot_for_reuse");
        let device = FileDevice::create(image.to_str().unwrap(), 4 * MIB).unwrap();
        let pool = BufferPooll::new();
        let mut fs = Fs::format_fs(device, pool, None).unwrap();

        let id_a = fs.create_file("a", 0o644).unwrap();
        let id_b = fs.create_file("b", 0o644).unwrap();
        let id_c = fs.create_file("c", 0o644).unwrap();

        assert_eq!(fs.open("a", R).unwrap(), 0);
        assert_eq!(fs.open("b", R).unwrap(), 1);
        assert_eq!(fs.open("c", R).unwrap(), 2);

        fs.close(1).unwrap();
        assert_eq!(fs.opened_files.len(), 3);
        assert_eq!(fs.opened_files[0], Some(OpenedFile { inode_id: id_a, offset: 0, flags: R }));
        assert_eq!(fs.opened_files[1], None);
        assert_eq!(fs.opened_files[2], Some(OpenedFile { inode_id: id_c, offset: 0, flags: R }));
        assert_eq!(fs.opened_inodes.get(&id_b), None);

        assert_eq!(fs.open("c", R).unwrap(), 1);
        assert_eq!(fs.opened_files[1], Some(OpenedFile { inode_id: id_c, offset: 0, flags: R }));
        assert_eq!(fs.opened_inodes.get(&id_c), Some(&2));
        assert_eq!(fs.opened_files.len(), 3);
        assert_eq!(fs.pool.in_use(), 0);
    }

    #[test]
    fn unlink_of_opened_file_frees_it_only_on_close(){
        let image = temp_image("unlink_of_opened_file_frees_it_only_on_close");
        let device = FileDevice::create(image.to_str().unwrap(), 4 * MIB).unwrap();
        let pool = BufferPooll::new();
        let mut fs = Fs::format_fs(device, pool, None).unwrap();

        let id = fs.create_file("a", 0o644).unwrap();
        let inodes_before = fs.superblock.free_inodes;
        let blocks_before = fs.superblock.free_blocks;

        let fd = fs.open("a", R).unwrap();
        fs.unlink("a").unwrap();

        assert_eq!(fs.stat_file("a"), Err(FsError::ENOENT));
        let mut inode = inode_table::read(id, &mut fs.device, &fs.superblock, &fs.pool).unwrap();
        assert_eq!(inode.nlink, 0);
        assert_eq!(inode.inode_type, Type::File);
        assert_eq!(fs.superblock.free_inodes, inodes_before);
        assert_eq!(fs.opened_inodes.get(&id), Some(&1));

        fs.close(fd).unwrap();

        inode = inode_table::read(id, &mut fs.device, &fs.superblock, &fs.pool).unwrap();
        assert_eq!(inode.inode_type, Type::Free);
        assert_eq!(fs.opened_files[fd], None);
        assert_eq!(fs.opened_inodes.get(&id), None);
        assert_eq!(fs.superblock.free_inodes, inodes_before + 1);
        assert_eq!(fs.superblock.free_blocks, blocks_before);
        assert_eq!(fs.pool.in_use(), 0);
    }

    #[test]
    fn opened_file_with_two_names_is_freed_only_after_close(){
        let image = temp_image("opened_file_with_two_names_is_freed_only_after_close");
        let device = FileDevice::create(image.to_str().unwrap(), 4 * MIB).unwrap();
        let pool = BufferPooll::new();
        let mut fs = Fs::format_fs(device, pool, None).unwrap();

        let id = fs.create_file("a", 0o644).unwrap();
        fs.link("a", "b").unwrap();
        let inodes_before = fs.superblock.free_inodes;
        let blocks_before = fs.superblock.free_blocks;

        let fd = fs.open("a", R).unwrap();

        fs.unlink("a").unwrap();
        assert_eq!(fs.stat_file("b").unwrap().nlink, 1);
        assert_eq!(fs.superblock.free_inodes, inodes_before);

        fs.unlink("b").unwrap();
        assert_eq!(fs.stat_file("b"), Err(FsError::ENOENT));
        let inode = inode_table::read(id, &mut fs.device, &fs.superblock, &fs.pool).unwrap();
        assert_eq!(inode.nlink, 0);
        assert_eq!(fs.superblock.free_inodes, inodes_before);

        fs.close(fd).unwrap();

        assert!(fs.opened_inodes.is_empty());
        assert_eq!(fs.superblock.free_inodes, inodes_before + 1);
        assert_eq!(fs.superblock.free_blocks, blocks_before);
        assert_eq!(fs.ls("").unwrap().len(), 2);
        assert_eq!(fs.pool.in_use(), 0);
    }

        #[test]
    fn seek_sets_offset_only_for_given_fd(){
        let image = temp_image("seek_sets_offset_only_for_given_fd");
        let device = FileDevice::create(image.to_str().unwrap(), 4 * MIB).unwrap();
        let pool = BufferPooll::new();
        let mut fs = Fs::format_fs(device, pool, None).unwrap();

        let id_a = fs.create_file("a", 0o644).unwrap();
        let id_b = fs.create_file("b", 0o644).unwrap();
        let fd_a = fs.open("a", R).unwrap();
        let fd_b = fs.open("b", R).unwrap();

        fs.seek(fd_a, 100).unwrap();

        assert_eq!(fs.opened_files[fd_a], Some(OpenedFile { inode_id: id_a, offset: 100, flags: R }));
        assert_eq!(fs.opened_files[fd_b], Some(OpenedFile { inode_id: id_b, offset: 0, flags: R }));
        assert_eq!(fs.pool.in_use(), 0);
    }

    #[test]
    fn seek_invalid_fd_returns_err_and_changes_nothing(){
        let image = temp_image("seek_invalid_fd_returns_err_and_changes_nothing");
        let device = FileDevice::create(image.to_str().unwrap(), 4 * MIB).unwrap();
        let pool = BufferPooll::new();
        let mut fs = Fs::format_fs(device, pool, None).unwrap();

        assert_eq!(fs.seek(0, 10), Err(FsError::EINVAL));

        fs.create_file("a", 0o644).unwrap();
        fs.create_file("b", 0o644).unwrap();
        fs.open("a", R).unwrap();
        fs.open("b", R).unwrap();
        fs.close(0).unwrap();

        let files_before = fs.opened_files.clone();
        let inodes_before = fs.opened_inodes.clone();

        assert_eq!(fs.seek(0, 10), Err(FsError::EINVAL));
        assert_eq!(fs.seek(100, 10), Err(FsError::EINVAL));

        assert_eq!(fs.opened_files, files_before);
        assert_eq!(fs.opened_inodes, inodes_before);
        assert_eq!(fs.pool.in_use(), 0);
    }

    #[test]
    fn seek_two_fds_of_same_file_have_independent_offsets(){
        let image = temp_image("seek_two_fds_of_same_file_have_independent_offsets");
        let device = FileDevice::create(image.to_str().unwrap(), 4 * MIB).unwrap();
        let pool = BufferPooll::new();
        let mut fs = Fs::format_fs(device, pool, None).unwrap();

        let id = fs.create_file("a", 0o644).unwrap();
        let fd1 = fs.open("a", R).unwrap();
        let fd2 = fs.open("a", R).unwrap();

        fs.seek(fd1, 5).unwrap();
        fs.seek(fd2, 50).unwrap();

        assert_eq!(fs.opened_files[fd1], Some(OpenedFile { inode_id: id, offset: 5, flags: R }));
        assert_eq!(fs.opened_files[fd2], Some(OpenedFile { inode_id: id, offset: 50, flags: R }));
        assert_eq!(fs.opened_inodes.get(&id), Some(&2));
        assert_eq!(fs.pool.in_use(), 0);
    }

    #[test]
    fn seek_twice_overwrites_offset(){
        let image = temp_image("seek_twice_overwrites_offset");
        let device = FileDevice::create(image.to_str().unwrap(), 4 * MIB).unwrap();
        let pool = BufferPooll::new();
        let mut fs = Fs::format_fs(device, pool, None).unwrap();

        let id = fs.create_file("a", 0o644).unwrap();
        let fd = fs.open("a", R).unwrap();

        fs.seek(fd, 1000).unwrap();
        fs.seek(fd, 7).unwrap();
        assert_eq!(fs.opened_files[fd], Some(OpenedFile { inode_id: id, offset: 7, flags: R }));

        fs.seek(fd, 0).unwrap();
        assert_eq!(fs.opened_files[fd], Some(OpenedFile { inode_id: id, offset: 0, flags: R }));
        assert_eq!(fs.pool.in_use(), 0);
    }

    #[test]
    fn seek_does_not_touch_disk_state(){
        let image = temp_image("seek_does_not_touch_disk_state");
        let device = FileDevice::create(image.to_str().unwrap(), 4 * MIB).unwrap();
        let pool = BufferPooll::new();
        let mut fs = Fs::format_fs(device, pool, None).unwrap();

        let id = fs.create_file("a", 0o644).unwrap();
        let fd = fs.open("a", R).unwrap();

        let inode_before = inode_table::read(id, &mut fs.device, &fs.superblock, &fs.pool).unwrap();
        let inodes_before = fs.superblock.free_inodes;
        let blocks_before = fs.superblock.free_blocks;
        let opened_before = fs.opened_inodes.clone();

        fs.seek(fd, 12345).unwrap();

        let inode_after = inode_table::read(id, &mut fs.device, &fs.superblock, &fs.pool).unwrap();
        assert_eq!(inode_after, inode_before);
        assert_eq!(fs.superblock.free_inodes, inodes_before);
        assert_eq!(fs.superblock.free_blocks, blocks_before);
        assert_eq!(fs.opened_inodes, opened_before);
        assert_eq!(fs.pool.in_use(), 0);
    }

    #[test]
    fn reopened_slot_starts_with_zero_offset(){
        let image = temp_image("reopened_slot_starts_with_zero_offset");
        let device = FileDevice::create(image.to_str().unwrap(), 4 * MIB).unwrap();
        let pool = BufferPooll::new();
        let mut fs = Fs::format_fs(device, pool, None).unwrap();

        let id = fs.create_file("a", 0o644).unwrap();
        let fd = fs.open("a", R).unwrap();
        fs.seek(fd, 500).unwrap();
        fs.close(fd).unwrap();

        let fd2 = fs.open("a", R).unwrap();
        assert_eq!(fd2, fd);
        assert_eq!(fs.opened_files[fd2], Some(OpenedFile { inode_id: id, offset: 0, flags: R}));
        assert_eq!(fs.pool.in_use(), 0);
    }

    #[test]
    fn seek_works_on_unlinked_opened_file(){
        let image = temp_image("seek_works_on_unlinked_opened_file");
        let device = FileDevice::create(image.to_str().unwrap(), 4 * MIB).unwrap();
        let pool = BufferPooll::new();
        let mut fs = Fs::format_fs(device, pool, None).unwrap();

        let id = fs.create_file("a", 0o644).unwrap();
        let fd = fs.open("a", R).unwrap();
        fs.unlink("a").unwrap();

        assert_eq!(fs.seek(fd, 42), Ok(()));
        assert_eq!(fs.opened_files[fd], Some(OpenedFile { inode_id: id, offset: 42, flags: R}));

        fs.close(fd).unwrap();
        assert_eq!(fs.seek(fd, 1), Err(FsError::EINVAL));
        assert_eq!(fs.pool.in_use(), 0);
    }

    #[test]
    fn write_file_returns_written_and_moves_offset(){
        let image = temp_image("write_file_returns_written_and_moves_offset");
        let device = FileDevice::create(image.to_str().unwrap(), 4 * MIB).unwrap();
        let pool = BufferPooll::new();
        let mut fs = Fs::format_fs(device, pool, None).unwrap();

        let id = fs.create_file("a", 0o644).unwrap();
        let fd = fs.open("a", R | W).unwrap();
        let text = "Hello, my name is Nastya".as_bytes();
        let written = fs.write(fd, text).unwrap();

        assert_eq!(written, text.len() as u64);
        assert_eq!(fs.opened_files.get(fd).unwrap().unwrap(), OpenedFile{
            inode_id: id,
            offset: written,
            flags:R | W
        });
        assert_eq!(fs.pool.in_use(), 0);
    }

    #[test]
    fn two_writes_in_row_append_offset(){
        let image = temp_image("two_writes_in_row_append_offset");
        let device = FileDevice::create(image.to_str().unwrap(), 4 * MIB).unwrap();
        let pool = BufferPooll::new();
        let mut fs = Fs::format_fs(device, pool, None).unwrap();

        let id = fs.create_file("a", 0o644).unwrap();
        let fd = fs.open("a", R | W).unwrap();
        let text = "Hello".as_bytes();
        fs.write(fd, text).unwrap();

        assert_eq!(fs.opened_files.get(fd).unwrap().unwrap(), OpenedFile{
            inode_id: id,
            offset: text.len() as u64,
            flags: R | W
        });

        let text2 = "World".as_bytes();
        fs.write(fd, text2).unwrap();

        assert_eq!(fs.opened_files.get(fd).unwrap().unwrap(), OpenedFile{
            inode_id: id,
            offset: (text.len() + text2.len()) as u64,
            flags: R | W
        });
        assert_eq!(fs.pool.in_use(), 0);
    }

    #[test]
    fn write_empty_buff_changes_nothing(){
        let image = temp_image("write_empty_buff_changes_nothing");
        let device = FileDevice::create(image.to_str().unwrap(), 4 * MIB).unwrap();
        let pool = BufferPooll::new();
        let mut fs = Fs::format_fs(device, pool, None).unwrap();

        assert_eq!(fs.write(0, b""), Err(FsError::EINVAL));

        fs.create_file("a", 0o644).unwrap();
        fs.create_file("b", 0o644).unwrap();
        fs.open("a", R | W).unwrap();
        fs.open("b", R | W).unwrap();
        fs.close(0).unwrap();

        let files_before = fs.opened_files.clone();
        let blocks_before = fs.superblock.free_blocks;

        assert_eq!(fs.write(0, b"x"), Err(FsError::EINVAL));
        assert_eq!(fs.write(100, b"x"), Err(FsError::EINVAL));

        assert_eq!(fs.opened_files, files_before);
        assert_eq!(fs.superblock.free_blocks, blocks_before);
        assert_eq!(fs.pool.in_use(), 0);
    }

    #[test]
    fn write_invalid_fd_returns_err_and_changes_nothing(){
        let image = temp_image("write_invalid_fd_returns_err_and_changes_nothing");
        let device = FileDevice::create(image.to_str().unwrap(), 4 * MIB).unwrap();
        let pool = BufferPooll::new();
        let mut fs = Fs::format_fs(device, pool, None).unwrap();

        let id = fs.create_file("a", 0o644).unwrap();
        let fd = fs.open("a", R | W).unwrap();
        fs.write(fd, b"").unwrap();

        assert_eq!(fs.opened_files.get(fd).unwrap().unwrap(), OpenedFile{
            inode_id: id,
            offset: 0,
            flags: R | W
        });  
    }

    #[test]
    fn write_to_full_disk_is_partial_then_enospc(){
        let image = temp_image("write_to_full_disk_is_partial_then_enospc");
        let device = FileDevice::create(image.to_str().unwrap(), 2 * MIB).unwrap();
        let pool = BufferPooll::new();
        let mut fs = Fs::format_fs(device, pool, Some(32)).unwrap();

        let id = fs.create_file("a", 0o644).unwrap();
        let fd = fs.open("a", R | W).unwrap();
        fs.write(fd, b"old").unwrap();

        let huge = vec![0u8; 500 * BLOCK_SIZE];
        let written = fs.write(fd, &huge).unwrap();

        assert!(written > 0 && written < huge.len() as u64);
        assert_eq!(fs.opened_files[fd], Some(OpenedFile { inode_id: id, offset: 3 + written, flags: R | W }));
        assert_eq!(fs.stat_file("a").unwrap().size, 3 + written);
        assert_eq!(fs.superblock.free_blocks, 0);

        let offset_before = fs.opened_files[fd];
        assert_eq!(fs.write(fd, b"x"), Err(FsError::ENOSPC));
        assert_eq!(fs.opened_files[fd], offset_before);
        assert_eq!(fs.stat_file("a").unwrap().size, 3 + written);
        assert_eq!(fs.pool.in_use(), 0);
    }

    #[test]
    fn write_through_two_fds_has_independent_offsets_shared_size(){
        let image = temp_image("write_through_two_fds_has_independent_offsets_shared_size");
        let device = FileDevice::create(image.to_str().unwrap(), 4 * MIB).unwrap();
        let pool = BufferPooll::new();
        let mut fs = Fs::format_fs(device, pool, None).unwrap();

        let id = fs.create_file("a", 0o644).unwrap();
        let fd1 = fs.open("a", R | W).unwrap();
        let fd2 = fs.open("a", R | W).unwrap();

        fs.write(fd1, b"12345").unwrap();

        assert_eq!(fs.opened_files[fd1], Some(OpenedFile { inode_id: id, offset: 5, flags: R | W }));
        assert_eq!(fs.opened_files[fd2], Some(OpenedFile { inode_id: id, offset: 0, flags: R | W }));
        assert_eq!(fs.stat_file("a").unwrap().size, 5);
        assert_eq!(fs.pool.in_use(), 0);
    }

    #[test]
    fn write_to_unlinked_file_is_freed_on_close(){
        let image = temp_image("write_to_unlinked_file_is_freed_on_close");
        let device = FileDevice::create(image.to_str().unwrap(), 4 * MIB).unwrap();
        let pool = BufferPooll::new();
        let mut fs = Fs::format_fs(device, pool, None).unwrap();

        let inodes_before = fs.superblock.free_inodes;
        let blocks_before = fs.superblock.free_blocks;

        fs.create_file("a", 0o644).unwrap();
        let fd = fs.open("a", R | W).unwrap();
        fs.unlink("a").unwrap();
        fs.write(fd, &vec![1u8; 3 * BLOCK_SIZE]).unwrap();
        assert_eq!(fs.superblock.free_blocks, blocks_before - 3);

        fs.close(fd).unwrap();
        assert_eq!(fs.superblock.free_inodes, inodes_before);
        assert_eq!(fs.superblock.free_blocks, blocks_before);
        assert_eq!(fs.pool.in_use(), 0);
    }

    #[test]
    fn read_returns_written_data() {
        let image = temp_image("read_returns_written_data");
        let device = FileDevice::create(image.to_str().unwrap(), 4 * MIB).unwrap();
        let pool = BufferPooll::new();
        let mut fs = Fs::format_fs(device, pool, None).unwrap();

        fs.create_file("a", 0o644).unwrap();
        let fd = fs.open("a", R | W).unwrap();
        fs.write(fd, b"Hello").unwrap();

        fs.seek(fd, 0).unwrap();
        let mut buf = [0u8; 5];
        let n = fs.read(fd, &mut buf).unwrap();

        assert_eq!(n, 5);
        assert_eq!(&buf, b"Hello");
        assert_eq!(fs.pool.in_use(), 0);
    }

    #[test]
    fn read_at_eof_returns_zero() {
        let image = temp_image("read_at_eof_returns_zero");
        let device = FileDevice::create(image.to_str().unwrap(), 4 * MIB).unwrap();
        let pool = BufferPooll::new();
        let mut fs = Fs::format_fs(device, pool, None).unwrap();

        fs.create_file("a", 0o644).unwrap();
        let fd = fs.open("a", R).unwrap();
        let mut buf = [0u8; 10];

        assert_eq!(fs.read(fd, &mut buf).unwrap(), 0);
        assert_eq!(fs.pool.in_use(), 0);
    }

    #[test]
    fn truncate_grow_empty_file_creates_no_blocks(){
        let image = temp_image("truncate_grow_empty_file_creates_no_blocks");
        let device = FileDevice::create(image.to_str().unwrap(), 4 * MIB).unwrap();
        let pool = BufferPooll::new();
        let mut fs = Fs::format_fs(device, pool, None).unwrap();

        fs.create_file("a", 0o644).unwrap();
        let blocks_before = fs.superblock.free_blocks;

        fs.truncate("a", 3 * BLOCK_SIZE as u64 + 100).unwrap();

        let inode = fs.stat_file("a").unwrap();
        assert_eq!(inode.size, 3 * BLOCK_SIZE as u64 + 100);
        assert_eq!(inode.direct, [0u32; 12]);
        assert_eq!(fs.superblock.free_blocks, blocks_before);
        assert_eq!(fs.pool.in_use(), 0);
    }

    #[test]
    fn truncate_grow_reads_zeros(){
        let image = temp_image("truncate_grow_reads_zeros");
        let device = FileDevice::create(image.to_str().unwrap(), 4 * MIB).unwrap();
        let pool = BufferPooll::new();
        let mut fs = Fs::format_fs(device, pool, None).unwrap();

        fs.create_file("a", 0o644).unwrap();
        let fd = fs.open("a", R | W).unwrap();
        fs.truncate("a", 2 * BLOCK_SIZE as u64).unwrap();

        let mut buf = [0xFFu8; 2 * BLOCK_SIZE];
        let n = fs.read(fd, &mut buf).unwrap();

        assert_eq!(n, 2 * BLOCK_SIZE as u64);
        assert!(buf.iter().all(|&b| b == 0));
        assert_eq!(fs.pool.in_use(), 0);
    }

    #[test]
    fn truncate_grow_keeps_old_data_and_zero_fills(){
        let image = temp_image("truncate_grow_keeps_old_data_and_zero_fills");
        let device = FileDevice::create(image.to_str().unwrap(), 4 * MIB).unwrap();
        let pool = BufferPooll::new();
        let mut fs = Fs::format_fs(device, pool, None).unwrap();

        fs.create_file("a", 0o644).unwrap();
        let fd = fs.open("a", R | W).unwrap();
        fs.write(fd, "Hello".as_bytes()).unwrap();
        let blocks_after_write = fs.superblock.free_blocks;

        fs.truncate("a", 3 * BLOCK_SIZE as u64).unwrap();

        assert_eq!(fs.superblock.free_blocks, blocks_after_write);

        fs.seek(fd, 0).unwrap();
        let mut buf = [0xFFu8; 3 * BLOCK_SIZE];
        let n = fs.read(fd, &mut buf).unwrap();

        assert_eq!(n, 3 * BLOCK_SIZE as u64);
        assert_eq!(&buf[..5], b"Hello");
        assert!(buf[5..].iter().all(|&b| b == 0));
        assert_eq!(fs.pool.in_use(), 0);
    }

    #[test]
    fn truncate_shrink_frees_blocks_and_keeps_head(){
        let image = temp_image("truncate_shrink_frees_blocks_and_keeps_head");
        let device = FileDevice::create(image.to_str().unwrap(), 4 * MIB).unwrap();
        let pool = BufferPooll::new();
        let mut fs = Fs::format_fs(device, pool, None).unwrap();

        fs.create_file("a", 0o644).unwrap();
        let fd = fs.open("a", R | W).unwrap();
        let blocks_before = fs.superblock.free_blocks;

        let data = [0xAAu8; 3*BLOCK_SIZE];
        fs.write(fd, &data).unwrap();
        assert_eq!(fs.superblock.free_blocks, blocks_before - 3);

        let new_size = BLOCK_SIZE + 10;
        fs.truncate("a", new_size as u64).unwrap();

        assert_eq!(fs.stat_file("a").unwrap().size, new_size as u64);
        assert_eq!(fs.superblock.free_blocks, blocks_before - 2);

        fs.seek(fd, 0).unwrap();
        let mut buf = [0u8; 3 * BLOCK_SIZE];
        let n = fs.read(fd, &mut buf).unwrap();

        assert_eq!(n, new_size as u64);
        assert_eq!(&buf[..new_size], &data[..new_size]);
        assert_eq!(fs.pool.in_use(), 0);
    }

    #[test]
    fn truncate_to_zero_frees_all_blocks(){
        let image = temp_image("truncate_to_zero_frees_all_blocks");
        let device = FileDevice::create(image.to_str().unwrap(), 4 * MIB).unwrap();
        let pool = BufferPooll::new();
        let mut fs = Fs::format_fs(device, pool, None).unwrap();

        fs.create_file("a", 0o644).unwrap();
        let fd = fs.open("a", R | W).unwrap();
        let blocks_before = fs.superblock.free_blocks;

        fs.write(fd, &vec![7u8; 3 * BLOCK_SIZE]).unwrap();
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
        let image = temp_image("truncate_shrink_frees_indirect_block_too");
        let device = FileDevice::create(image.to_str().unwrap(), 4 * MIB).unwrap();
        let pool = BufferPooll::new();
        let mut fs = Fs::format_fs(device, pool, None).unwrap();

        fs.create_file("a", 0o644).unwrap();
        let fd = fs.open("a", R | W).unwrap();
        let blocks_before = fs.superblock.free_blocks;

        fs.write(fd, &[1u8; 20 * BLOCK_SIZE]).unwrap();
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
        let image = temp_image("truncate_to_same_size_changes_nothing");
        let device = FileDevice::create(image.to_str().unwrap(), 4 * MIB).unwrap();
        let pool = BufferPooll::new();
        let mut fs = Fs::format_fs(device, pool, None).unwrap();

        fs.create_file("a", 0o644).unwrap();
        let fd = fs.open("a", R | W).unwrap();
        fs.write(fd, b"Hello").unwrap();

        let inode_before = fs.stat_file("a").unwrap();
        let blocks_before = fs.superblock.free_blocks;

        fs.truncate("a", 5).unwrap();

        assert_eq!(fs.stat_file("a").unwrap(), inode_before);
        assert_eq!(fs.superblock.free_blocks, blocks_before);
        assert_eq!(fs.pool.in_use(), 0);
    }

    #[test]
    fn truncate_returns_errors_and_changes_nothing(){
        let image = temp_image("truncate_returns_errors_and_changes_nothing");
        let device = FileDevice::create(image.to_str().unwrap(), 4 * MIB).unwrap();
        let pool = BufferPooll::new();
        let mut fs = Fs::format_fs(device, pool, None).unwrap();

        fs.create_file("a", 0o644).unwrap();
        let fd = fs.open("a", R | W).unwrap();
        fs.write(fd, b"Hello").unwrap();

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
        let image = temp_image("truncate_with_two_names_changes_both");
        let device = FileDevice::create(image.to_str().unwrap(), 4 * MIB).unwrap();
        let pool = BufferPooll::new();
        let mut fs = Fs::format_fs(device, pool, None).unwrap();

        fs.create_file("a", 0o644).unwrap();
        fs.link("a", "b").unwrap();

        fs.truncate("b", 777).unwrap();

        assert_eq!(fs.stat_file("a").unwrap().size, 777);
        assert_eq!(fs.stat_file("b").unwrap().size, 777);
        assert_eq!(fs.pool.in_use(), 0);
    }

    #[test]
    fn unlink_and_close_after_truncate_free_everything(){
        let image = temp_image("unlink_and_close_after_truncate_free_everything");
        let device = FileDevice::create(image.to_str().unwrap(), 4 * MIB).unwrap();
        let pool = BufferPooll::new();
        let mut fs = Fs::format_fs(device, pool, None).unwrap();

        let inodes_before = fs.superblock.free_inodes;
        let blocks_before = fs.superblock.free_blocks;

        fs.create_file("a", 0o644).unwrap();
        let fd = fs.open("a", R | W).unwrap();
        fs.write(fd, &[3u8; 4 * BLOCK_SIZE]).unwrap();
        fs.truncate("a", 2 * BLOCK_SIZE as u64).unwrap();
        fs.truncate("a", 6 * BLOCK_SIZE as u64).unwrap();

        fs.unlink("a").unwrap();
        fs.close(fd).unwrap();

        assert_eq!(fs.superblock.free_inodes, inodes_before);
        assert_eq!(fs.superblock.free_blocks, blocks_before);
        assert_eq!(fs.pool.in_use(), 0);
    }

    #[test]
    fn symlink_created_correctly(){
        let image = temp_image("symlink_created_correctly");
        let device = FileDevice::create(image.to_str().unwrap(), 4 * MIB).unwrap();
        let pool = BufferPooll::new();
        let mut fs = Fs::format_fs(device, pool, None).unwrap();

        mk_node_tree(&mut fs.device, &fs.pool, &mut fs.superblock);

        fs.create_file("/a/file", 0o644).unwrap();
        fs.symlink("/a/file", "/a/b/symlink").unwrap();

        let mut inode = fs.stat_file("/a/b/symlink").unwrap();
        assert_eq!(inode.inode_type, Type::Symlink);
        assert_ne!(inode.direct[0], 0);
        let mut buff = [0u8; "/a/file".len()];
        read_file(&mut fs.device, &fs.pool, &mut fs.superblock, &mut inode, 0, &mut buff[..]).unwrap();
        let fd = fs.open("/a/b/symlink", R | W).unwrap();
        fs.read(fd, &mut buff[..]).unwrap();
        assert_eq!(buff.to_ascii_lowercase(), b"/a/file");
        assert_eq!(fs.pool.in_use(), 0)
    }

    #[test]
    fn symlink_target_length_limits(){
        let image = temp_image("symlink_target_length_limits");
        let device = FileDevice::create(image.to_str().unwrap(), 4 * MIB).unwrap();
        let pool = BufferPooll::new();
        let mut fs = Fs::format_fs(device, pool, None).unwrap();

        let inodes_before = fs.superblock.free_inodes;
        let blocks_before = fs.superblock.free_blocks;

        assert_eq!(fs.symlink("", "empty"), Err(FsError::EINVAL));
        assert_eq!(fs.symlink(&"a".repeat(BLOCK_SIZE + 1), "long"), Err(FsError::ENAMETOOLONG));

        assert_eq!(fs.superblock.free_inodes, inodes_before);
        assert_eq!(fs.superblock.free_blocks, blocks_before);
        assert_eq!(fs.ls(".").unwrap().len(), 2);

        fs.symlink(&"a".repeat(BLOCK_SIZE), "max").unwrap();
        assert_eq!(fs.stat_file("max").unwrap().size, BLOCK_SIZE as u64);
        assert_eq!(fs.pool.in_use(), 0);
    }

    #[test]
    fn symlink_with_existing_name_returns_eexist_and_changes_nothing(){
        let image = temp_image("symlink_with_existing_name_returns_eexist_and_changes_nothing");
        let device = FileDevice::create(image.to_str().unwrap(), 4 * MIB).unwrap();
        let pool = BufferPooll::new();
        let mut fs = Fs::format_fs(device, pool, None).unwrap();

        fs.create_file("file", 0o644).unwrap();
        fs.symlink("target", "link").unwrap();

        let inodes_before = fs.superblock.free_inodes;
        let blocks_before = fs.superblock.free_blocks;

        assert_eq!(fs.symlink("other", "file"), Err(FsError::EEXIST));
        assert_eq!(fs.symlink("other", "link"), Err(FsError::EEXIST));

        assert_eq!(fs.superblock.free_inodes, inodes_before);
        assert_eq!(fs.superblock.free_blocks, blocks_before);
        assert_eq!(fs.stat_file("link").unwrap().size, "target".len() as u64);
        assert_eq!(fs.pool.in_use(), 0);
    }

    #[test]
    fn symlink_with_invalid_path_changes_nothing(){
        let image = temp_image("symlink_with_invalid_path_changes_nothing");
        let device = FileDevice::create(image.to_str().unwrap(), 4 * MIB).unwrap();
        let pool = BufferPooll::new();
        let mut fs = Fs::format_fs(device, pool, None).unwrap();

        let inodes_before = fs.superblock.free_inodes;
        let blocks_before = fs.superblock.free_blocks;

        assert_eq!(fs.symlink("target", "link/"), Err(FsError::EINVAL));
        assert_eq!(fs.symlink("target", ""), Err(FsError::EINVAL));
        assert_eq!(fs.symlink("target", "nope/link"), Err(FsError::ENOENT));

        assert_eq!(fs.superblock.free_inodes, inodes_before);
        assert_eq!(fs.superblock.free_blocks, blocks_before);
        assert_eq!(fs.ls(".").unwrap().len(), 2);
        assert_eq!(fs.pool.in_use(), 0);
    }

    #[test]
    fn unlink_symlink_frees_inode_and_block(){
        let image = temp_image("unlink_symlink_frees_inode_and_block");
        let device = FileDevice::create(image.to_str().unwrap(), 4 * MIB).unwrap();
        let pool = BufferPooll::new();
        let mut fs = Fs::format_fs(device, pool, None).unwrap();

        let inodes_before = fs.superblock.free_inodes;
        let blocks_before = fs.superblock.free_blocks;

        let id = fs.symlink("target", "link").unwrap();
        fs.unlink("link").unwrap();

        assert_eq!(fs.stat_file("link"), Err(FsError::ENOENT));
        let inode = inode_table::read(id, &mut fs.device, &fs.superblock, &fs.pool).unwrap();
        assert_eq!(inode.inode_type, Type::Free);
        assert_eq!(fs.superblock.free_inodes, inodes_before);
        assert_eq!(fs.superblock.free_blocks, blocks_before);
        assert_eq!(fs.ls(".").unwrap().len(), 2);
        assert_eq!(fs.pool.in_use(), 0);
    }

    #[test]
    fn ls_after_mkdir_returns_dot_and_dotdot() {
        let image = temp_image("ls_after_mkdir_returns_dot_and_dotdot");
        let device = FileDevice::create(image.to_str().unwrap(), 4 * MIB).unwrap();
        let pool = BufferPooll::new();
        let mut fs = Fs::format_fs(device, pool, None).unwrap();

        let created = fs.mkdir("dir", 0o755).unwrap();
        let list = fs.ls("dir").unwrap();
        assert_eq!(list.len(), 2);
        println!("{:?}", list);
        assert_eq!(list[0], (created, ".".to_string()));
        assert_eq!(list[1], (ROOT_INODE, "..".to_string()));
        assert_eq!(fs.pool.in_use(), 0);
    }

    #[test]
    fn nested_paths_works() {
        let image = temp_image("nested_paths_works");
        let device = FileDevice::create(image.to_str().unwrap(), 4 * MIB).unwrap();
        let pool = BufferPooll::new();
        let mut fs = Fs::format_fs(device, pool, None).unwrap();

        fs.mkdir("dir", 0o755).unwrap();
        let id2 = fs.mkdir("/dir/a", 0o755).unwrap();
        assert_eq!(fs.mkdir("dir/a/", 0o755), Err(FsError::EEXIST));

        let list = fs.ls("dir").unwrap();
        assert_eq!(list.len(), 3);
        assert_eq!(list[2], (id2, "a".to_string()));
    }

    #[test]
    fn creating_existing_dir_returns_err() {
        let image = temp_image("creating_existing_dir_returns_err");
        let device = FileDevice::create(image.to_str().unwrap(), 4 * MIB).unwrap();
        let pool = BufferPooll::new();
        let mut fs = Fs::format_fs(device, pool, None).unwrap();

        fs.mkdir("dir", 0o755).unwrap();
        fs.mkdir("/dir/a", 0o755).unwrap();
        let mut inode = fs.stat_file("dir").unwrap();
        let nlink_before = inode.nlink;
        assert_eq!(fs.mkdir("dir/a/", 0o755), Err(FsError::EEXIST));
        assert_eq!(fs.mkdir("/", 0o755), Err(FsError::EEXIST));
        assert_eq!(fs.mkdir(".", 0o755), Err(FsError::EEXIST));
        assert_eq!(fs.mkdir("..", 0o755), Err(FsError::EEXIST));

        inode = fs.stat_file("dir").unwrap();
        let list = fs.ls("dir").unwrap();
        assert_eq!(inode.nlink, nlink_before);
        assert_eq!(list.len(), 3);
    }

    #[test]
    fn mkdir_returns_correct_errors(){
        let image = temp_image("mkdir_returns_correct_errors");
        let device = FileDevice::create(image.to_str().unwrap(), 4 * MIB).unwrap();
        let pool = BufferPooll::new();
        let mut fs = Fs::format_fs(device, pool, None).unwrap();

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
        let image = temp_image("rollback_works");
        let device = FileDevice::create(image.to_str().unwrap(), 4 * MIB).unwrap();
        let pool = BufferPooll::new();
        let mut fs = Fs::format_fs(device, pool, None).unwrap();

        fs.mkdir("dir", 0o755).unwrap(); 
        let inodes_before = fs.superblock.free_inodes;
        let blocks_before = fs.superblock.free_blocks;
        let mut inode = fs.stat_file("dir").unwrap();
        let nlink_before = inode.nlink;

        assert_eq!(fs.mkdir(&format!("/dir/{}", "a".repeat(60)), 0o755), Err(FsError::ENAMETOOLONG));
        assert_eq!(fs.superblock.free_blocks, blocks_before);
        assert_eq!(fs.superblock.free_inodes, inodes_before);
        inode = fs.stat_file("dir").unwrap();

        assert_eq!(inode.nlink, nlink_before);
    }

    #[test]
    fn rmdir_removes_dir_and_restores_state(){
        let image = temp_image("rmdir_removes_dir_and_restores_state");
        let device = FileDevice::create(image.to_str().unwrap(), 4 * MIB).unwrap();
        let pool = BufferPooll::new();
        let mut fs = Fs::format_fs(device, pool, None).unwrap();

        let inodes_before = fs.superblock.free_inodes;
        let blocks_before = fs.superblock.free_blocks;
        let nlink_before = fs.stat_file("/").unwrap().nlink;

        let id = fs.mkdir("dir", 0o755).unwrap();
        fs.rmdir("dir").unwrap();

        assert_eq!(fs.stat_file("dir"), Err(FsError::ENOENT));
        let inode = inode_table::read(id, &mut fs.device, &fs.superblock, &fs.pool).unwrap();
        assert_eq!(inode.inode_type, Type::Free);
        assert_eq!(fs.superblock.free_inodes, inodes_before);
        assert_eq!(fs.superblock.free_blocks, blocks_before);
        assert_eq!(fs.stat_file("/").unwrap().nlink, nlink_before);
        assert_eq!(fs.ls(".").unwrap().len(), 2);
        assert_eq!(fs.pool.in_use(), 0);
    }

    #[test]
    fn rmdir_allows_recreating_same_name(){
        let image = temp_image("rmdir_allows_recreating_same_name");
        let device = FileDevice::create(image.to_str().unwrap(), 4 * MIB).unwrap();
        let pool = BufferPooll::new();
        let mut fs = Fs::format_fs(device, pool, None).unwrap();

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
        let image = temp_image("rmdir_non_empty_returns_enotempty_and_changes_nothing");
        let device = FileDevice::create(image.to_str().unwrap(), 4 * MIB).unwrap();
        let pool = BufferPooll::new();
        let mut fs = Fs::format_fs(device, pool, None).unwrap();

        fs.mkdir("dir", 0o755).unwrap();
        fs.mkdir("dir/sub", 0o755).unwrap();
        fs.create_file("dir/file", 0o644).unwrap();
        fs.symlink("target", "dir/link").unwrap();

        let inodes_before = fs.superblock.free_inodes;
        let blocks_before = fs.superblock.free_blocks;
        let nlink_before = fs.stat_file("/").unwrap().nlink;

        assert_eq!(fs.rmdir("dir"), Err(FsError::ENOTEMPTY));
        assert_eq!(fs.rmdir("dir/sub"), Ok(()));
        assert_eq!(fs.rmdir("dir"), Err(FsError::ENOTEMPTY));

        assert_eq!(fs.superblock.free_inodes, inodes_before + 1);
        assert_eq!(fs.superblock.free_blocks, blocks_before + 1);
        assert_eq!(fs.stat_file("/").unwrap().nlink, nlink_before);
        assert_eq!(fs.ls("dir").unwrap().len(), 4);
        assert_eq!(fs.pool.in_use(), 0);
    }

    #[test]
    fn rmdir_on_file_and_symlink_returns_enotdir(){
        let image = temp_image("rmdir_on_file_and_symlink_returns_enotdir");
        let device = FileDevice::create(image.to_str().unwrap(), 4 * MIB).unwrap();
        let pool = BufferPooll::new();
        let mut fs = Fs::format_fs(device, pool, None).unwrap();

        fs.mkdir("dir", 0o755).unwrap();
        fs.create_file("file", 0o644).unwrap();
        fs.symlink("dir", "link").unwrap();

        let inodes_before = fs.superblock.free_inodes;
        let blocks_before = fs.superblock.free_blocks;

        assert_eq!(fs.rmdir("file"), Err(FsError::ENOTDIR));
        assert_eq!(fs.rmdir("link"), Err(FsError::ENOTDIR));

        assert_eq!(fs.superblock.free_inodes, inodes_before);
        assert_eq!(fs.superblock.free_blocks, blocks_before);
        assert_eq!(fs.ls(".").unwrap().len(), 5);
        assert_eq!(fs.pool.in_use(), 0);
    }

    #[test]
    fn rmdir_missing_path_returns_enoent(){
        let image = temp_image("rmdir_missing_path_returns_enoent");
        let device = FileDevice::create(image.to_str().unwrap(), 4 * MIB).unwrap();
        let pool = BufferPooll::new();
        let mut fs = Fs::format_fs(device, pool, None).unwrap();

        fs.mkdir("dir", 0o755).unwrap();

        assert_eq!(fs.rmdir("nope"), Err(FsError::ENOENT));
        assert_eq!(fs.rmdir("dir/nope"), Err(FsError::ENOENT));
        assert_eq!(fs.rmdir("nope/a/b"), Err(FsError::ENOENT));

        assert_eq!(fs.ls(".").unwrap().len(), 3);
        assert_eq!(fs.pool.in_use(), 0);
    }

    #[test]
    fn rmdir_invalid_targets_return_einval_and_change_nothing(){
        let image = temp_image("rmdir_invalid_targets_return_einval_and_change_nothing");
        let device = FileDevice::create(image.to_str().unwrap(), 4 * MIB).unwrap();
        let pool = BufferPooll::new();
        let mut fs = Fs::format_fs(device, pool, None).unwrap();

        fs.mkdir("dir", 0o755).unwrap();
        fs.mkdir("dir/a", 0o755).unwrap();
        fs.rmdir("dir/a").unwrap();

        let inodes_before = fs.superblock.free_inodes;
        let blocks_before = fs.superblock.free_blocks;
        let nlink_before = fs.stat_file("/").unwrap().nlink;

        assert_eq!(fs.rmdir(""), Err(FsError::EINVAL));
        assert_eq!(fs.rmdir("/"), Err(FsError::EINVAL));
        assert_eq!(fs.rmdir("."), Err(FsError::EINVAL));
        assert_eq!(fs.rmdir(".."), Err(FsError::EINVAL));
        assert_eq!(fs.rmdir("dir/."), Err(FsError::EINVAL));
        assert_eq!(fs.rmdir("dir/.."), Err(FsError::EINVAL));

        assert_eq!(fs.superblock.free_inodes, inodes_before);
        assert_eq!(fs.superblock.free_blocks, blocks_before);
        assert_eq!(fs.stat_file("/").unwrap().nlink, nlink_before);
        assert_eq!(fs.ls("/").unwrap().len(), 3);
        assert_eq!(fs.pool.in_use(), 0);
    }

        #[test]
    fn cd_relative_path_changes_where_files_are_created(){
        let image = temp_image("cd_relative_path_changes_where_files_are_created");
        let device = FileDevice::create(image.to_str().unwrap(), 4 * MIB).unwrap();
        let pool = BufferPooll::new();
        let mut fs = Fs::format_fs(device, pool, None).unwrap();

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
        let image = temp_image("cd_dotdot_and_root_work");
        let device = FileDevice::create(image.to_str().unwrap(), 4 * MIB).unwrap();
        let pool = BufferPooll::new();
        let mut fs = Fs::format_fs(device, pool, None).unwrap();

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
        let image = temp_image("cd_through_symlink_to_dir");
        let device = FileDevice::create(image.to_str().unwrap(), 4 * MIB).unwrap();
        let pool = BufferPooll::new();
        let mut fs = Fs::format_fs(device, pool, None).unwrap();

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
        let image = temp_image("cd_invalid_path_returns_err_and_keeps_cwd");
        let device = FileDevice::create(image.to_str().unwrap(), 4 * MIB).unwrap();
        let pool = BufferPooll::new();
        let mut fs = Fs::format_fs(device, pool, None).unwrap();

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
        let image = temp_image("absolute_paths_work_after_cd");
        let device = FileDevice::create(image.to_str().unwrap(), 4 * MIB).unwrap();
        let pool = BufferPooll::new();
        let mut fs = Fs::format_fs(device, pool, None).unwrap();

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
    fn create_file_with_invalid_mode_returns_einval_and_changes_nothing(){
        let image = temp_image("create_file_with_invalid_mode_returns_einval_and_changes_nothing");
        let device = FileDevice::create(image.to_str().unwrap(), 4 * MIB).unwrap();
        let pool = BufferPooll::new();
        let mut fs = Fs::format_fs(device, pool, None).unwrap();

        let inodes_before = fs.superblock.free_inodes;
        let blocks_before = fs.superblock.free_blocks;

        assert_eq!(fs.create_file("a", 0o1000), Err(FsError::EINVAL));
        assert_eq!(fs.create_file("b", 0o4755), Err(FsError::EINVAL));
        assert_eq!(fs.create_file("c", 0o10000), Err(FsError::EINVAL));

        assert_eq!(fs.superblock.free_inodes, inodes_before);
        assert_eq!(fs.superblock.free_blocks, blocks_before);
        assert_eq!(fs.ls("").unwrap().len(), 2);
        assert_eq!(fs.pool.in_use(), 0);
    }

    #[test]
    fn created_inode_gets_mode_and_owner_of_current_user(){
        let image = temp_image("created_inode_gets_mode_and_owner_of_current_user");
        let device = FileDevice::create(image.to_str().unwrap(), 4 * MIB).unwrap();
        let pool = BufferPooll::new();
        let mut fs = Fs::format_fs(device, pool, None).unwrap();

        let user = CurrentUser { uid: 1000, gid: 1000 };
        fs.set_user(user);

        let f = fs.create_file("f", 0o640).unwrap();
        let d = fs.mkdir("d", 0o750).unwrap();

        let file = inode_table::read(f, &mut fs.device, &fs.superblock, &fs.pool).unwrap();
        let dir = inode_table::read(d, &mut fs.device, &fs.superblock, &fs.pool).unwrap();

        assert_eq!((file.mode, file.uid, file.gid), (0o640, 1000, 1000));
        assert_eq!((dir.mode, dir.uid, dir.gid), (0o750, 1000, 1000));
        assert_eq!(fs.pool.in_use(), 0);
    }

    const USER: CurrentUser = CurrentUser { uid: 1000, gid: 1000 };
    const OTHER: CurrentUser = CurrentUser { uid: 2000, gid: 2000 };

    #[test]
    fn modifying_dir_without_write_returns_eacces_and_changes_nothing(){
        let image = temp_image("modifying_dir_without_write");
        let device = FileDevice::create(image.to_str().unwrap(), 4 * MIB).unwrap();
        let pool = BufferPooll::new();
        let mut fs = Fs::format_fs(device, pool, None).unwrap();
        fs.mkdir("ro", 0o755).unwrap();
        fs.create_file("ro/f", 0o666).unwrap();
        fs.create_file("outside", 0o666).unwrap();

        fs.set_user(USER);
        let inodes_before = fs.superblock.free_inodes;
        let blocks_before = fs.superblock.free_blocks;

        assert_eq!(fs.create_file("ro/new", 0o644), Err(FsError::EACCES));
        assert_eq!(fs.mkdir("ro/d", 0o755), Err(FsError::EACCES));
        assert_eq!(fs.symlink("target", "ro/l"), Err(FsError::EACCES));
        assert_eq!(fs.link("outside", "ro/hard"), Err(FsError::EACCES));
        assert_eq!(fs.unlink("ro/f"), Err(FsError::EACCES));
        assert_eq!(fs.rmdir("ro/sub"), Err(FsError::EACCES));

        assert_eq!(fs.superblock.free_inodes, inodes_before);
        assert_eq!(fs.superblock.free_blocks, blocks_before);
        assert_eq!(fs.stat_file("outside").unwrap().nlink, 1);
        fs.set_user(ROOT_USER);
        assert_eq!(fs.ls("ro").unwrap().len(), 3);
        assert_eq!(fs.pool.in_use(), 0);
    }

    #[test]
    fn ls_needs_read_and_cd_needs_exec(){
        let image = temp_image("ls_needs_read_and_cd_needs_exec");
        let device = FileDevice::create(image.to_str().unwrap(), 4 * MIB).unwrap();
        let pool = BufferPooll::new();
        let mut fs = Fs::format_fs(device, pool, None).unwrap();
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
    fn path_through_dir_without_exec_is_denied(){
        let image = temp_image("path_through_dir_without_exec");
        let device = FileDevice::create(image.to_str().unwrap(), 4 * MIB).unwrap();
        let pool = BufferPooll::new();
        let mut fs = Fs::format_fs(device, pool, None).unwrap();
        fs.mkdir("secret", 0o700).unwrap();
        fs.create_file("secret/f", 0o666).unwrap();

        fs.set_user(USER);

        assert_eq!(fs.stat_file("secret/f"), Err(FsError::EACCES));
        assert_eq!(fs.open("secret/f", R), Err(FsError::EACCES));
        assert_eq!(fs.truncate("secret/f", 0), Err(FsError::EACCES));
        assert_eq!(fs.create_file("secret/g", 0o644), Err(FsError::EACCES));
        assert_eq!(fs.pool.in_use(), 0);
    }

    #[test]
    fn file_access_depends_on_owner_and_other_class(){
        let image = temp_image("file_access_depends_on");
        let device = FileDevice::create(image.to_str().unwrap(), 4 * MIB).unwrap();
        let pool = BufferPooll::new();
        let mut fs = Fs::format_fs(device, pool, None).unwrap();
        fs.mkdir("home", 0o777).unwrap();

        fs.set_user(USER);
        fs.create_file("home/f", 0o600).unwrap();
        fs.truncate("home/f", 100).unwrap();
        let fd = fs.open("home/f", R).unwrap();
        fs.close(fd).unwrap();

        fs.set_user(OTHER);
        assert_eq!(fs.truncate("home/f", 0), Err(FsError::EACCES));
        assert_eq!(fs.open("home/f", R), Err(FsError::EACCES));
        assert_eq!(fs.stat_file("home/f").unwrap().size, 100);
        assert!(fs.opened_files.iter().all(|f| f.is_none()));
        assert!(fs.opened_inodes.is_empty());
        assert_eq!(fs.pool.in_use(), 0);
    }

    #[test]
    fn root_ignores_permission_bits(){
        let image = temp_image("root_ignores_permission_bits");
        let device = FileDevice::create(image.to_str().unwrap(), 4 * MIB).unwrap();
        let pool = BufferPooll::new();
        let mut fs = Fs::format_fs(device, pool, None).unwrap();
        fs.mkdir("locked", 0o000).unwrap();

        fs.create_file("locked/f", 0o000).unwrap();
        fs.truncate("locked/f", 10).unwrap();
        let fd = fs.open("locked/f", R | W).unwrap();
        fs.close(fd).unwrap();
        fs.cd("locked").unwrap();
        assert_eq!(fs.ls("").unwrap().len(), 3);

        fs.cd("/").unwrap();
        fs.unlink("locked/f").unwrap();
        fs.rmdir("locked").unwrap();
        assert_eq!(fs.pool.in_use(), 0);
    }
}
