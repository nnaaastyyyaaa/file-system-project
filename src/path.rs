use crate::{directory::lookup, error::{FsError, Result}, file_io::read_file, inode::{Inode, Type}, inode_table, mem::BufferPool, perm::{CurrentUser, X, check_access}, raw_device::{BLOCK_SIZE, RawDevice}, superblock::{ROOT_INODE, Superblock}};

pub const MAX_SYMLINK_EXPANSIONS: u32 = 40;

fn resolve_start_dir<D: RawDevice>(device: &mut D, pool: &BufferPool, superblock: &mut Superblock, cwd: u32, path: &str) -> Result<Inode> {
    let start_dir =
    if path.starts_with("/"){
         ROOT_INODE
    } else {
         cwd
    };

    let inode = inode_table::read(start_dir, device, superblock, pool)?;

    Ok(inode)
}

fn resolve_path< D: RawDevice>(device: &mut D, pool: &BufferPool, superblock: &mut Superblock, start: Inode, user: &CurrentUser, path: &str, follow_last: bool) -> Result<(Inode, Vec<String>)>{
    let mut components:Vec<String> = path.split('/').map(String::from).collect();
    components.retain(|el| !el.is_empty());

    let len = components.len();
    if len == 0 {
        return Ok((start, components));
    }

    let mut curr_inode = start;
    if curr_inode.inode_type != Type::Dir { 
        return Err(FsError::ENOTDIR);
    }

    let mut links = 0;
    let mut n = 0;

    while components.len() > n {
        if components.len() == n + 1 && !follow_last {
            break;
        }

        if curr_inode.inode_type != Type::Dir {
            return Err(FsError::ENOTDIR);
        }
        check_access(&curr_inode, user, X)?;

        let dir = &components[n];
        let id  = lookup(device, superblock, &mut curr_inode, pool, dir)?;
        let mut next = inode_table::read(id, device, superblock, pool)?;
        if next.inode_type == Type::Symlink {
            links += 1;
            if links > MAX_SYMLINK_EXPANSIONS {
                return Err(FsError::ELOOP);
            }

            let mut buff = [0u8; BLOCK_SIZE];
            let size = next.size as usize;
            if size > BLOCK_SIZE {
                return Err(FsError::CORRUPT);
            }
            let read = read_file(device, pool, superblock, &mut next, 0, &mut buff[0..size])?;
            if read < size as u64 {
                return Err(FsError::CORRUPT);
            }

            let link = String::from_utf8(buff[..size].to_vec()).map_err(|_| FsError::EINVAL)?;
            if link.is_empty() {
                return Err(FsError::EINVAL);
            }

            let link_components:Vec<String> = link.split('/').map(String::from).filter(|el| !el.is_empty()).collect();
            if link.starts_with('/') {
                curr_inode = inode_table::read(ROOT_INODE, device, superblock, pool)?;
            }
            components.splice(0..=n, link_components);
            n = 0;
        }else{
            curr_inode = next;
            n += 1;
        }
    }

    if !follow_last && curr_inode.inode_type != Type::Dir {
        return Err(FsError::ENOTDIR);
    }
    Ok((curr_inode, components))
}

pub fn resolve_parent<D: RawDevice>(device: &mut D, pool: &BufferPool, superblock: &mut Superblock,cwd: u32, user: &CurrentUser, path: &str) -> Result<(String, u32)>{

    let start_dir = resolve_start_dir(device, pool, superblock , cwd, path )?;
    let (current_inode, components) = resolve_path(device, pool, superblock, start_dir, user, path, false)?;

    if components.is_empty() {
        if path.starts_with('/') {
            return Ok((".".to_string(), ROOT_INODE));
        }
        return Err(FsError::EINVAL);
    }

    check_access(&current_inode, user, X)?;
    let file = components[components.len() - 1].clone();
    
    Ok((file, current_inode.id))
}

