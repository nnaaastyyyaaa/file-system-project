
use crate::error::{FsError, Result};

pub fn check_not_into_descendant(
    moved: u32,
    new_parent: u32,
    root: u32,
    max_steps: u32,
    mut parent_of: impl FnMut(u32) -> Result<u32>,
) -> Result<()> {
    let mut cur = new_parent;
    let mut steps = 0u32;
    loop {
        if cur == moved {
            return Err(FsError::EINVAL);
        }
        if cur == root {
            return Ok(());
        }
        steps += 1;
        if steps > max_steps {
            return Err(FsError::CORRUPT);
        }
        cur = parent_of(cur)?;
    }
}

pub fn check_victim(moved_is_dir: bool, victim_is_dir: bool, victim_is_cwd: bool, victim_is_empty: bool) -> Result<()> {
    if moved_is_dir && !victim_is_dir {
        return Err(FsError::ENOTDIR);
    }
    if !moved_is_dir && victim_is_dir {
        return Err(FsError::EISDIR);
    }
    if victim_is_dir && victim_is_cwd {
        return Err(FsError::EINVAL);
    }
    if victim_is_dir && !victim_is_empty {
        return Err(FsError::ENOTEMPTY);
    }
    Ok(())
}

pub fn parent_nlink_changes(old_parent: u32, new_parent: u32, moved_is_dir: bool, victim_is_dir: bool) -> Vec<(u32, i32)> {
    let mut changes = Vec::new();
    if moved_is_dir && old_parent != new_parent {
        changes.push((old_parent, -1));
        changes.push((new_parent, 1));
    }
    if victim_is_dir {
        changes.push((new_parent, -1));
    }
    changes
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::HashMap;

    fn chain() -> HashMap<u32, u32> {
        HashMap::from([(2, 1), (3, 2), (4, 3)])
    }

    fn up(tree: &HashMap<u32, u32>) -> impl FnMut(u32) -> Result<u32> + '_ {
        |id| tree.get(&id).copied().ok_or(FsError::ENOENT)
    }

    #[test]
    fn moving_into_an_unrelated_directory_is_allowed() {
        let mut tree = chain();
        tree.insert(5, 1);
        assert_eq!(check_not_into_descendant(5, 4, 1, 10, up(&tree)), Ok(()));
        assert_eq!(check_not_into_descendant(4, 1, 1, 10, up(&tree)), Ok(()));
    }

    #[test]
    fn moving_into_itself_or_a_descendant_is_einval() {
        let tree = chain();
        assert_eq!(check_not_into_descendant(2, 2, 1, 10, up(&tree)), Err(FsError::EINVAL));
        assert_eq!(check_not_into_descendant(2, 4, 1, 10, up(&tree)), Err(FsError::EINVAL));
        assert_eq!(check_not_into_descendant(3, 4, 1, 10, up(&tree)), Err(FsError::EINVAL));
    }

    #[test]
    fn a_cycle_of_dotdot_is_corrupt_not_a_hang() {
        let tree = HashMap::from([(2, 3), (3, 2)]);
        assert_eq!(check_not_into_descendant(9, 2, 1, 10, up(&tree)), Err(FsError::CORRUPT));
    }

    #[test]
    fn a_chain_of_exactly_max_steps_reaches_the_root() {
        let tree = chain();
        assert_eq!(check_not_into_descendant(9, 4, 1, 3, up(&tree)), Ok(()));
        assert_eq!(check_not_into_descendant(9, 4, 1, 2, up(&tree)), Err(FsError::CORRUPT));
    }

    #[test]
    fn an_error_while_walking_up_is_passed_on() {
        let tree = HashMap::from([(4, 3)]);
        assert_eq!(check_not_into_descendant(9, 4, 1, 10, up(&tree)), Err(FsError::ENOENT));
    }

    #[test]
    fn victim_rules() {
        assert_eq!(check_victim(false, false, false, true), Ok(()), "file over file");
        assert_eq!(check_victim(true, true, false, true), Ok(()), "dir over empty dir");
        assert_eq!(check_victim(true, false, false, true), Err(FsError::ENOTDIR));
        assert_eq!(check_victim(false, true, false, true), Err(FsError::EISDIR));
        assert_eq!(check_victim(true, true, true, true), Err(FsError::EINVAL), "victim is the cwd");
        assert_eq!(check_victim(true, true, false, false), Err(FsError::ENOTEMPTY));
        assert_eq!(check_victim(false, true, true, false), Err(FsError::EISDIR));
        assert_eq!(check_victim(true, true, true, false), Err(FsError::EINVAL));
    }

    #[test]
    fn nlink_changes_of_the_parents() {
        assert_eq!(parent_nlink_changes(1, 1, false, false), vec![], "file renamed in one dir");
        assert_eq!(parent_nlink_changes(1, 2, false, false), vec![], "file moved");
        assert_eq!(parent_nlink_changes(1, 1, true, false), vec![], "dir renamed in one dir");
        assert_eq!(parent_nlink_changes(1, 2, true, false), vec![(1, -1), (2, 1)], "dir moved");
        assert_eq!(parent_nlink_changes(1, 1, true, true), vec![(1, -1)], "dir replaces dir in one parent");
        assert_eq!(parent_nlink_changes(1, 2, true, true), vec![(1, -1), (2, 1), (2, -1)], "dir replaces dir in another parent");
    }
}
