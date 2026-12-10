use crate::{codec::{get_u32, get_u64, put_u32, put_u64}, error::{FsError, Result}, mem::BufferPool, raw_device::{Block, BLOCK_SIZE, RawDevice}};

pub const MAX_TX_BLOCKS: usize = 16;

pub const JOURNAL_MAGIC: u32 = 0x4A52_4E4C;
pub const COMMIT_MAGIC: u32 = 0x434D_4954;
pub const COMMIT_FLAG: u32 = 1;
pub const JSB_MAGIC: u32 = 0x4A53_4231;

pub const RING_FIRST_SLOT: u32 = 1;
pub const MIN_JOURNAL_BLOCKS: u32 = RING_FIRST_SLOT + MAX_TX_BLOCKS as u32 + 2;

pub const H_MAGIC: usize = 0;
pub const H_TX_ID: usize = 4;
pub const H_BLOCK_COUNT: usize = 12;
pub const H_TARGETS: usize = 16;
pub const H_TARGET_SIZE: usize = 4;

pub const C_MAGIC: usize = 0;
pub const C_TX_ID: usize = 4;
pub const C_CHECKSUM: usize = 12;
pub const C_FLAG: usize = 20;

pub const J_MAGIC: usize = 0;
pub const J_HEAD_SEQ: usize = 4;
pub const J_HEAD_POS: usize = 12;
pub const J_CHECKSUM: usize = 16;

pub fn header_block(journal_start: u32) -> u32 {
    journal_start + RING_FIRST_SLOT
}

pub fn image_block(journal_start: u32, i: usize) -> u32 {
    debug_assert!(i < MAX_TX_BLOCKS);
    journal_start + RING_FIRST_SLOT + 1 + i as u32
}

pub fn commit_block(journal_start: u32, count: usize) -> u32 {
    journal_start + RING_FIRST_SLOT + 1 + count as u32
}

const FNV_OFFSET_BASIS: u64 = 0xcbf2_9ce4_8422_2325;
const FNV_PRIME: u64 = 0x0000_0100_0000_01b3;

pub fn fnv_init() -> u64 {
    FNV_OFFSET_BASIS
}

pub fn fnv_update(mut state: u64, bytes: &[u8]) -> u64 {
    for &b in bytes {
        state ^= b as u64;
        state = state.wrapping_mul(FNV_PRIME);
    }
    state
}
pub fn encode_journal_superblock(head_seq: u64, head_pos: u32) -> Block {
    let mut buff = [0u8; BLOCK_SIZE];
    put_u32(&mut buff[..], J_MAGIC, JSB_MAGIC);
    put_u64(&mut buff[..], J_HEAD_SEQ, head_seq);
    put_u32(&mut buff[..], J_HEAD_POS, head_pos);
    let sum = fnv_update(fnv_init(), &buff[..J_CHECKSUM]);
    put_u64(&mut buff[..], J_CHECKSUM, sum);
    buff
}

pub struct Journal<D: RawDevice> {
    pub inner: D,
    pub journal_start: u32,
    pub journal_blocks: u32,
    pub active: bool,
    pub targets: [u32; MAX_TX_BLOCKS],
    pub images: Vec<Box<Block>>,
    pub count: usize,
    pub poisoned: bool,
    pub tx_id: u64,
    pub head_pos: u32,
    pub head_seq: u64,
    pub tail_pos: u32,
    pub used: u32,
    pending: Vec<(u32, u32)>,
}

impl<D: RawDevice> Journal<D> {
    pub fn new(mut inner: D, journal_start: u32, journal_blocks: u32, pool: &BufferPool) -> Result<Self> {
        if journal_blocks < MIN_JOURNAL_BLOCKS {
            return Err(FsError::EINVAL);
        }
        let images = pool.take_tx_images()?;
        let ring_len = journal_blocks - RING_FIRST_SLOT;

        let mut buff = [0u8; BLOCK_SIZE];
        inner.read(journal_start, &mut buff)?;
        let jsb_ok = get_u32(&buff[..], J_MAGIC) == JSB_MAGIC
            && get_u64(&buff[..], J_CHECKSUM) == fnv_update(fnv_init(), &buff[..J_CHECKSUM])
            && get_u32(&buff[..], J_HEAD_POS) < ring_len;
        let (head_seq, head_pos) = if jsb_ok {
            (get_u64(&buff[..], J_HEAD_SEQ), get_u32(&buff[..], J_HEAD_POS))
        } else if buff.iter().all(|&b| b == 0) {
            (1, 0)
        } else {
            return Err(FsError::CORRUPT);
        };

        Ok(Self {
            inner,
            journal_start,
            journal_blocks,
            active: false,
            targets: [0; MAX_TX_BLOCKS],
            images,
            count: 0,
            poisoned: false,
            tx_id: head_seq,
            head_pos,
            head_seq,
            tail_pos: head_pos,
            used: 0,
            pending: Vec::with_capacity(ring_len as usize),
        })
    }

    fn ring_len(&self) -> u32 {
        self.journal_blocks - RING_FIRST_SLOT
    }

    fn ring_slot(&self, pos: u32) -> u32 {
        self.journal_start + RING_FIRST_SLOT + pos % self.ring_len()
    }

    fn find(&self, n: u32) -> Option<usize> {
        self.targets[..self.count].iter().position(|&t| t == n)
    }

    fn find_pending(&self, n: u32) -> Option<usize> {
        self.pending.iter().position(|&(block, _)| block == n)
    }

