use std::{cell::{Cell, RefCell}, ops::{Deref, DerefMut}};

use crate::{error::{FsError, FsResult}, raw_device::{BLOCK, BLOCK_SIZE}};

pub const POOLL_BUFFERS: usize = 8;
pub const TX_BUFFERS: usize = 16;
pub const SUPERBLOCK_BUDGET: usize = BLOCK_SIZE;
pub const MEMORY_BUDGET: usize = SUPERBLOCK_BUDGET + (POOLL_BUFFERS + TX_BUFFERS) * BLOCK_SIZE;

#[derive(Debug, PartialEq, Clone)]
pub struct BufferPooll {
    pub free: RefCell<Vec<Box<BLOCK>>>,
    tx_reserved: Cell<usize>, 
    peak: Cell<usize>,  
}

#[derive(Debug, PartialEq)]
pub struct PoolledBuff<'a>{
    pool: &'a BufferPooll,
    buff: Option<Box<BLOCK>>
}

impl BufferPooll {
    pub fn new() -> Self {
        let mut vector = Vec::with_capacity(POOLL_BUFFERS);
        for _ in 0..POOLL_BUFFERS {
            vector.push(Box::new([0u8; BLOCK_SIZE]));
        }
        Self { free: RefCell::new(vector), tx_reserved: Cell::new(0), peak: Cell::new(0) }
    }

    pub fn take(&self) -> FsResult<PoolledBuff<'_>> {
        let block = self.free.borrow_mut().pop().ok_or(FsError::ENOMEM)?;
        let used = self.in_use();
        if used > self.peak.get() {
            self.peak.set(used);
        }
        Ok(PoolledBuff { pool: self, buff: Some(block) })
    }

    pub fn take_tx_images(&self) -> FsResult<Vec<Box<BLOCK>>> {
        if self.tx_reserved.get() != 0 {
            return Err(FsError::ENOMEM);
        }
        let images = (0..TX_BUFFERS).map(|_| Box::new([0u8; BLOCK_SIZE])).collect();
        self.tx_reserved.set(TX_BUFFERS);
        Ok(images)
    }

    pub fn available(&self) -> usize {
        self.free.borrow().len()
    }

    pub fn in_use(&self) -> usize {
        POOLL_BUFFERS - self.available()
    }

    pub fn peak_in_use(&self) -> usize {
        self.peak.get()
    }

    pub fn reset_peak(&self) {
        self.peak.set(0);
    }

    pub fn allocated_bytes(&self) -> usize {
        SUPERBLOCK_BUDGET + (POOLL_BUFFERS + self.tx_reserved.get()) * BLOCK_SIZE
    }

    pub fn peak_bytes(&self) -> usize {
        SUPERBLOCK_BUDGET + (self.peak.get() + self.tx_reserved.get()) * BLOCK_SIZE
    }
}

impl Default for BufferPooll{
    fn default() -> Self{
        Self::new()
    }
}

impl Deref for PoolledBuff<'_>  {
    type Target = BLOCK;

    fn deref(&self) -> &Self::Target{
        self.buff.as_deref().unwrap()
    }
}

impl DerefMut for PoolledBuff<'_>{
    fn deref_mut(&mut self) -> &mut Self::Target {
       self.buff.as_deref_mut().unwrap()
    }
}

impl Drop for PoolledBuff<'_> {
    fn drop(&mut self) {
        if let Some(mut b) = self.buff.take() {
            b.fill(0);
            self.pool.free.borrow_mut().push(b);
        }
    }
}

#[cfg(test)]
mod tests{
    use super::*;

    #[test]
    fn pull_return_only_eight_buffers(){
        let pull = BufferPooll::default();
        let mut buffers = Vec::new();
        for _ in 0..8{
            buffers.push(pull.take().unwrap())
        }

        assert_eq!(pull.take(), Err(FsError::ENOMEM))
    }

    #[test]
    fn pull_return_to_buff(){
        let pull = BufferPooll::default();
        {
            let mut buffers = Vec::new();
                buffers.push(pull.take());
                buffers.push(pull.take());
                assert_eq!(pull.in_use(), 2)
        }
        assert_eq!(pull.available(), 8)
    }

    #[test]
    fn returned_buffer_is_zeroed(){
        let pull = BufferPooll::default();
        {
            let mut buff = pull.take().unwrap();
            buff.fill(0x88)
        }

        let all: Vec<PoolledBuff<'_>> = (0..POOLL_BUFFERS).map(|_| pull.take().unwrap()).collect();
        assert!(all.iter().all(|b| b.iter().all(|&x| x == 0)))
    }

    #[test]
    fn peak_tracks_max_simultaneous_buffers() {
        let pool = BufferPooll::default();
        {
            let _a = pool.take().unwrap();
            let _b = pool.take().unwrap();
            let _c = pool.take().unwrap();
        }
        let _d = pool.take().unwrap();
        assert_eq!(pool.peak_in_use(), 3);
        pool.reset_peak();
        assert_eq!(pool.peak_in_use(), 0);
    }

    #[test]
    fn tx_images_are_given_once_and_counted() {
        let pool = BufferPooll::default();
        assert_eq!(pool.allocated_bytes(), SUPERBLOCK_BUDGET + POOLL_BUFFERS * 4096);
        let images = pool.take_tx_images().unwrap();
        assert_eq!(images.len(), 16);
        assert_eq!(pool.allocated_bytes(), MEMORY_BUDGET);
        assert_eq!(pool.take_tx_images(), Err(FsError::ENOMEM));
    }

    #[test]
    fn budget_is_100_kib() {
        assert_eq!(MEMORY_BUDGET, 100 * 1024);
    }
}