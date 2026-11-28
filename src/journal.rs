use crate::{codec::{get_u32, get_u64, put_u32, put_u64}, error::{FsError, FsResult}, layout::JOURNAL_BLOCKS, mem::BufferPooll, raw_device::{BLOCK, BLOCK_SIZE, RawDevice}};

pub const MAX_TX_BLOCKS: usize = 16;

pub const JOURNAL_MAGIC: u32 = 0x4A52_4E4C;   
pub const COMMIT_MAGIC: u32 = 0x434D_4954;    
pub const COMMIT_FLAG: u32 = 1;

pub const HEADER_SLOT: u32 = 0;
pub const IMAGES_FIRST_SLOT: u32 = 1;
pub const COMMIT_SLOT: u32 = IMAGES_FIRST_SLOT + MAX_TX_BLOCKS as u32;
pub const TX_ZONE_BLOCKS: u32 = COMMIT_SLOT + 1;                      

pub const H_MAGIC: usize = 0;            
pub const H_TX_ID: usize = 4;            
pub const H_BLOCK_COUNT: usize = 12;     
pub const H_TARGETS: usize = 16;         
pub const H_TARGET_SIZE: usize = 4;

pub const C_MAGIC: usize = 0;          
pub const C_TX_ID: usize = 4;         
pub const C_CHECKSUM: usize = 12;     
pub const C_FLAG: usize = 20;         


pub fn header_block(journal_start: u32) -> u32 {
    journal_start + HEADER_SLOT
}

pub fn image_block(journal_start: u32, i: usize) -> u32 {
    debug_assert!(i < MAX_TX_BLOCKS);
    journal_start + IMAGES_FIRST_SLOT + i as u32
}