    fn in_journal_zone(&self, n: u32) -> bool {
        n >= self.journal_start && n - self.journal_start < self.journal_blocks
    }


    pub fn pending_blocks(&self) -> usize {
        self.pending.len()
    }

    pub fn begin(&mut self) -> Result<()> {
        if self.poisoned {
            return Err(FsError::EROFS);
        }

        if self.active {
            return Err(FsError::TXACTIVE);
        }
        self.count = 0;
        self.active = true;
        Ok(())
    }

    pub fn abort(&mut self) -> Result<()> {
        if !self.active {
            return Err(FsError::NOTX);
        }
        self.count = 0;
        self.active = false;
        Ok(())
    }

    fn write_jsb(&mut self) -> Result<()> {
        let buff = encode_journal_superblock(self.head_seq, self.head_pos);
        self.inner.write(self.journal_start, &buff)?;
        self.inner.sync()
    }

    pub fn checkpoint(&mut self) -> Result<()> {
        if self.poisoned {
            return Err(FsError::EROFS);
        }
        if self.pending.is_empty() && self.used == 0 {
            return Ok(());
        }

        let res = (|| -> Result<()> {
            let mut buff = [0u8; BLOCK_SIZE];
            for k in 0..self.pending.len() {
                let (block, pos) = self.pending[k];
                let slot = self.ring_slot(pos);
                self.inner.read(slot, &mut buff)?;
                self.inner.write(block, &buff)?;
            }
            self.inner.sync()?;

            self.head_pos = self.tail_pos;
            self.head_seq = self.tx_id;
            self.write_jsb()
        })();

        match res {
            Ok(()) => {
                self.pending.clear();
                self.used = 0;
                Ok(())
            }
            Err(e) => {
                self.poisoned = true;
                Err(e)
            }
        }
    }

    fn write_body(&mut self, pool: &BufferPool) -> Result<u64> {
        let pos = self.tail_pos;
        let mut header = pool.take()?;
        header.fill(0);
        put_u32(&mut header[..], H_MAGIC, JOURNAL_MAGIC);
        put_u64(&mut header[..], H_TX_ID, self.tx_id);
        put_u32(&mut header[..], H_BLOCK_COUNT, self.count as u32);
        for i in 0..self.count {
            put_u32(&mut header[..], H_TARGETS + i * H_TARGET_SIZE, self.targets[i]);
        }
        self.inner.write(self.ring_slot(pos), &header)?;
        let mut sum = fnv_update(fnv_init(), &header[..]);
        drop(header);

        for i in 0..self.count {
            self.inner.write(self.ring_slot(pos + 1 + i as u32), &self.images[i])?;
            sum = fnv_update(sum, &self.images[i][..]);
        }
        self.inner.sync()?;
        Ok(sum)
    }

    fn write_commit_record(&mut self, pool: &BufferPool, sum: u64) -> Result<()> {
        let mut commit = pool.take()?;
        commit.fill(0);
        put_u32(&mut commit[..], C_MAGIC, COMMIT_MAGIC);
        put_u64(&mut commit[..], C_TX_ID, self.tx_id);
        put_u64(&mut commit[..], C_CHECKSUM, sum);
        put_u32(&mut commit[..], C_FLAG, COMMIT_FLAG);
        self.inner.write(self.ring_slot(self.tail_pos + 1 + self.count as u32), &commit)?;
        drop(commit);
        self.inner.sync()
    }

    fn note_committed(&mut self) {
        for i in 0..self.count {
            let pos = (self.tail_pos + 1 + i as u32) % self.ring_len();
            match self.find_pending(self.targets[i]) {
                Some(k) => self.pending[k].1 = pos,
                None => self.pending.push((self.targets[i], pos)),
            }
        }
        let len = self.count as u32 + 2;
        self.tail_pos = (self.tail_pos + len) % self.ring_len();
        self.used += len;
        self.tx_id += 1;
    }

    pub fn write_log(&mut self, pool: &BufferPool) -> Result<()> {
        if self.used + self.count as u32 + 2 > self.ring_len() {
            self.checkpoint()?;
        }
        let sum = self.write_body(pool)?;
        self.write_commit_record(pool, sum)?;
        self.note_committed();
        Ok(())
    }

    pub fn commit(&mut self, pool: &BufferPool) -> Result<()> {
        if !self.active {
            return Err(FsError::NOTX);
        }
        if self.count == 0 {
            self.active = false;
            return Ok(());
        }

        if self.used + self.count as u32 + 2 > self.ring_len()
            && let Err(e) = self.checkpoint() {
                self.count = 0;
                self.active = false;
                return Err(e);
            }

        let sum = match self.write_body(pool) {
            Ok(s) => s,
            Err(e) => {
                self.count = 0;
                self.active = false;
                return Err(e);
            }
        };

        let res = self.write_commit_record(pool, sum);
        if res.is_ok() {
            self.note_committed();
        } else {
            self.poisoned = true;
        }
        self.count = 0;
        self.active = false;
        res
    }

    pub fn safe_point(&mut self, pool: &BufferPool) -> Result<()> {
        if !self.active {
            return Err(FsError::NOTX);
        }
        self.commit(pool)?;
        self.begin()
    }