pub fn resolve_full<D: RawDevice>(device: &mut D, pool: &BufferPool, superblock: &mut Superblock, cwd: u32, user: &CurrentUser, path: &str) -> Result<u32>{
    if path.split('/').all(|c| c.is_empty()) {
        if path.starts_with('/') { 
            return Ok(ROOT_INODE) 
        } else { 
            return Err(FsError::EINVAL) 
        };
    }
    let start_dir = resolve_start_dir(device, pool, superblock , cwd, path )?;
    let (current_inode, _) = resolve_path(device, pool, superblock, start_dir, user, path, true)?;
    if path.ends_with('/') && current_inode.inode_type != Type::Dir {
        return Err(FsError::ENOTDIR);
    }
    Ok(current_inode.id)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{
        alloc::alloc_inode, directory::add_entry, file_io::write_file,
        perm::ROOT_USER, test_utils::setup,
    };

    fn mk_symlink<D: RawDevice>(device: &mut D, pool: &BufferPool, sb: &mut Superblock, parent: u32, name: &str, target: &[u8]) -> u32 {
        let id = alloc_inode(sb, pool, device).unwrap();
        let mut inode = Inode::empty(id);
        inode.inode_type = Type::Symlink;
        inode.nlink = 1;
        inode.mode = 0o777;
        let written = write_file(device, pool, sb, &mut inode, 0, target).unwrap();
        assert_eq!(written, target.len() as u64);
        inode_table::write(&inode, device, sb, pool).unwrap();

        let mut p = inode_table::read(parent, device, sb, pool).unwrap();
        add_entry(device, sb, &mut p, pool, id, name).unwrap();
        id
    }

    fn resolve(d: &mut crate::raw_device::FileDevice, pool: &BufferPool, sb: &mut Superblock, path: &str) -> Result<u32> {
        resolve_full(d, pool, sb, ROOT_INODE, &ROOT_USER, path)
    }


    #[test]
    fn parent_single_component_absolute() {
        let (mut d, pool, mut sb, _t) = setup("rp_single_abs");
        let r = resolve_parent(&mut d, &pool, &mut sb, ROOT_INODE, &ROOT_USER, "/top");
        assert_eq!(r, Ok(("top".to_string(), ROOT_INODE)));
        assert_eq!(pool.in_use(), 0);
    }

    #[test]
    fn parent_nested_absolute() {
        let (mut d, pool, mut sb, t) = setup("rp_nested_abs");
        let r = resolve_parent(&mut d, &pool, &mut sb, ROOT_INODE, &ROOT_USER,  "/a/b/f");
        assert_eq!(r, Ok(("f".to_string(), t.b)));
        assert_eq!(pool.in_use(), 0);
    }

    #[test]
    fn parent_nested_relative_from_cwd() {
        let (mut d, pool, mut sb, t) = setup("rp_nested_rel");
        let r = resolve_parent( &mut d, &pool, &mut sb, t.a, &ROOT_USER, "b/f");
        assert_eq!(r, Ok(("f".to_string(), t.b)));
        assert_eq!(pool.in_use(), 0);
    }

    #[test]
    fn parent_absolute_ignores_cwd() {
        let (mut d, pool, mut sb, t) = setup("rp_abs_ignores_cwd");
        let r = resolve_parent(&mut d, &pool, &mut sb, t.b, &ROOT_USER,  "/top");
        assert_eq!(r, Ok(("top".to_string(), ROOT_INODE)));
        assert_eq!(pool.in_use(), 0);
    }

    #[test]
    fn parent_extra_and_trailing_slashes() {
        let (mut d, pool, mut sb, t) = setup("rp_slashes");
        let r = resolve_parent( &mut d, &pool, &mut sb, ROOT_INODE, &ROOT_USER, "//a///b//");
        assert_eq!(r, Ok(("b".to_string(), t.a)));
        assert_eq!(pool.in_use(), 0);
    }

    #[test]
    fn parent_empty_and_root_works_correctly() {
        let (mut d, pool, mut sb, t) = setup("rp_empty_root");
        assert_eq!(resolve_parent(&mut d, &pool, &mut sb, t.a, &ROOT_USER, ""), Err(FsError::EINVAL));
        assert_eq!(resolve_parent(&mut d, &pool, &mut sb, t.a, &ROOT_USER, "/"), Ok((".".to_string(), ROOT_INODE)));
        assert_eq!(resolve_parent(&mut d, &pool, &mut sb, t.a, &ROOT_USER, "///"), Ok((".".to_string(), ROOT_INODE)));
        assert_eq!(pool.in_use(), 0);
    }

    #[test]
    fn parent_missing_intermediate_is_enoent() {
        let (mut d, pool, mut sb, _t) = setup("rp_missing_mid");
        assert_eq!(
            resolve_parent(&mut d, &pool, &mut sb, ROOT_INODE, &ROOT_USER, "/nope/x"),
            Err(FsError::ENOENT)
        );
        assert_eq!(
            resolve_parent(&mut d, &pool, &mut sb, ROOT_INODE, &ROOT_USER, "/a/nope/x/y"),
            Err(FsError::ENOENT)
        );
        assert_eq!(pool.in_use(), 0);
    }

    #[test]
    fn parent_cwd_is_file_is_enotdir() {
        let (mut d, pool, mut sb, t) = setup("rp_cwd_file");
        assert_eq!(
            resolve_parent(&mut d, &pool, &mut sb, t.top, &ROOT_USER, "x"),
            Err(FsError::ENOTDIR)
        );
        assert_eq!(pool.in_use(), 0);
    }

    #[test]
    fn parent_follows_dotdot() {
        let (mut d, pool, mut sb, t) = setup("rp_dotdot");
        let r = resolve_parent( &mut d, &pool, &mut sb, ROOT_INODE, &ROOT_USER, "/a/b/../g");
        assert_eq!(r, Ok(("g".to_string(), t.a)));
        assert_eq!(pool.in_use(), 0);
    }

    #[test]
    fn parent_follows_dot() {
        let (mut d, pool, mut sb, t) = setup("rp_dot");
        let r = resolve_parent( &mut d, &pool, &mut sb, t.a, &ROOT_USER,  "./b/./f");
        assert_eq!(r, Ok(("f".to_string(), t.b)));
        assert_eq!(pool.in_use(), 0);
    }


    #[test]
    fn full_finds_file_absolute() {
        let (mut d, pool, mut sb, t) = setup("rf_abs");
        assert_eq!(resolve_full(&mut d, &pool, &mut sb, ROOT_INODE, &ROOT_USER, "/a/b/f"), Ok(t.f));
        assert_eq!(resolve_full(&mut d, &pool, &mut sb, ROOT_INODE, &ROOT_USER, "/top"), Ok(t.top));
        assert_eq!(pool.in_use(), 0);
    }

    #[test]
    fn full_finds_file_relative() {
        let (mut d, pool, mut sb, t) = setup("rf_rel");
        assert_eq!(resolve_full(&mut d, &pool, &mut sb, t.a, &ROOT_USER, "g"), Ok(t.g));
        assert_eq!(resolve_full(&mut d, &pool, &mut sb, t.a, &ROOT_USER, "b/f"), Ok(t.f));
        assert_eq!(pool.in_use(), 0);
    }

    #[test]
    fn full_missing_intermediate_is_enoent() {
        let (mut d, pool, mut sb, _t) = setup("rf_missing_mid");
        assert_eq!(
            resolve_full(&mut d, &pool, &mut sb, ROOT_INODE, &ROOT_USER, "/nope/f"),
            Err(FsError::ENOENT)
        );
        assert_eq!(pool.in_use(), 0);
    }

    #[test]
    fn full_file_as_intermediate_is_enotdir() {
        let (mut d, pool, mut sb, _t) = setup("rf_file_mid");
        assert_eq!(
            resolve_full(&mut d, &pool, &mut sb, ROOT_INODE, &ROOT_USER, "/top/x"),
            Err(FsError::ENOTDIR)
        );
        assert_eq!(
            resolve_full(&mut d, &pool, &mut sb, ROOT_INODE, &ROOT_USER, "/a/b/f/x/y"),
            Err(FsError::ENOTDIR)
        );
        assert_eq!(pool.in_use(), 0);
    }

    #[test]
    fn full_directory_return_id() {
        let (mut d, pool, mut sb, t) = setup("rf_dir");
        assert_eq!(
            resolve_full(&mut d, &pool, &mut sb, ROOT_INODE, &ROOT_USER, "/a").unwrap(),
            t.a
        );
        assert_eq!(
            resolve_full(&mut d, &pool, &mut sb, ROOT_INODE, &ROOT_USER, "/a/b/").unwrap(),
            t.b
        );
        assert_eq!(pool.in_use(), 0);
    }

    #[test]
    fn full_empty_and_return_error_root_retun_root_id() {
        let (mut d, pool, mut sb, t) = setup("rf_empty_root");
        assert_eq!(resolve_full(&mut d, &pool, &mut sb, t.a, &ROOT_USER, ""), Err(FsError::EINVAL));
        assert_eq!(resolve_full(&mut d, &pool, &mut sb, t.a, &ROOT_USER, "/").unwrap(), ROOT_INODE);
        assert_eq!(pool.in_use(), 0);
    }

    #[test]
    fn full_cwd_is_file_is_enotdir() {
        let (mut d, pool, mut sb, t) = setup("rf_cwd_file");
        assert_eq!(
            resolve_full(&mut d, &pool, &mut sb, t.top, &ROOT_USER, "x"),
            Err(FsError::ENOTDIR)
        );
        assert_eq!(pool.in_use(), 0);
    }

    #[test]
    fn absolute_symlink_to_file_is_followed() {
        let (mut d, pool, mut sb, t) = setup("rp_sym_abs");
        mk_symlink(&mut d, &pool, &mut sb, ROOT_INODE, "s", b"/a/g");
        assert_eq!(resolve(&mut d, &pool, &mut sb, "/s"), Ok(t.g));
        assert_eq!(pool.in_use(), 0);
    }

    #[test]
    fn relative_symlink_is_resolved_from_its_directory() {
        let (mut d, pool, mut sb, t) = setup("rp_sym_rel");
        mk_symlink(&mut d, &pool, &mut sb, t.a, "rel", b"b/f");
        assert_eq!(resolve(&mut d, &pool, &mut sb, "/a/rel"), Ok(t.f));
        assert_eq!(pool.in_use(), 0);
    }

    #[test]
    fn symlink_to_directory_in_the_middle_of_a_path() {
        let (mut d, pool, mut sb, t) = setup("rp_sym_mid");
        mk_symlink(&mut d, &pool, &mut sb, ROOT_INODE, "s", b"/a");
        assert_eq!(resolve(&mut d, &pool, &mut sb, "/s/b/f"), Ok(t.f));
        assert_eq!(pool.in_use(), 0);
    }

    #[test]
    fn symlink_loop_returns_eloop() {
        let (mut d, pool, mut sb, _t) = setup("rp_sym_loop");
        mk_symlink(&mut d, &pool, &mut sb, ROOT_INODE, "s", b"/s");
        assert_eq!(resolve(&mut d, &pool, &mut sb, "/s"), Err(FsError::ELOOP));
        assert_eq!(pool.in_use(), 0);
    }

    fn chain(d: &mut crate::raw_device::FileDevice, pool: &BufferPool, sb: &mut Superblock, n: usize) {
        for i in 1..=n {
            let target = if i < n { format!("/l{}", i + 1) } else { "/top".to_string() };
            mk_symlink(d, pool, sb, ROOT_INODE, &format!("l{i}"), target.as_bytes());
        }
    }

    #[test]
    fn chain_of_40_symlinks_resolves() {
        let (mut d, pool, mut sb, t) = setup("rp_sym_chain_40");
        chain(&mut d, &pool, &mut sb, 40);
        assert_eq!(resolve(&mut d, &pool, &mut sb, "/l1"), Ok(t.top));
        assert_eq!(pool.in_use(), 0);
    }

    #[test]
    fn chain_of_41_symlinks_returns_eloop() {
        let (mut d, pool, mut sb, _t) = setup("rp_sym_chain_41");
        chain(&mut d, &pool, &mut sb, 41);
        assert_eq!(resolve(&mut d, &pool, &mut sb, "/l1"), Err(FsError::ELOOP));
        assert_eq!(pool.in_use(), 0);
    }

    #[test]
    fn symlink_target_of_exactly_one_block_is_accepted() {
        let (mut d, pool, mut sb, t) = setup("rp_sym_one_block");
        let mut target = vec![b'/'; BLOCK_SIZE - 3];
        target.extend_from_slice(b"top");
        assert_eq!(target.len(), BLOCK_SIZE);
        mk_symlink(&mut d, &pool, &mut sb, ROOT_INODE, "s", &target);
        assert_eq!(resolve(&mut d, &pool, &mut sb, "/s"), Ok(t.top));
        assert_eq!(pool.in_use(), 0);
    }

    #[test]
    fn symlink_target_larger_than_one_block_is_corrupt() {
        let (mut d, pool, mut sb, _t) = setup("rp_sym_too_big");
        let target = vec![b'/'; BLOCK_SIZE + 1];
        mk_symlink(&mut d, &pool, &mut sb, ROOT_INODE, "s", &target);
        assert_eq!(resolve(&mut d, &pool, &mut sb, "/s"), Err(FsError::CORRUPT));
        assert_eq!(pool.in_use(), 0);
    }
}