pub fn commit_block(journal_start: u32) -> u32 {
    journal_start + COMMIT_SLOT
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

pub struct Journal<D: RawDevice> {
    pub inner: D,
    pub journal_start: u32,
    pub journal_blocks: u32,
    pub active: bool,
    pub targets: [u32; MAX_TX_BLOCKS],
    pub images: Vec<Box<BLOCK>>,
    pub count: usize,
    pub poisoned: bool,
    pub tx_id: u64,
}

impl<D: RawDevice> Journal<D> {
    pub fn new(inner: D, journal_start: u32, journal_blocks: u32, pool: &BufferPooll) -> FsResult<Self> {
        if journal_blocks < TX_ZONE_BLOCKS {
            return Err(FsError::EINVAL);
        }
        let images = pool.take_tx_images()?;
        Ok(Self {
            inner,
            journal_start,
            journal_blocks,
            active: false,
            targets: [0; MAX_TX_BLOCKS],
            images,
            count: 0,
            poisoned: false,
            tx_id: 1,
        })
    }

    fn find(&self, n: u32) -> Option<usize> {
        self.targets[..self.count].iter().position(|&t| t == n)
    }

    fn in_journal_zone(&self, n: u32) -> bool {
        n >= self.journal_start && n - self.journal_start < self.journal_blocks
    }

    pub fn begin(&mut self) -> FsResult<()> {
        if self.poisoned { 
            return Err(FsError::CORRUPT); 
        }

        if self.active {
            return Err(FsError::TXACTIVE);
        }
        self.count = 0;
        self.active = true;
        Ok(())
    }

    pub fn abort(&mut self) -> FsResult<()> {
        if !self.active {
            return Err(FsError::NOTX);
        }
        self.count = 0;
        self.active = false;
        Ok(())
    }

    fn write_images(&mut self, pool: &BufferPooll) -> FsResult<u64> {
        let js = self.journal_start;
        let mut header = pool.take()?;
        header.fill(0);
        put_u32(&mut header[..], H_MAGIC, JOURNAL_MAGIC);
        put_u64(&mut header[..], H_TX_ID, self.tx_id);
        put_u32(&mut header[..], H_BLOCK_COUNT, self.count as u32);
        for i in 0..self.count {
            put_u32(&mut header[..], H_TARGETS + i * H_TARGET_SIZE, self.targets[i]);
        }
        self.inner.write(header_block(js), &header)?;
        let mut sum = fnv_update(fnv_init(), &header[..]);
        drop(header);

        for i in 0..self.count {
            self.inner.write(image_block(js, i), &self.images[i])?;
            sum = fnv_update(sum, &self.images[i][..]);
        }
        self.inner.sync()?;
        Ok(sum)
    }

    fn write_commit_record(&mut self, pool: &BufferPooll, sum: u64) -> FsResult<()> {
        let mut commit = pool.take()?;
        commit.fill(0);
        put_u32(&mut commit[..], C_MAGIC, COMMIT_MAGIC);
        put_u64(&mut commit[..], C_TX_ID, self.tx_id);
        put_u64(&mut commit[..], C_CHECKSUM, sum);
        put_u32(&mut commit[..], C_FLAG, COMMIT_FLAG);
        self.inner.write(commit_block(self.journal_start), &commit)?;
        drop(commit);
        self.inner.sync()
    }

    pub fn write_log(&mut self, pool: &BufferPooll) -> FsResult<()> {
        let sum = self.write_images(pool)?;
        self.write_commit_record(pool, sum)
    }

    fn apply(&mut self) -> FsResult<()> {
        for i in 0..self.count {
            self.inner.write(self.targets[i], &self.images[i])?;
        }
        self.inner.sync()
    }

    fn clear_commit(&mut self, pool: &BufferPooll) -> FsResult<()> {
        let mut zero = pool.take()?;
        zero.fill(0);
        self.inner.write(commit_block(self.journal_start), &zero)?;
        drop(zero);
        self.inner.sync()
    }

    fn finish_commit(&mut self, pool: &BufferPooll, sum: u64) -> FsResult<()> {
        self.write_commit_record(pool, sum)?;
        self.apply()?;
        self.clear_commit(pool)
    }

    pub fn commit(&mut self, pool: &BufferPooll) -> FsResult<()> {
        if !self.active {
            return Err(FsError::NOTX);
        }
        if self.count == 0 {
            self.active = false;
            return Ok(());
        }

        let sum = match self.write_images(pool) {
            Ok(s) => s,
            Err(e) => {
                self.count = 0;
                self.active = false;
                return Err(e);
            }
        };

        let res = self.finish_commit(pool, sum);
        self.count = 0;
        self.active = false;
        match res {
            Ok(()) => {
                self.tx_id += 1;
                Ok(())
            }
            Err(e) => {
                self.poisoned = true;
                Err(e)
            }
        }
    }

    pub fn safe_point(&mut self, pool: &BufferPooll) -> FsResult<()> {
        if !self.active {
            return Err(FsError::NOTX);
        }
        self.commit(pool)?;
        self.begin()
    }

    pub fn replay(&mut self, pool: &BufferPooll) -> FsResult<bool> {
        if self.active {
            return Err(FsError::TXACTIVE);
        }
        let js = self.journal_start;

        let mut header = pool.take()?;
        self.inner.read(header_block(js), &mut header)?;
        let header_ok = get_u32(&header[..], H_MAGIC) == JOURNAL_MAGIC;
        let header_tx = get_u64(&header[..], H_TX_ID);
        if header_ok {
            self.tx_id = self.tx_id.max(header_tx.saturating_add(1));
        }

        let mut cbuf = pool.take()?;
        self.inner.read(commit_block(js), &mut cbuf)?;
        let committed = get_u32(&cbuf[..], C_MAGIC) == COMMIT_MAGIC
            && get_u32(&cbuf[..], C_FLAG) == COMMIT_FLAG;
        if !committed {
            return Ok(false);
        }
        let commit_tx = get_u64(&cbuf[..], C_TX_ID);
        let commit_sum = get_u64(&cbuf[..], C_CHECKSUM);
        drop(cbuf);

        if !header_ok || header_tx != commit_tx {
            drop(header);
            self.tx_id = self.tx_id.max(commit_tx.saturating_add(1));
            self.clear_commit(pool)?;
            return Ok(false);
        }
        let count = get_u32(&header[..], H_BLOCK_COUNT) as usize;
        if count > MAX_TX_BLOCKS {
            return Err(FsError::CORRUPT);
        }
        let mut targets = [0u32; MAX_TX_BLOCKS];
        for i in 0..count {
            let t = get_u32(&header[..], H_TARGETS + i * H_TARGET_SIZE);
            if t >= self.inner.total_blocks() || self.in_journal_zone(t) {
                return Err(FsError::CORRUPT);
            }
            targets[i] = t;
        }

        let mut sum = fnv_update(fnv_init(), &header[..]);
        drop(header);

        let mut img = pool.take()?;
        for i in 0..count {
            self.inner.read(image_block(js, i), &mut img)?;
            sum = fnv_update(sum, &img[..]);
        }
        if sum != commit_sum {
            drop(img);
            self.clear_commit(pool)?;
            return Ok(false);
        }

        for i in 0..count {
            self.inner.read(image_block(js, i), &mut img)?;
            self.inner.write(targets[i], &img)?;
        }
        drop(img);
        self.inner.sync()?;
        self.clear_commit(pool)?;

        self.tx_id = self.tx_id.max(commit_tx + 1);
        Ok(true)
    }
}

impl<D: RawDevice> RawDevice for Journal<D> {
    fn read(&mut self, n: u32, buff: &mut BLOCK) -> FsResult<()> {
        if self.poisoned { 
            return Err(FsError::CORRUPT); 
        }

        if self.active {
            if let Some(i) = self.find(n) {
                buff.copy_from_slice(&self.images[i][..]);
                return Ok(());
            }
        }
        self.inner.read(n, buff)
    }

    fn write(&mut self, n: u32, buff: &BLOCK) -> FsResult<()> {
        if self.poisoned { 
            return Err(FsError::CORRUPT); 
        }
        if self.in_journal_zone(n) {
            return Err(FsError::EINVAL);
        }
        if !self.active {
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

    fn write_data(&mut self, n: u32, buff: &BLOCK) -> FsResult<()> {
        if self.poisoned { 
            return Err(FsError::CORRUPT); 
        }
        if self.in_journal_zone(n) {
            return Err(FsError::EINVAL);
        }
        self.inner.write(n, buff)
    }

    fn sync(&mut self) -> FsResult<()> {
        self.inner.sync()
    }

    fn total_blocks(&self) -> u32 {
        self.inner.total_blocks()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{fs::Fs, test_utils::{FaultyDevice, MIB, assert_clean, filled, full_image, new_pool, read_raw}};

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
        assert_eq!(header_block(js), 1);
        assert_eq!(image_block(js, 0), 2);
        assert_eq!(image_block(js, MAX_TX_BLOCKS - 1), 17);
        assert_eq!(commit_block(js), 18);
    }

    #[test]
    fn write_without_tx_goes_direct() {
        let (img, _pool, sb) = full_image("j_direct", 4 * MIB);
        let t = sb.data_table_start + 3;
        let mut j = Journal::new(img, sb.journal_start, sb.journal_blocks, &BufferPooll::new()).unwrap();
        j.write(t, &filled(7)).unwrap();
        assert_eq!(read_raw(&mut j.inner, t), filled(7));
    }

    #[test]
    fn read_sees_uncommitted_abort_discards() {
        let (img, _pool, sb) = full_image("j_abort", 4 * MIB);
        let t = sb.data_table_start + 3;
        let mut j = Journal::new(img, sb.journal_start, sb.journal_blocks, &BufferPooll::new()).unwrap();
        j.begin().unwrap();
        j.write(t, &filled(9)).unwrap();
        assert_eq!(read_raw(&mut j, t), filled(9));
        assert_eq!(read_raw(&mut j.inner, t), filled(0));
        j.abort().unwrap();
        assert_eq!(read_raw(&mut j, t), filled(0));
    }

    #[test]
    fn same_block_uses_one_slot_and_17th_is_full() {
        let (img, _pool, sb) = full_image("j_full", 4 * MIB);
        let base = sb.data_table_start;
        let mut j = Journal::new(img, sb.journal_start, sb.journal_blocks, &BufferPooll::new()).unwrap();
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
        let (img, pool, sb) = full_image("j_state", 4 * MIB);
        let mut j = Journal::new(img, sb.journal_start, sb.journal_blocks, &BufferPooll::new()).unwrap();
        assert_eq!(j.abort(), Err(FsError::NOTX));
        assert_eq!(j.commit(&pool), Err(FsError::NOTX));
        j.begin().unwrap();
        assert_eq!(j.begin(), Err(FsError::TXACTIVE));
    }

    #[test]
    fn journal_zone_is_protected() {
        let (img, _pool, sb) = full_image("j_zone", 4 * MIB);
        let mut j = Journal::new(img, sb.journal_start, sb.journal_blocks, &BufferPooll::new()).unwrap();
        assert_eq!(j.write(sb.journal_start, &filled(1)), Err(FsError::EINVAL));
        assert_eq!(j.write(sb.journal_start + sb.journal_blocks - 1, &filled(1)), Err(FsError::EINVAL));
        assert_eq!(j.write_data(sb.journal_start + 5, &filled(1)), Err(FsError::EINVAL));
    }

    #[test]
    fn write_data_bypasses_tx() {
        let (img, _pool, sb) = full_image("j_write_data", 4 * MIB);
        let t = sb.data_table_start + 3;
        let mut j = Journal::new(img, sb.journal_start, sb.journal_blocks, &BufferPooll::new()).unwrap();
        j.begin().unwrap();
        j.write_data(t, &filled(5)).unwrap();
        j.abort().unwrap();
        assert_eq!(read_raw(&mut j.inner, t), filled(5));
    }

    #[test]
    fn commit_applies_and_clears_slot() {
        let (img, pool, sb) = full_image("j_commit", 4 * MIB);
        let base = sb.data_table_start;
        let mut j = Journal::new(img, sb.journal_start, sb.journal_blocks, &BufferPooll::new()).unwrap();
        j.begin().unwrap();
        for k in 0..3u32 {
            j.write(base + k, &filled(k as u8 + 1)).unwrap();
        }
        j.commit(&pool).unwrap();

        assert!(!j.active);
        assert_eq!(j.tx_id, 2);
        for k in 0..3u32 {
            assert_eq!(read_raw(&mut j.inner, base + k), filled(k as u8 + 1));
        }
        assert_eq!(read_raw(&mut j.inner, commit_block(sb.journal_start)), filled(0));
        assert_eq!(pool.in_use(), 0);
    }

    #[test]
    fn empty_commit_just_closes() {
        let (img, pool, sb) = full_image("j_empty", 4 * MIB);
        let mut j = Journal::new(img, sb.journal_start, sb.journal_blocks, &BufferPooll::new()).unwrap();
        j.begin().unwrap();
        j.commit(&pool).unwrap();
        assert!(!j.active);
    }

    #[test]
    fn replay_without_commit_does_nothing() {
        let (img, pool, sb) = full_image("j_replay_none", 4 * MIB);
        let mut j = Journal::new(img, sb.journal_start, sb.journal_blocks, &BufferPooll::new()).unwrap();
        assert_eq!(j.replay(&pool), Ok(false));
        assert_eq!(pool.in_use(), 0);
    }

    #[test]
    fn replay_applies_after_crash_and_is_idempotent() {
        let (img, pool, sb) = full_image("j_replay", 4 * MIB);
        let t = sb.data_table_start + 3;
        let mut j = Journal::new(img, sb.journal_start, sb.journal_blocks, &BufferPooll::new()).unwrap();
        j.begin().unwrap();
        j.write(t, &filled(0xAB)).unwrap();
        j.write_log(&pool).unwrap(); 

        let mut j2 = Journal::new(j.inner, sb.journal_start, sb.journal_blocks, &BufferPooll::new()).unwrap();
        assert_eq!(read_raw(&mut j2.inner, t), filled(0));
        assert_eq!(j2.replay(&pool), Ok(true));
        assert_eq!(read_raw(&mut j2.inner, t), filled(0xAB));
        assert_eq!(j2.tx_id, 2);
        assert_eq!(j2.replay(&pool), Ok(false));
        assert_eq!(pool.in_use(), 0);
    }

    #[test]
    fn replay_rejects_corrupted_image() {
        let (img, pool, sb) = full_image("j_replay_bad_img", 4 * MIB);
        let t = sb.data_table_start + 3;
        let mut j = Journal::new(img, sb.journal_start, sb.journal_blocks, &BufferPooll::new()).unwrap();
        j.begin().unwrap();
        j.write(t, &filled(0xAB)).unwrap();
        j.write_log(&pool).unwrap();

        let img_blk = image_block(sb.journal_start, 0);
        let mut b = read_raw(&mut j.inner, img_blk);
        b[10] ^= 1;
        j.inner.write(img_blk, &b).unwrap();

        let mut j2 = Journal::new(j.inner, sb.journal_start, sb.journal_blocks, &BufferPooll::new()).unwrap();
        assert_eq!(j2.replay(&pool), Ok(false));
        assert_eq!(read_raw(&mut j2.inner, t), filled(0));
        assert_eq!(read_raw(&mut j2.inner, commit_block(sb.journal_start)), filled(0));
    }

    #[test]
    fn replay_rejects_target_inside_journal() {
        let (img, pool, sb) = full_image("j_replay_bad_target", 4 * MIB);
        let mut j = Journal::new(img, sb.journal_start, sb.journal_blocks, &BufferPooll::new()).unwrap();
        j.begin().unwrap();
        j.write(sb.data_table_start + 3, &filled(0xAB)).unwrap();
        j.write_log(&pool).unwrap();

        let hb = header_block(sb.journal_start);
        let mut h = read_raw(&mut j.inner, hb);
        put_u32(&mut h, H_TARGETS, sb.journal_start);
        j.inner.write(hb, &h).unwrap();

        let mut j2 = Journal::new(j.inner, sb.journal_start, sb.journal_blocks, &BufferPooll::new()).unwrap();
        assert_eq!(j2.replay(&pool), Err(FsError::CORRUPT));
    }

    #[test]
    fn replay_discards_commit_with_mismatched_header_tx() {
        let (img, pool, sb) = full_image("j_replay_hdr_tx", 4 * MIB);
        let t = sb.data_table_start + 3;
        let mut j = Journal::new(img, sb.journal_start, sb.journal_blocks, &BufferPooll::new()).unwrap();
        j.begin().unwrap();
        j.write(t, &filled(0xAB)).unwrap();
        j.write_log(&pool).unwrap();

        let hb = header_block(sb.journal_start);
        let mut h = read_raw(&mut j.inner, hb);
        put_u64(&mut h, H_TX_ID, 999);
        j.inner.write(hb, &h).unwrap();

        let mut j2 = Journal::new(j.inner, sb.journal_start, sb.journal_blocks, &BufferPooll::new()).unwrap();
        assert_eq!(j2.replay(&pool), Ok(false));
        assert_eq!(read_raw(&mut j2.inner, t), filled(0));
        assert_eq!(read_raw(&mut j2.inner, commit_block(sb.journal_start)), filled(0));
        assert!(j2.tx_id > 999);
        assert_eq!(j2.replay(&pool), Ok(false));         
        assert_eq!(pool.in_use(), 0);
    }

    #[test]
    fn replay_discards_commit_with_bad_header_magic() {
        let (img, pool, sb) = full_image("j_replay_hdr_magic", 4 * MIB);
        let mut j = Journal::new(img, sb.journal_start, sb.journal_blocks, &BufferPooll::new()).unwrap();
        j.begin().unwrap();
        j.write(sb.data_table_start + 3, &filled(0xAB)).unwrap();
        j.write_log(&pool).unwrap();

        j.inner.write(header_block(sb.journal_start), &filled(0)).unwrap();

        let mut j2 = Journal::new(j.inner, sb.journal_start, sb.journal_blocks, &BufferPooll::new()).unwrap();
        assert_eq!(j2.replay(&pool), Ok(false));
        assert_eq!(read_raw(&mut j2.inner, commit_block(sb.journal_start)), filled(0));
    }

    #[test]
    fn commit_failure_before_commit_record_rolls_back_cleanly() {
        let (img, pool, sb) = full_image("j_fail_early", 4 * MIB);
        let t = sb.data_table_start + 3;
        let mut j = Journal::new(FaultyDevice::new(img), sb.journal_start, sb.journal_blocks, &BufferPooll::new()).unwrap();
        j.begin().unwrap();
        j.write(t, &filled(0xAB)).unwrap();

        j.inner.ops_left = Some(1);  
        assert!(j.commit(&pool).is_err());
        assert!(!j.active && !j.poisoned);
        j.inner.power_on();
    }

    #[test]
    fn commit_failure_in_apply_poisons_and_replay_recovers() {
        let (img, pool, sb) = full_image("j_fail_apply", 4 * MIB);
        let t = sb.data_table_start + 3;
        let mut j = Journal::new(FaultyDevice::new(img), sb.journal_start, sb.journal_blocks, &BufferPooll::new()).unwrap();
        j.begin().unwrap();
        j.write(t, &&filled(0xAB)).unwrap();

        j.inner.ops_left = Some(3); 
        assert!(j.commit(&pool).is_err());
        assert!(j.poisoned && !j.active);
        assert_eq!(j.begin(), Err(FsError::CORRUPT));
        assert_eq!(j.read(t, &mut [0u8; BLOCK_SIZE]), Err(FsError::CORRUPT));

        let mut dev = j.inner;
        dev.power_on();
        let mut j2 = Journal::new(dev, sb.journal_start, sb.journal_blocks, &BufferPooll::new()).unwrap();
        assert_eq!(j2.replay(&pool), Ok(true));
        assert_eq!(read_raw(&mut j2.inner, t), filled(0xAB));
    }

    #[test]
    fn failure_at_any_point_of_commit_is_recoverable() {
        for k in 0..64 {
            let (img, _p, _sb) = full_image(&format!("fail_sweep_{k}"), 4 * MIB);
            let mut fs = Fs::mount(FaultyDevice::new(img), new_pool()).unwrap();

            fs.device.inner.ops_left = Some(k);
            let res = fs.mkdir("d", 0o755);
            let poisoned = fs.device.poisoned;

            let mut dev = fs.device.inner;
            dev.ops_left = None;
            let mut fs = Fs::mount(dev, new_pool()).unwrap(); 

            match res {
                Ok(_) => assert!(fs.stat_file("d").is_ok()),
                Err(_) if poisoned => {}                       
                Err(_) => assert!(fs.stat_file("d").is_err()),
            }
            assert_clean(&mut fs);
            if res.is_ok() { break; }
        }
    }

    #[test]
    fn safe_point_commits_and_opens_new_tx() {
        let (img, pool, sb) = full_image("j_safe_point", 4 * MIB);
        let base = sb.data_table_start;
        let mut j = Journal::new(img, sb.journal_start, sb.journal_blocks, &pool).unwrap();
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
        assert_eq!(read_raw(&mut j.inner, base), filled(1));
        assert_eq!(read_raw(&mut j.inner, base + MAX_TX_BLOCKS as u32), filled(0));
        assert_eq!(pool.in_use(), 0);
    }

    #[test]
    fn safe_point_without_tx_is_notx() {
        let (img, pool, sb) = full_image("j_safe_point_notx", 4 * MIB);
        let mut j = Journal::new(img, sb.journal_start, sb.journal_blocks, &pool).unwrap();
        assert_eq!(j.safe_point(&pool), Err(FsError::NOTX));
    }
}