    fn read_record(&mut self, pool: &BufferPool, pos: u32, seq: u64) -> Result<Option<(usize, [u32; MAX_TX_BLOCKS])>> {
        let mut header = pool.take()?;
        self.inner.read(self.ring_slot(pos), &mut header)?;
        if get_u32(&header[..], H_MAGIC) != JOURNAL_MAGIC || get_u64(&header[..], H_TX_ID) != seq {
            return Ok(None);
        }
        let count = get_u32(&header[..], H_BLOCK_COUNT) as usize;
        if count == 0 || count > MAX_TX_BLOCKS {
            return Ok(None);
        }

        let mut commit = pool.take()?;
        self.inner.read(self.ring_slot(pos + 1 + count as u32), &mut commit)?;
        let committed = get_u32(&commit[..], C_MAGIC) == COMMIT_MAGIC
            && get_u32(&commit[..], C_FLAG) == COMMIT_FLAG
            && get_u64(&commit[..], C_TX_ID) == seq;
        if !committed {
            return Ok(None);
        }
        let commit_sum = get_u64(&commit[..], C_CHECKSUM);
        drop(commit);

        let mut sum = fnv_update(fnv_init(), &header[..]);
        let mut img = pool.take()?;
        for i in 0..count {
            self.inner.read(self.ring_slot(pos + 1 + i as u32), &mut img)?;
            sum = fnv_update(sum, &img[..]);
        }
        drop(img);
        if sum != commit_sum {
            return Ok(None);
        }

        let mut targets = [0u32; MAX_TX_BLOCKS];
        for (i, slot) in targets.iter_mut().enumerate().take(count) {
            let t = get_u32(&header[..], H_TARGETS + i * H_TARGET_SIZE);
            if t >= self.inner.total_blocks() || self.in_journal_zone(t) {
                return Err(FsError::CORRUPT);
            }
            *slot = t;
        }
        Ok(Some((count, targets)))
    }

    pub fn replay(&mut self, pool: &BufferPool) -> Result<bool> {
        if self.active {
            return Err(FsError::TXACTIVE);
        }

        let ring = self.ring_len();
        let mut pos = self.head_pos;
        let mut seq = self.head_seq;
        let mut applied = false;

        for _ in 0..=ring / 2 {
            let Some((count, targets)) = self.read_record(pool, pos, seq)? else {
                break;
            };
            let mut img = pool.take()?;
            for (i, &target) in targets.iter().enumerate().take(count) {
                self.inner.read(self.ring_slot(pos + 1 + i as u32), &mut img)?;
                self.inner.write(target, &img)?;
            }
            drop(img);
            applied = true;
            pos = (pos + count as u32 + 2) % ring;
            seq += 1;
        }

        if applied {
            self.inner.sync()?;
            self.head_pos = pos;
            self.head_seq = seq;
            self.write_jsb()?;
        }
        self.tail_pos = self.head_pos;
        self.tx_id = self.head_seq;
        self.used = 0;
        self.pending.clear();
        Ok(applied)
    }
}

impl<D: RawDevice> RawDevice for Journal<D> {
    fn read(&mut self, n: u32, buff: &mut Block) -> Result<()> {
        if self.active
            && let Some(i) = self.find(n) {
                buff.copy_from_slice(&self.images[i][..]);
                return Ok(());
            }
        if let Some(k) = self.find_pending(n) {
            let slot = self.ring_slot(self.pending[k].1);
            return self.inner.read(slot, buff);
        }
        self.inner.read(n, buff)
    }

    fn write(&mut self, n: u32, buff: &Block) -> Result<()> {
        if self.poisoned {
            return Err(FsError::EROFS);
        }
        if self.in_journal_zone(n) {
            return Err(FsError::EINVAL);
        }
        if !self.active {
            self.checkpoint()?;
            return self.inner.write(n, buff);
        }
        if let Some(i) = self.find(n) {
            self.images[i].copy_from_slice(buff);
            return Ok(());
        }
        if self.count == MAX_TX_BLOCKS {
            return Err(FsError::TXFULL);
        }
        self.targets[self.count] = n;
        self.images[self.count].copy_from_slice(buff);
        self.count += 1;
        Ok(())
    }

    fn write_data(&mut self, n: u32, buff: &Block) -> Result<()> {
        if self.poisoned {
            return Err(FsError::EROFS);
        }
        if self.in_journal_zone(n) {
            return Err(FsError::EINVAL);
        }
        if self.find_pending(n).is_some() {
            self.checkpoint()?;
        }
        self.inner.write(n, buff)
    }

    fn sync(&mut self) -> Result<()> {
        self.inner.sync()
    }

