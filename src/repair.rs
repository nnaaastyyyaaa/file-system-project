use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet, VecDeque};

use crate::{
    alloc::alloc_inode,
    bitmap::{BITS_PER_BLOCK, mark_tail_used, set_bit},
    directory::{self, add_entry, lookup, remove_entry, replace_in_entry},
    error::{FsError, Result},
    file_system_check::fsck,
    indirection::{BlockRole, clear_block_ref, walk_blocks},
    inode::{Inode, Type, now_ms},
    inode_table,
    mem::BufferPool,
    raw_device::{BLOCK_SIZE, RawDevice},
    superblock::{ROOT_INODE, Superblock},
};

pub const LOST_FOUND: &str = "lost+found";
const MAX_ROUNDS: usize = 16;

#[derive(Debug, Default)]
pub struct RepairReport {
    pub actions: Vec<String>,
    pub unrepairable: Vec<String>,
    pub remaining: Vec<String>,
}

impl RepairReport {
    pub fn is_clean(&self) -> bool {
        self.unrepairable.is_empty() && self.remaining.is_empty()
    }
}

struct Analysis {
    exists: BTreeSet<u32>,
    reachable: BTreeSet<u32>,
    parent: HashMap<u32, u32>,
    links: HashMap<u32, u32>,
    dangling: Vec<(u32, String)>,
    bad_dots: Vec<(u32, &'static str, u32)>,
    orphans: Vec<u32>,
    orphan_list_broken: bool,
    claims: BTreeMap<u32, Vec<(u32, BlockRole)>>,
    broken_trees: Vec<u32>,
    unreadable_dirs: Vec<u32>,
    root_ok: bool,
}

fn analyze<D: RawDevice>(device: &mut D, sb: &Superblock, pool: &BufferPool) -> Result<Analysis> {
    let mut a = Analysis {
        exists: BTreeSet::new(),
        reachable: BTreeSet::new(),
        parent: HashMap::new(),
        links: HashMap::new(),
        dangling: Vec::new(),
        bad_dots: Vec::new(),
        orphans: Vec::new(),
        orphan_list_broken: false,
        claims: BTreeMap::new(),
        broken_trees: Vec::new(),
        unreadable_dirs: Vec::new(),
        root_ok: false,
    };

    for id in 1..=sb.total_inodes {
        match inode_table::read(id, device, sb, pool) {
            Ok(inode) if inode.inode_type != Type::Free => {
                a.exists.insert(id);
            }
            _ => {}
        }
    }

    let root = inode_table::read(ROOT_INODE, device, sb, pool)?;
    a.root_ok = root.inode_type == Type::Dir;
    if !a.root_ok {
        return Ok(a);
    }

    let mut queue = VecDeque::from([ROOT_INODE]);
    a.reachable.insert(ROOT_INODE);
    a.parent.insert(ROOT_INODE, ROOT_INODE);
    while let Some(dir_id) = queue.pop_front() {
        let mut dir = inode_table::read(dir_id, device, sb, pool)?;
        if dir.inode_type != Type::Dir {
            continue;
        }
        let entries = match directory::list(device, &mut { *sb }, &mut dir, pool) {
            Ok(entries) => entries,
            Err(_) => {
                a.unreadable_dirs.push(dir_id);
                continue;
            }
        };
        let expected_parent = a.parent.get(&dir_id).copied().unwrap_or(ROOT_INODE);
        if !entries.iter().any(|(_, n)| n == ".") {
            a.bad_dots.push((dir_id, ".", dir_id));
        }
        if !entries.iter().any(|(_, n)| n == "..") {
            a.bad_dots.push((dir_id, "..", expected_parent));
        }
        for (target, name) in entries {
            if name == "." {
                *a.links.entry(target).or_insert(0) += 1;
                if target != dir_id {
                    a.bad_dots.push((dir_id, ".", dir_id));
                }
                continue;
            }
            if name == ".." {
                *a.links.entry(target).or_insert(0) += 1;
                if target != expected_parent {
                    a.bad_dots.push((dir_id, "..", expected_parent));
                }
                continue;
            }
            if target == 0 || target > sb.total_inodes || !a.exists.contains(&target) {
                a.dangling.push((dir_id, name));
                continue;
            }
            *a.links.entry(target).or_insert(0) += 1;
            if a.reachable.insert(target) {
                a.parent.insert(target, dir_id);
                queue.push_back(target);
            }
        }
    }

    let mut seen = HashSet::new();
    let mut cur = sb.orphan_head;
    while cur != 0 {
        let valid = cur <= sb.total_inodes && a.exists.contains(&cur) && !a.reachable.contains(&cur) && seen.insert(cur);
        if !valid {
            a.orphan_list_broken = true;
            break;
        }
        a.orphans.push(cur);
        cur = inode_table::read(cur, device, sb, pool)?.orphan_next;
    }

    let area = sb.data_table_start..sb.total_blocks;
    for &id in &a.exists {
        let inode = inode_table::read(id, device, sb, pool)?;
        let mut found = Vec::new();
        match walk_blocks(device, pool, &inode, &area, &mut |block, role| found.push((block, role))) {
            Ok(()) => {
                for (block, role) in found {
                    a.claims.entry(block).or_default().push((id, role));
                }
            }
            Err(_) => a.broken_trees.push(id),
        }
    }
    Ok(a)
}

fn lost_inodes(a: &Analysis) -> BTreeSet<u32> {
    let orphans: BTreeSet<u32> = a.orphans.iter().copied().collect();
    a.exists
        .iter()
        .copied()
        .filter(|id| !a.reachable.contains(id) && !orphans.contains(id))
        .collect()
}

fn fix_structure<D: RawDevice>(device: &mut D, sb: &mut Superblock, pool: &BufferPool, a: &Analysis, report: &mut RepairReport) -> Result<bool> {
    let mut changed = false;

    for &id in &a.broken_trees {
        let mut inode = inode_table::read(id, device, sb, pool)?;
        inode.direct = [0; 12];
        inode.single_indirect = 0;
        inode.double_indirect = 0;
        inode.triple_indirect = 0;
        inode.size = 0;
        inode_table::write(&inode, device, sb, pool)?;
        report.actions.push(format!("inode {id}: дерево блоків пошкоджене, вміст скинуто"));
        changed = true;
    }

    for (dir_id, name) in &a.dangling {
        let mut dir = inode_table::read(*dir_id, device, sb, pool)?;
        remove_entry(device, sb, &mut dir, pool, name)?;
        report.actions.push(format!("директорія {dir_id}: прибрано запис {name:?}, що вказував у нікуди"));
        changed = true;
    }

    for (dir_id, name, correct) in &a.bad_dots {
        let mut dir = inode_table::read(*dir_id, device, sb, pool)?;
        match replace_in_entry(device, sb, &mut dir, pool, name, *correct) {
            Err(FsError::ENOENT) => add_entry(device, sb, &mut dir, pool, *correct, name)?,
            other => other?,
        }
        report.actions.push(format!("директорія {dir_id}: запис {name:?} тепер вказує на {correct}"));
        changed = true;
    }

    let data_end = sb.total_blocks;
    for (&block, claimants) in &a.claims {
        let outside = block < sb.data_table_start || block >= data_end;
        for (n, (owner, role)) in claimants.iter().enumerate() {
            let beyond_size = match role {
                BlockRole::Data(logical) => {
                    let inode = inode_table::read(*owner, device, sb, pool)?;
                    *logical >= inode.size.div_ceil(BLOCK_SIZE as u64)
                }
                BlockRole::Pointer => false,
            };
            let reason = if outside {
                "блок поза областю даних"
            } else if n > 0 {
                "блок належить ще одному inode"
            } else if beyond_size {
                "блок лежить за межею size"
            } else {
                continue;
            };
            let mut inode = inode_table::read(*owner, device, sb, pool)?;
            if clear_block_ref(device, pool, &mut inode, block)? {
                inode_table::write(&inode, device, sb, pool)?;
                report.actions.push(format!("inode {owner}: {reason}, посилання на блок {block} прибрано"));
                changed = true;
            }
        }
    }
    Ok(changed)
}

fn rebuild_bitmaps<D: RawDevice>(device: &mut D, sb: &mut Superblock, pool: &BufferPool, a: &Analysis, report: &mut RepairReport) -> Result<()> {
    let mut rewritten = 0;

    for n in 0..sb.inode_bitmap_blocks {
        let mut buff = pool.take()?;
        let mut fresh = [0u8; BLOCK_SIZE];
        let first_id = n as u64 * BITS_PER_BLOCK as u64 + 1;
        for bit in 0..BITS_PER_BLOCK {
            let id = first_id + bit as u64;
            if id <= sb.total_inodes as u64 && a.exists.contains(&(id as u32)) {
                set_bit(&mut fresh, bit, true);
            }
        }
        let valid_bits = (sb.total_inodes as usize).saturating_sub(n as usize * BITS_PER_BLOCK).min(BITS_PER_BLOCK);
        mark_tail_used(&mut fresh, valid_bits);

        device.read(sb.inode_bitmap_blocks_start + n, &mut buff)?;
        if buff[..] != fresh[..] {
            device.write(sb.inode_bitmap_blocks_start + n, &fresh)?;
            rewritten += 1;
        }
    }

    for n in 0..sb.data_bitmap_blocks {
        let mut buff = pool.take()?;
        let mut fresh = [0u8; BLOCK_SIZE];
        let first = n as u64 * BITS_PER_BLOCK as u64;
        for bit in 0..BITS_PER_BLOCK {
            let index = first + bit as u64;
            if index < sb.data_table_blocks as u64 && a.claims.contains_key(&(sb.data_table_start + index as u32)) {
                set_bit(&mut fresh, bit, true);
            }
        }
        let valid_bits = (sb.data_table_blocks as usize).saturating_sub(n as usize * BITS_PER_BLOCK).min(BITS_PER_BLOCK);
        mark_tail_used(&mut fresh, valid_bits);

        device.read(sb.data_bitmap_blocks_start + n, &mut buff)?;
        if buff[..] != fresh[..] {
            device.write(sb.data_bitmap_blocks_start + n, &fresh)?;
            rewritten += 1;
        }
    }
    if rewritten > 0 {
        report.actions.push(format!("bitmap перебудовано: змінено блоків bitmap {rewritten}"));
    }

    let free_inodes = sb.total_inodes - a.exists.len() as u32;
    let used_blocks = a.claims.keys().filter(|b| **b >= sb.data_table_start && **b < sb.total_blocks).count() as u32;
    let free_blocks = sb.data_table_blocks - used_blocks;
    if sb.free_inodes != free_inodes || sb.free_blocks != free_blocks {
        report.actions.push(format!(
            "лічильники суперблока: free_inodes {} -> {free_inodes}, free_blocks {} -> {free_blocks}",
            sb.free_inodes, sb.free_blocks
        ));
        sb.free_inodes = free_inodes;
        sb.free_blocks = free_blocks;
    }
    write_superblock(device, sb, pool)
}

fn write_superblock<D: RawDevice>(device: &mut D, sb: &Superblock, pool: &BufferPool) -> Result<()> {
    crate::alloc::persist_superblock(device, pool, sb)
}

fn ensure_lost_found<D: RawDevice>(device: &mut D, sb: &mut Superblock, pool: &BufferPool) -> Result<u32> {
    let mut root = inode_table::read(ROOT_INODE, device, sb, pool)?;
    match lookup(device, sb, &mut root, pool, LOST_FOUND) {
        Ok(id) => {
            let inode = inode_table::read(id, device, sb, pool)?;
            if inode.inode_type == Type::Dir {
                Ok(id)
            } else {
                Err(FsError::EEXIST)
            }
        }
        Err(FsError::ENOENT) => {
            let id = alloc_inode(sb, pool, device)?;
            let now = now_ms();
            let mut dir = Inode::empty(id);
            dir.inode_type = Type::Dir;
            dir.mode = 0o700;
            dir.nlink = 2;
            dir.ctime = now;
            dir.mtime = now;
            inode_table::write(&dir, device, sb, pool)?;
            add_entry(device, sb, &mut dir, pool, id, ".")?;
            add_entry(device, sb, &mut dir, pool, ROOT_INODE, "..")?;

            root.nlink += 1;
            inode_table::write(&root, device, sb, pool)?;
            add_entry(device, sb, &mut root, pool, id, LOST_FOUND)?;
            Ok(id)
        }
        Err(e) => Err(e),
    }
}

fn reconnect_lost<D: RawDevice>(device: &mut D, sb: &mut Superblock, pool: &BufferPool, a: &Analysis, report: &mut RepairReport) -> Result<bool> {
    let lost = lost_inodes(a);
    if lost.is_empty() {
        return Ok(false);
    }

    let mut inside_lost = BTreeSet::new();
    for &id in &lost {
        let mut inode = inode_table::read(id, device, sb, pool)?;
        if inode.inode_type == Type::Dir
            && let Ok(entries) = directory::list(device, sb, &mut inode, pool) {
                for (target, name) in entries {
                    if name != "." && name != ".." && lost.contains(&target) && target != id {
                        inside_lost.insert(target);
                    }
                }
            }
    }
    let mut top: Vec<u32> = lost.iter().copied().filter(|id| !inside_lost.contains(id)).collect();
    if top.is_empty() {
        top.push(*lost.iter().next().unwrap());
    }

    let lf = match ensure_lost_found(device, sb, pool) {
        Ok(id) => id,
        Err(e) => {
            report.unrepairable.push(format!("не вдалося підготувати {LOST_FOUND}: {e:?}"));
            return Ok(false);
        }
    };

    let mut changed = false;
    for id in top {
        let mut lf_inode = inode_table::read(lf, device, sb, pool)?;
        let name = format!("#{id}");
        if let Err(e) = add_entry(device, sb, &mut lf_inode, pool, id, &name) {
            report.unrepairable.push(format!("inode {id}: не вдалося підключити до {LOST_FOUND}: {e:?}"));
            continue;
        }
        let mut inode = inode_table::read(id, device, sb, pool)?;
        if inode.inode_type == Type::Dir {
            if let Err(FsError::ENOENT) = lookup(device, sb, &mut inode, pool, ".") {
                add_entry(device, sb, &mut inode, pool, id, ".")?;
            }
            match replace_in_entry(device, sb, &mut inode, pool, "..", lf) {
                Err(FsError::ENOENT) => add_entry(device, sb, &mut inode, pool, lf, "..")?,
                other => other?,
            }
        }
        report.actions.push(format!("inode {id} підключено як {LOST_FOUND}/{name}"));
        changed = true;
    }
    Ok(changed)
}

fn fix_nlinks<D: RawDevice>(device: &mut D, sb: &Superblock, pool: &BufferPool, a: &Analysis, report: &mut RepairReport) -> Result<bool> {
    let mut changed = false;
    for &id in &a.reachable {
        let mut inode = inode_table::read(id, device, sb, pool)?;
        let count = a.links.get(&id).copied().unwrap_or(0);
        if inode.nlink != count {
            report.actions.push(format!("inode {id}: nlink {} -> {count}", inode.nlink));
            inode.nlink = count;
            inode_table::write(&inode, device, sb, pool)?;
            changed = true;
        }
    }
    Ok(changed)
}

fn fix_orphan_list<D: RawDevice>(device: &mut D, sb: &mut Superblock, pool: &BufferPool, a: &Analysis, report: &mut RepairReport) -> Result<bool> {
    if !a.orphan_list_broken {
        return Ok(false);
    }
    match a.orphans.last() {
        None => sb.orphan_head = 0,
        Some(&last) => {
            let mut inode = inode_table::read(last, device, sb, pool)?;
            inode.orphan_next = 0;
            inode_table::write(&inode, device, sb, pool)?;
        }
    }
    write_superblock(device, sb, pool)?;
    report.actions.push("список orphan був пошкоджений і обрізаний".to_string());
    Ok(true)
}

pub fn repair<D: RawDevice>(device: &mut D, sb: &mut Superblock, pool: &BufferPool) -> Result<RepairReport> {
    let mut report = RepairReport::default();

    let mut a = analyze(device, sb, pool)?;
    if !a.root_ok {
        report.unrepairable.push("кореневий inode не є директорією, ремонт неможливий".to_string());
        return Ok(report);
    }

    for _ in 0..MAX_ROUNDS {
        let mut changed = fix_orphan_list(device, sb, pool, &a, &mut report)?;
        changed |= fix_structure(device, sb, pool, &a, &mut report)?;
        if changed {
            a = analyze(device, sb, pool)?;
            continue;
        }

        rebuild_bitmaps(device, sb, pool, &a, &mut report)?;
        if reconnect_lost(device, sb, pool, &a, &mut report)? {
            a = analyze(device, sb, pool)?;
            continue;
        }
        break;
    }

    if fix_nlinks(device, sb, pool, &a, &mut report)? {
        a = analyze(device, sb, pool)?;
    }
    rebuild_bitmaps(device, sb, pool, &a, &mut report)?;

    for name in a.unreadable_dirs.iter() {
        report.unrepairable.push(format!("директорія {name} не читається, її вміст пропущено"));
    }
    report.remaining = fsck(device, sb, pool)?;
    Ok(report)
}