    fn total_blocks(&self) -> u32 {
        self.inner.total_blocks()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{fs::Fs, test_utils::{FaultyDevice, MIB, assert_clean, filled, mem_image, new_pool, read_raw}};

    #[test]
    fn empty_input_gives_initial_value() {
        assert_eq!(fnv_update(fnv_init(), &[]), FNV_OFFSET_BASIS);
    }

    #[test]
    fn known_vectors() {
        assert_eq!(fnv_update(fnv_init(), b"a"), 0xaf63_dc4c_8601_ec8c);
        assert_eq!(fnv_update(fnv_init(), b"foobar"), 0x8594_4171_f739_67e8);
    }

    #[test]
    fn chunked_equals_concatenated() {
        let data: Vec<u8> = (0..=255u8).collect();
        let whole = fnv_update(fnv_init(), &data);

        let (a, b) = data.split_at(100);
        let parts = fnv_update(fnv_update(fnv_init(), a), b);
        assert_eq!(whole, parts);
    }

    #[test]
    fn one_byte_change_changes_sum() {
        let mut data = vec![7u8; 4096];
        let before = fnv_update(fnv_init(), &data);
        data[2000] ^= 1;
        assert_ne!(before, fnv_update(fnv_init(), &data));
    }

    #[test]
    fn order_matters() {
        let ab = fnv_update(fnv_update(fnv_init(), b"A"), b"B");
        let ba = fnv_update(fnv_update(fnv_init(), b"B"), b"A");
        assert_ne!(ab, ba);
    }

    #[test]
    fn journal_map_has_no_overlaps() {
        let js = 1;
        assert_eq!(header_block(js), 2);
        assert_eq!(image_block(js, 0), 3);
        assert_eq!(image_block(js, MAX_TX_BLOCKS - 1), 18);
        assert_eq!(commit_block(js, 3), 6);
        assert_eq!(MIN_JOURNAL_BLOCKS, 1 + 16 + 2);
    }

    #[test]
    fn too_small_zone_is_rejected() {
        let (img, _pool, sb) = mem_image(4 * MIB);
        assert_eq!(Journal::new(img, sb.journal_start, MIN_JOURNAL_BLOCKS - 1, &BufferPool::new()).err(), Some(FsError::EINVAL));
    }

    fn commit_values<D: RawDevice>(j: &mut Journal<D>, pool: &BufferPool, writes: &[(u32, u8)]) {
        j.begin().unwrap();
        for (block, value) in writes {
            j.write(*block, &filled(*value)).unwrap();
        }
        j.commit(pool).unwrap();
    }

    #[test]
    fn commit_is_durable_in_log_and_applied_only_by_checkpoint() {
        let (img, pool, sb) = mem_image(4 * MIB);
        let base = sb.data_table_start + 10;
        let mut j = Journal::new(img, sb.journal_start, sb.journal_blocks, &BufferPool::new()).unwrap();
        commit_values(&mut j, &pool, &[(base, 1), (base + 1, 2), (base + 2, 3)]);

        assert!(!j.active);
        assert_eq!(j.tx_id, 2);
        assert_eq!(j.pending_blocks(), 3);
        assert_eq!(j.used, 5);
        for k in 0..3u32 {
            assert_eq!(read_raw(&mut j, base + k), filled(k as u8 + 1), "читання бачить журнал");
            assert_eq!(read_raw(&mut j.inner, base + k), filled(0), "на диску ще старе");
        }

        j.checkpoint().unwrap();
        for k in 0..3u32 {
            assert_eq!(read_raw(&mut j.inner, base + k), filled(k as u8 + 1));
        }
        assert_eq!((j.pending_blocks(), j.used, j.head_seq, j.head_pos), (0, 0, 2, 5));
        assert_eq!(pool.in_use(), 0);
    }

    #[test]
    fn checkpoint_writes_each_block_once_with_the_latest_image() {
        let (img, pool, sb) = mem_image(4 * MIB);
        let base = sb.data_table_start + 10;
        let mut j = Journal::new(FaultyDevice::new(img), sb.journal_start, sb.journal_blocks, &BufferPool::new()).unwrap();
        for round in 1..=5u8 {
            commit_values(&mut j, &pool, &[(base, round), (base + 1, round * 10)]);
        }
        assert_eq!(j.pending_blocks(), 2);

        let before = j.inner.writes_done;
        j.checkpoint().unwrap();
        assert_eq!(j.inner.writes_done - before, 2 + 1, "2 блоки + суперблок журналу");
        assert_eq!(read_raw(&mut j.inner, base), filled(5));
        assert_eq!(read_raw(&mut j.inner, base + 1), filled(50));
    }

    #[test]
    fn checkpoint_without_pending_writes_nothing() {
        let (img, _pool, sb) = mem_image(4 * MIB);
        let mut j = Journal::new(FaultyDevice::new(img), sb.journal_start, sb.journal_blocks, &BufferPool::new()).unwrap();
        j.checkpoint().unwrap();
        assert_eq!(j.inner.writes_done, 0);
    }

    #[test]
    fn several_transactions_are_replayed_in_order() {
        let (img, pool, sb) = mem_image(4 * MIB);
        let base = sb.data_table_start + 10;
        let mut j = Journal::new(img, sb.journal_start, sb.journal_blocks, &BufferPool::new()).unwrap();
        commit_values(&mut j, &pool, &[(base, 1), (base + 1, 1)]);
        commit_values(&mut j, &pool, &[(base, 2)]);
        commit_values(&mut j, &pool, &[(base, 3), (base + 2, 3)]);

        let mut j2 = Journal::new(j.inner, sb.journal_start, sb.journal_blocks, &BufferPool::new()).unwrap();
        assert_eq!(j2.replay(&pool), Ok(true));
        assert_eq!(read_raw(&mut j2.inner, base), filled(3));
        assert_eq!(read_raw(&mut j2.inner, base + 1), filled(1));
        assert_eq!(read_raw(&mut j2.inner, base + 2), filled(3));
        assert_eq!(j2.tx_id, 4);
        assert_eq!(j2.replay(&pool), Ok(false));
    }

    #[test]
    fn replay_stops_at_the_first_broken_record() {
        let (img, pool, sb) = mem_image(4 * MIB);
        let base = sb.data_table_start + 10;
        let mut j = Journal::new(img, sb.journal_start, sb.journal_blocks, &BufferPool::new()).unwrap();
        commit_values(&mut j, &pool, &[(base, 1)]);
        commit_values(&mut j, &pool, &[(base + 1, 2)]);
        commit_values(&mut j, &pool, &[(base + 2, 3)]);
        j.inner.write(commit_block(sb.journal_start, 1) + 3, &filled(0)).unwrap();

        let mut j2 = Journal::new(j.inner, sb.journal_start, sb.journal_blocks, &BufferPool::new()).unwrap();
        assert_eq!(j2.replay(&pool), Ok(true));
        assert_eq!(read_raw(&mut j2.inner, base), filled(1));
        assert_eq!(read_raw(&mut j2.inner, base + 1), filled(0));
        assert_eq!(read_raw(&mut j2.inner, base + 2), filled(0), "третій запис не застосовується після розриву");
        assert_eq!(j2.tx_id, 2);
    }

    #[test]
    fn ring_wraps_and_checkpoints_when_full() {
        let (img, pool, sb) = mem_image(4 * MIB);
        let base = sb.data_table_start + 10;
        let mut j = Journal::new(img, sb.journal_start, sb.journal_blocks, &BufferPool::new()).unwrap();
        let mut expected = std::collections::HashMap::new();
        let mut checkpoints_seen = 0;
        let mut last_head = j.head_seq;

        for round in 0..60u32 {
            let writes: Vec<(u32, u8)> = (0..MAX_TX_BLOCKS as u32)
                .map(|k| (base + (round * 5 + k) % 40, (round % 250) as u8 + 1))
                .collect();
            let mut unique = std::collections::HashMap::new();
            for (b, v) in &writes {
                unique.insert(*b, *v);
            }
            let writes: Vec<(u32, u8)> = unique.into_iter().collect();
            commit_values(&mut j, &pool, &writes);
            for (b, v) in writes {
                expected.insert(b, v);
            }
            if j.head_seq != last_head {
                checkpoints_seen += 1;
                last_head = j.head_seq;
            }
            assert!(j.used <= j.journal_blocks - RING_FIRST_SLOT);
            for (b, v) in &expected {
                assert_eq!(read_raw(&mut j, *b), filled(*v), "round {round} block {b}");
            }
        }
        assert!(checkpoints_seen >= 3, "кільце мало заповнюватися кілька разів");

        let mut j2 = Journal::new(j.inner, sb.journal_start, sb.journal_blocks, &BufferPool::new()).unwrap();
        j2.replay(&pool).unwrap();
        for (b, v) in &expected {
            assert_eq!(read_raw(&mut j2.inner, *b), filled(*v), "після replay block {b}");
        }
        assert_eq!(pool.in_use(), 0);
    }

    #[test]
    fn records_of_an_earlier_lap_are_not_replayed() {
        const BLOCKS: u32 = 15;
        let (img, pool, sb) = mem_image(4 * MIB);
        let base = sb.data_table_start + 10;
        let mut j = Journal::new(img, sb.journal_start, sb.journal_blocks, &BufferPool::new()).unwrap();
        assert_eq!(j.ring_len() % (BLOCKS + 2), 0, "записи мають рівно заповнювати кільце");
        for round in 0..40u8 {
            let writes: Vec<(u32, u8)> = (0..BLOCKS).map(|k| (base + k, round + 1)).collect();
            commit_values(&mut j, &pool, &writes);
        }
        j.checkpoint().unwrap();
        assert_eq!(j.pending_blocks(), 0);
        for k in 0..BLOCKS {
            j.inner.write(base + k, &filled(0xEE)).unwrap();
        }
        let mut j2 = Journal::new(j.inner, sb.journal_start, sb.journal_blocks, &BufferPool::new()).unwrap();
        assert_eq!(j2.replay(&pool), Ok(false));
        for k in 0..BLOCKS {
            assert_eq!(read_raw(&mut j2.inner, base + k), filled(0xEE));
        }
    }

    #[test]
    fn direct_write_flushes_pending_log_first() {
        let (img, pool, sb) = mem_image(4 * MIB);
        let base = sb.data_table_start + 10;
        let mut j = Journal::new(img, sb.journal_start, sb.journal_blocks, &BufferPool::new()).unwrap();
        commit_values(&mut j, &pool, &[(base, 1)]);
        j.write(base + 1, &filled(2)).unwrap();

        assert_eq!(j.pending_blocks(), 0);
        assert_eq!(read_raw(&mut j.inner, base), filled(1));
        assert_eq!(read_raw(&mut j.inner, base + 1), filled(2));
    }

    #[test]
    fn write_data_over_a_block_with_pending_image_is_not_overwritten_by_replay() {
        let (img, pool, sb) = mem_image(4 * MIB);
        let t = sb.data_table_start + 4;
        let mut j = Journal::new(img, sb.journal_start, sb.journal_blocks, &BufferPool::new()).unwrap();
        commit_values(&mut j, &pool, &[(t, 7)]);
        j.write_data(t, &filled(9)).unwrap();
        assert_eq!(read_raw(&mut j, t), filled(9));

        let mut j2 = Journal::new(j.inner, sb.journal_start, sb.journal_blocks, &BufferPool::new()).unwrap();
        j2.replay(&pool).unwrap();
        assert_eq!(read_raw(&mut j2.inner, t), filled(9), "старий образ метаданих не має воскреснути");
    }

    #[test]
    fn corrupt_journal_superblock_is_corrupt() {
        let (img, pool, sb) = mem_image(4 * MIB);
        let mut j = Journal::new(img, sb.journal_start, sb.journal_blocks, &BufferPool::new()).unwrap();
        commit_values(&mut j, &pool, &[(sb.data_table_start, 1)]);
        j.checkpoint().unwrap();
        assert_eq!(j.head_seq, 2);

        let mut garbage = read_raw(&mut j.inner, sb.journal_start);
        garbage[3] ^= 0xFF;
        j.inner.write(sb.journal_start, &garbage).unwrap();
        let res = Journal::new(j.inner, sb.journal_start, sb.journal_blocks, &BufferPool::new()).map(|_| ());
        assert_eq!(res, Err(FsError::CORRUPT));
    }

    #[test]
    fn mkfs_writes_a_valid_journal_superblock_of_an_empty_ring() {
        let (mut img, _pool, sb) = mem_image(4 * MIB);
        assert_eq!(read_raw(&mut img, sb.journal_start), encode_journal_superblock(1, 0));
        let j = Journal::new(img, sb.journal_start, sb.journal_blocks, &BufferPool::new()).unwrap();
        assert_eq!((j.head_seq, j.head_pos), (1, 0));
    }

    #[test]
    fn all_zero_journal_superblock_of_an_older_image_is_an_empty_ring() {
        let (mut img, _pool, sb) = mem_image(4 * MIB);
        img.write(sb.journal_start, &[0u8; BLOCK_SIZE]).unwrap();
        let j = Journal::new(img, sb.journal_start, sb.journal_blocks, &BufferPool::new()).unwrap();
        assert_eq!((j.head_seq, j.head_pos), (1, 0));
    }

    #[test]
    fn replay_rejects_corrupted_image() {
        let (img, pool, sb) = mem_image(4 * MIB);
        let t = sb.data_table_start + 3;
        let mut j = Journal::new(img, sb.journal_start, sb.journal_blocks, &BufferPool::new()).unwrap();
        j.begin().unwrap();
        j.write(t, &filled(0xAB)).unwrap();
        j.write_log(&pool).unwrap();

        let img_blk = image_block(sb.journal_start, 0);
        let mut b = read_raw(&mut j.inner, img_blk);
        b[10] ^= 1;
        j.inner.write(img_blk, &b).unwrap();

        let mut j2 = Journal::new(j.inner, sb.journal_start, sb.journal_blocks, &BufferPool::new()).unwrap();
        assert_eq!(j2.replay(&pool), Ok(false));
        assert_eq!(read_raw(&mut j2.inner, t), filled(0));
    }

    #[test]
    fn replay_discards_record_with_mismatched_header_tx() {
        let (img, pool, sb) = mem_image(4 * MIB);
        let t = sb.data_table_start + 3;
        let mut j = Journal::new(img, sb.journal_start, sb.journal_blocks, &BufferPool::new()).unwrap();
        j.begin().unwrap();
        j.write(t, &filled(0xAB)).unwrap();
        j.write_log(&pool).unwrap();

        let hb = header_block(sb.journal_start);
        let mut h = read_raw(&mut j.inner, hb);
        put_u64(&mut h, H_TX_ID, 999);
        j.inner.write(hb, &h).unwrap();

        let mut j2 = Journal::new(j.inner, sb.journal_start, sb.journal_blocks, &BufferPool::new()).unwrap();
        assert_eq!(j2.replay(&pool), Ok(false));
        assert_eq!(read_raw(&mut j2.inner, t), filled(0));
        assert_eq!(j2.replay(&pool), Ok(false));
        assert_eq!(pool.in_use(), 0);
    }

    #[test]
    fn replay_discards_record_with_bad_header_magic() {
        let (img, pool, sb) = mem_image(4 * MIB);
        let t = sb.data_table_start + 3;
        let mut j = Journal::new(img, sb.journal_start, sb.journal_blocks, &BufferPool::new()).unwrap();
        j.begin().unwrap();
        j.write(t, &filled(0xAB)).unwrap();
        j.write_log(&pool).unwrap();

        j.inner.write(header_block(sb.journal_start), &filled(0)).unwrap();

        let mut j2 = Journal::new(j.inner, sb.journal_start, sb.journal_blocks, &BufferPool::new()).unwrap();
        assert_eq!(j2.replay(&pool), Ok(false));
        assert_eq!(read_raw(&mut j2.inner, t), filled(0));
    }

    #[test]
    fn failure_before_commit_record_rolls_back_cleanly() {
        let (img, pool, sb) = mem_image(4 * MIB);
        let t = sb.data_table_start + 3;
        let mut j = Journal::new(FaultyDevice::new(img), sb.journal_start, sb.journal_blocks, &BufferPool::new()).unwrap();
        j.begin().unwrap();
        j.write(t, &filled(0xAB)).unwrap();

        j.inner.ops_left = Some(1);
        assert_eq!(j.commit(&pool), Err(crate::test_utils::CRASH));
        assert!(!j.active && !j.poisoned);
        assert_eq!((j.tx_id, j.used, j.pending_blocks()), (1, 0, 0));
        j.inner.power_on();
    }

    #[test]
    fn failure_of_the_commit_record_poisons_and_replay_drops_the_transaction() {
        let (img, pool, sb) = mem_image(4 * MIB);
        let t = sb.data_table_start + 3;
        let mut j = Journal::new(FaultyDevice::new(img), sb.journal_start, sb.journal_blocks, &BufferPool::new()).unwrap();
        j.begin().unwrap();
        j.write(t, &filled(0xAB)).unwrap();

        j.inner.ops_left = Some(2);
        assert_eq!(j.commit(&pool), Err(crate::test_utils::CRASH));
        assert!(j.poisoned && !j.active);
        assert_eq!(j.begin(), Err(FsError::EROFS));
        let mut seen = [1u8; BLOCK_SIZE];
        assert_eq!(j.read(t, &mut seen), Ok(()));
        assert_eq!(seen, filled(0), "a reader sees the state before the failed transaction");

        let mut dev = j.inner;
        dev.power_on();
        let mut j2 = Journal::new(dev, sb.journal_start, sb.journal_blocks, &BufferPool::new()).unwrap();
        assert_eq!(j2.replay(&pool), Ok(false));
        assert_eq!(read_raw(&mut j2.inner, t), filled(0));
    }

    #[test]
    fn failure_inside_checkpoint_poisons_and_replay_finishes_it() {
        let (img, pool, sb) = mem_image(4 * MIB);
        let base = sb.data_table_start + 10;
        let mut j = Journal::new(FaultyDevice::new(img), sb.journal_start, sb.journal_blocks, &BufferPool::new()).unwrap();
        commit_values(&mut j, &pool, &[(base, 1), (base + 1, 2), (base + 2, 3)]);

        j.inner.ops_left = Some(1);
        assert_eq!(j.checkpoint(), Err(crate::test_utils::CRASH));
        assert!(j.poisoned);

        let mut dev = j.inner;
        dev.power_on();
        let mut j2 = Journal::new(dev, sb.journal_start, sb.journal_blocks, &BufferPool::new()).unwrap();
        assert_eq!(j2.replay(&pool), Ok(true));
        for k in 0..3u32 {
            assert_eq!(read_raw(&mut j2.inner, base + k), filled(k as u8 + 1));
        }
    }

    #[test]
    fn crash_at_every_write_of_checkpoint_and_wrap_is_recoverable() {
        for k in 0..40 {
            let (img, pool, sb) = mem_image(4 * MIB);
            let base = sb.data_table_start + 10;
            let mut j = Journal::new(FaultyDevice::new(img), sb.journal_start, sb.journal_blocks, &BufferPool::new()).unwrap();
            commit_values(&mut j, &pool, &[(base, 1), (base + 1, 1)]);
            commit_values(&mut j, &pool, &[(base, 2), (base + 2, 2)]);

            j.inner.ops_left = Some(k);
            let _ = j.checkpoint();

            let mut dev = j.inner;
            dev.power_on();
            let mut j2 = Journal::new(dev, sb.journal_start, sb.journal_blocks, &BufferPool::new()).unwrap();
            j2.replay(&pool).unwrap();
            assert_eq!(read_raw(&mut j2.inner, base), filled(2), "k={k}");
            assert_eq!(read_raw(&mut j2.inner, base + 1), filled(1), "k={k}");
            assert_eq!(read_raw(&mut j2.inner, base + 2), filled(2), "k={k}");
        }
    }

    #[test]
    fn safe_point_commits_and_opens_new_tx() {
        let (img, pool, sb) = mem_image(4 * MIB);
        let base = sb.data_table_start + 10;
        let mut j = Journal::new(img, sb.journal_start, sb.journal_blocks, &BufferPool::new()).unwrap();
        j.begin().unwrap();
        for k in 0..MAX_TX_BLOCKS as u32 {
            j.write(base + k, &filled(1)).unwrap();
        }
        assert_eq!(j.write(base + MAX_TX_BLOCKS as u32, &filled(1)), Err(FsError::TXFULL));

        j.safe_point(&pool).unwrap();
        assert!(j.active);
        assert_eq!(j.count, 0);
        assert_eq!(j.tx_id, 2);

        j.write(base + MAX_TX_BLOCKS as u32, &filled(2)).unwrap();
        j.abort().unwrap();
        assert_eq!(read_raw(&mut j, base), filled(1));
        assert_eq!(read_raw(&mut j, base + MAX_TX_BLOCKS as u32), filled(0));
        assert_eq!(pool.in_use(), 0);
    }

    #[test]
    fn write_without_tx_goes_direct() {
        let (img, _pool, sb) = mem_image(4 * MIB);
        let t = sb.data_table_start + 3;
        let mut j = Journal::new(img, sb.journal_start, sb.journal_blocks, &BufferPool::new()).unwrap();
        j.write(t, &filled(7)).unwrap();
        assert_eq!(read_raw(&mut j.inner, t), filled(7));
    }

    #[test]
    fn read_sees_uncommitted_abort_discards() {
        let (img, _pool, sb) = mem_image(4 * MIB);
        let t = sb.data_table_start + 3;
        let mut j = Journal::new(img, sb.journal_start, sb.journal_blocks, &BufferPool::new()).unwrap();
        j.begin().unwrap();
        j.write(t, &filled(9)).unwrap();
        assert_eq!(read_raw(&mut j, t), filled(9));
        assert_eq!(read_raw(&mut j.inner, t), filled(0));
        j.abort().unwrap();
        assert_eq!(read_raw(&mut j, t), filled(0));
    }

    #[test]
    fn same_block_uses_one_slot_and_17th_is_full() {
        let (img, _pool, sb) = mem_image(4 * MIB);
        let base = sb.data_table_start + 10;
        let mut j = Journal::new(img, sb.journal_start, sb.journal_blocks, &BufferPool::new()).unwrap();
        j.begin().unwrap();
        for i in 0..100u8 {
            j.write(base, &filled(i)).unwrap();
        }
        for k in 1..MAX_TX_BLOCKS as u32 {
            j.write(base + k, &filled(1)).unwrap();
        }
        assert_eq!(j.write(base + 100, &filled(1)), Err(FsError::TXFULL));
        assert_eq!(read_raw(&mut j, base), filled(99));
    }

    #[test]
    fn state_errors() {
        let (img, pool, sb) = mem_image(4 * MIB);
        let mut j = Journal::new(img, sb.journal_start, sb.journal_blocks, &BufferPool::new()).unwrap();
        assert_eq!(j.abort(), Err(FsError::NOTX));
        assert_eq!(j.commit(&pool), Err(FsError::NOTX));
        j.begin().unwrap();
        assert_eq!(j.begin(), Err(FsError::TXACTIVE));
    }

    #[test]
    fn journal_zone_is_protected() {
        let (img, _pool, sb) = mem_image(4 * MIB);
        let mut j = Journal::new(img, sb.journal_start, sb.journal_blocks, &BufferPool::new()).unwrap();
        assert_eq!(j.write(sb.journal_start, &filled(1)), Err(FsError::EINVAL));
        assert_eq!(j.write(sb.journal_start + sb.journal_blocks - 1, &filled(1)), Err(FsError::EINVAL));
        assert_eq!(j.write_data(sb.journal_start + 5, &filled(1)), Err(FsError::EINVAL));
    }

    #[test]
    fn write_data_bypasses_tx() {
        let (img, _pool, sb) = mem_image(4 * MIB);
        let t = sb.data_table_start + 3;
        let mut j = Journal::new(img, sb.journal_start, sb.journal_blocks, &BufferPool::new()).unwrap();
        j.begin().unwrap();
        j.write_data(t, &filled(5)).unwrap();
        j.abort().unwrap();
        assert_eq!(read_raw(&mut j.inner, t), filled(5));
    }

    #[test]
    fn empty_commit_just_closes() {
        let (img, pool, sb) = mem_image(4 * MIB);
        let mut j = Journal::new(img, sb.journal_start, sb.journal_blocks, &BufferPool::new()).unwrap();
        j.begin().unwrap();
        j.commit(&pool).unwrap();
        assert!(!j.active);
    }

    #[test]
    fn replay_without_commit_does_nothing() {
        let (img, pool, sb) = mem_image(4 * MIB);
        let mut j = Journal::new(img, sb.journal_start, sb.journal_blocks, &BufferPool::new()).unwrap();
        assert_eq!(j.replay(&pool), Ok(false));
        assert_eq!(pool.in_use(), 0);
    }

    #[test]
    fn replay_applies_after_crash_and_is_idempotent() {
        let (img, pool, sb) = mem_image(4 * MIB);
        let t = sb.data_table_start + 3;
        let mut j = Journal::new(img, sb.journal_start, sb.journal_blocks, &BufferPool::new()).unwrap();
        j.begin().unwrap();
        j.write(t, &filled(0xAB)).unwrap();
        j.write_log(&pool).unwrap(); 

        let mut j2 = Journal::new(j.inner, sb.journal_start, sb.journal_blocks, &BufferPool::new()).unwrap();
        assert_eq!(read_raw(&mut j2.inner, t), filled(0));
        assert_eq!(j2.replay(&pool), Ok(true));
        assert_eq!(read_raw(&mut j2.inner, t), filled(0xAB));
        assert_eq!(j2.tx_id, 2);
        assert_eq!(j2.replay(&pool), Ok(false));
        assert_eq!(pool.in_use(), 0);
    }

    #[test]
    fn replay_rejects_target_inside_journal() {
        let (img, pool, sb) = mem_image(4 * MIB);
        let mut j = Journal::new(img, sb.journal_start, sb.journal_blocks, &BufferPool::new()).unwrap();
        j.begin().unwrap();
        j.write(sb.data_table_start + 3, &filled(0xAB)).unwrap();
        j.commit(&pool).unwrap();

        let hb = header_block(sb.journal_start);
        let mut h = read_raw(&mut j.inner, hb);
        put_u32(&mut h, H_TARGETS, sb.journal_start);
        j.inner.write(hb, &h).unwrap();
        let img = read_raw(&mut j.inner, image_block(sb.journal_start, 0));
        let sum = fnv_update(fnv_update(fnv_init(), &h[..]), &img[..]);
        let cb = commit_block(sb.journal_start, 1);
        let mut c = read_raw(&mut j.inner, cb);
        put_u64(&mut c, C_CHECKSUM, sum);
        j.inner.write(cb, &c).unwrap();

        let mut j2 = Journal::new(j.inner, sb.journal_start, sb.journal_blocks, &BufferPool::new()).unwrap();
        assert_eq!(j2.replay(&pool), Err(FsError::CORRUPT));
    }

    #[test]
    fn failure_at_any_point_of_commit_is_recoverable() {
        for k in 0..64 {
            let (img, _p, _sb) = mem_image(4 * MIB);
            let mut fs = Fs::mount(FaultyDevice::new(img), new_pool()).unwrap();

            fs.device.inner.ops_left = Some(k);
            let res = fs.mkdir("d", 0o755);
            let poisoned = fs.device.poisoned;

            let mut dev = fs.device.inner;
            dev.power_on();
            let mut fs = Fs::mount(dev, new_pool()).unwrap(); 

            match res {
                Ok(_) => assert!(fs.stat_file("d").is_ok()),
                Err(_) if poisoned => {}                       
                Err(_) => assert_eq!(fs.stat_file("d").map(|_| ()), Err(FsError::ENOENT)),
            }
            assert_clean(&mut fs);
            if res.is_ok() { break; }
        }
    }

    #[test]
    fn safe_point_without_tx_is_notx() {
        let (img, pool, sb) = mem_image(4 * MIB);
        let mut j = Journal::new(img, sb.journal_start, sb.journal_blocks, &BufferPool::new()).unwrap();
        assert_eq!(j.safe_point(&pool), Err(FsError::NOTX));
    }
}
