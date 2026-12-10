use std::fs::{ File, OpenOptions};
use std::io::{Read, Seek, SeekFrom, Write};

use crate::error::{FsError, Result};
pub const  BLOCK_SIZE:usize = 4096;
pub type Block = [u8; BLOCK_SIZE];

pub trait RawDevice {
    fn read(&mut self, n:u32, buff:&mut Block) -> Result<()>;
    fn write(&mut self, n:u32,buff:&Block)-> Result<()>;
    fn sync(&mut self) -> Result<()>;
    fn total_blocks(&self) -> u32;
    fn write_data(&mut self, n: u32, buff: &Block) -> Result<()> {
        self.write(n, buff)
    }
}

pub struct FileDevice{
    opened_file: File,
    n_blocks: u32
}

impl FileDevice {
   pub fn open(path:&str) -> Result<Self>{
        let file = OpenOptions::new().read(true).write(true).open(path)?;
        let len = file.metadata()?.len();
        Ok(Self {opened_file: file, n_blocks:( len / BLOCK_SIZE as u64) as u32})
    }

   pub fn create(path: &str, size: u64) -> Result<Self>{
        let file = OpenOptions::new().read(true).write(true).create(true).truncate(true).open(path)?;
        file.set_len(size)?;
        Ok(Self {opened_file: file, n_blocks:( size / BLOCK_SIZE as u64) as u32})
    }

    fn seek_to(&mut self, n:u32) -> Result<()> {
        if n >= self.n_blocks {
          return Err(FsError::EINVAL);
        }
        let offset = n as u64 * BLOCK_SIZE as u64;
        self.opened_file.seek(SeekFrom::Start(offset))?;
        Ok(())
    }
}

impl RawDevice for FileDevice {
    fn read(&mut self, n:u32, buff:&mut Block) -> Result<()> {
        self.seek_to(n)?;
        self.opened_file.read_exact(buff)?;
        Ok(())
    }

    fn write(&mut self, n:u32, buff:&Block)-> Result<()> {
        self.seek_to(n)?;
        self.opened_file.write_all(buff)?;
        Ok(())
    }

    fn sync(&mut self) -> Result<()> {
        self.opened_file.sync_all()?;
        Ok(())
    }

    fn total_blocks(&self) -> u32 {
        self.n_blocks
    }
}

#[cfg(test)]
mod tests{
    use std::fs::remove_file;

    use super::*;
    use crate::test_utils::temp_image;

    fn pattern() -> Block{
        let mut array = [0u8; BLOCK_SIZE];
        for (n, byte) in array.iter_mut().enumerate() {
            *byte = (n % 251) as u8;
        }
        array
    }

    #[test]
    fn device_save_return_same_data(){
        let path = temp_image("test");
        let mut store = FileDevice::create(path.to_str().unwrap(), (5 * BLOCK_SIZE)as u64).unwrap();

        let data = pattern();
        store.write(2, &data).unwrap();

        let mut out_buff = [0u8; BLOCK_SIZE];
        store.read(2, &mut out_buff).unwrap();

        assert_eq!(data, out_buff);

        remove_file(path).unwrap();
    }

    #[test]
    fn untouched_blocks_equaals_to_zero(){
        let path = temp_image("equals_zero");
        let mut store = FileDevice::create(path.to_str().unwrap(), (5 * BLOCK_SIZE)as u64).unwrap();

        let data = pattern();
        store.write(3, &data).unwrap();

        let mut out_buff = [1u8; BLOCK_SIZE];

        store.read(2, &mut out_buff).unwrap();
        assert!(out_buff.iter().all(|&el| el == 0));
        store.read(4, &mut out_buff).unwrap();
        assert!(out_buff.iter().all(|&el| el == 0));
        store.read(3, &mut out_buff).unwrap();
        assert_eq!(out_buff, data);

        remove_file(path).unwrap();
    }

    #[test]
    fn total_blocks_return_correct_value(){
        let path = temp_image("total_correct");
        let mut store = FileDevice::create(path.to_str().unwrap(), (5 * BLOCK_SIZE)as u64).unwrap();

        let data = pattern();
        store.write(3, &data).unwrap();

        let size = store.total_blocks();

        assert_eq!(size, 5);

        remove_file(path).unwrap();
    }

    #[test]
    fn return_error_when_bigger_than_total(){
        let path = temp_image("error_when_bigger");
        let mut store = FileDevice::create(path.to_str().unwrap(), (3 * BLOCK_SIZE)as u64).unwrap();

        let mut out_buff = [0u8; BLOCK_SIZE];
        assert_eq!(store.read(3, &mut out_buff), Err(FsError::EINVAL));
        assert_eq!(store.write(3, &out_buff), Err(FsError::EINVAL));

        remove_file(path).unwrap();
    }

        #[test]
    fn first_last_block_readable(){
        let path = temp_image("first_last_readable");
        let mut store = FileDevice::create(path.to_str().unwrap(), (4 * BLOCK_SIZE)as u64).unwrap();

        let data = pattern();
        store.write(0, &data).unwrap();
        store.write(3, &data).unwrap();

        let mut out_buff = [0u8; BLOCK_SIZE];

        store.read(0, &mut out_buff).unwrap();
        assert_eq!(out_buff, data);
        store.read(3, &mut out_buff).unwrap();
        assert_eq!(out_buff, data);

        remove_file(path).unwrap();
    }

    #[test]
    fn err_when_wrong_path(){
        let path = temp_image("err_when_wrong_path");
        let str_path = path.to_str().unwrap();

        FileDevice::create(str_path, (4 * BLOCK_SIZE)as u64).unwrap();

        remove_file(str_path).unwrap();

        assert!(matches!(FileDevice::open(str_path), Err(FsError::Io(std::io::ErrorKind::NotFound))));
    }

    #[test]
    fn read_after_close(){
        let path = temp_image("read_after_close");
        let str_path = path.to_str().unwrap();

    {        
        let mut store = FileDevice::create(str_path, (4 * BLOCK_SIZE)as u64).unwrap();
        let mut data = pattern();
        data[2] = 19;
        store.write(0,&data).unwrap();
        store.sync().unwrap();
    }

        let mut store = FileDevice::open(str_path).unwrap();

        let mut out_buff = [1u8; BLOCK_SIZE];
        store.read(0, &mut out_buff).unwrap();

        assert!(out_buff[2] == 19);

        remove_file(path).unwrap();
    }

    #[test]
    fn create_reset_data(){
        let path = temp_image("create_reset_data");
        let str_path = path.to_str().unwrap();

    {        
        let mut store = FileDevice::create(str_path, (4 * BLOCK_SIZE)as u64).unwrap();
        let data = pattern();

        store.write(0, &data).unwrap();
    }

        let mut store = FileDevice::create(str_path, (4 * BLOCK_SIZE)as u64).unwrap();
        let mut out_buff = [1u8; BLOCK_SIZE];
        store.read(0, &mut out_buff).unwrap();

        assert!(out_buff.iter().all(|&el| {el == 0}));
        remove_file(path).unwrap();
    }

    #[test]
    fn sync_is_ok(){
        let path = temp_image("sync_is_ok");
        let str_path = path.to_str().unwrap();
     
        let mut store = FileDevice::create(str_path, (4 * BLOCK_SIZE)as u64).unwrap();
        let mut data = pattern();
        data[2] = 19;
        store.write(0,&data).unwrap();
        assert!(store.sync().is_ok());
    }

    #[test]
    fn open_counts_blocks_from_file_length(){
        let path = temp_image("open_block_count");
        let size = (3 * BLOCK_SIZE + 100) as u64;
        drop(FileDevice::create(path.to_str().unwrap(), size).unwrap());

        let mut store = FileDevice::open(path.to_str().unwrap()).unwrap();
        assert_eq!(store.total_blocks(), 3);

        let mut buff = [0u8; BLOCK_SIZE];
        assert!(store.read(2, &mut buff).is_ok());
        assert_eq!(store.read(3, &mut buff), Err(FsError::EINVAL));

        remove_file(path).unwrap();
    }

    fn check_contract<D: RawDevice>(device: &mut D) {
        let last = device.total_blocks() - 1;
        let data = pattern();
        device.write(last, &data).unwrap();
        let mut out = [0u8; BLOCK_SIZE];
        device.read(last, &mut out).unwrap();
        assert_eq!(out, data, "a block reads back what was written");

        device.read(last - 1, &mut out).unwrap();
        assert!(out.iter().all(|&b| b == 0), "an untouched block reads as zeros");

        let n = device.total_blocks();
        assert_eq!(device.write(n, &data), Err(FsError::EINVAL));
        assert_eq!(device.read(n, &mut out), Err(FsError::EINVAL));
        device.read(last, &mut out).unwrap();
        assert_eq!(out, data, "a rejected request changes nothing");
        assert!(device.sync().is_ok());
    }

    #[test]
    fn contract_file_device() {
        let path = temp_image("contract_file_device");
        let mut device = FileDevice::create(path.to_str().unwrap(), (8 * BLOCK_SIZE) as u64).unwrap();
        check_contract(&mut device);
    }

    #[test]
    fn contract_mem_device() {
        check_contract(&mut crate::test_utils::MemDevice::new(8));
    }

    #[test]
    fn contract_faulty_device() {
        use crate::test_utils::FaultyDevice;
        let path = temp_image("contract_faulty_device");
        let inner = FileDevice::create(path.to_str().unwrap(), (8 * BLOCK_SIZE) as u64).unwrap();
        check_contract(&mut FaultyDevice::losing_unsynced(inner));
    }

    #[test]
    fn power_loss_keeps_synced_writes_and_drops_older_unsynced_ones() {
        use crate::test_utils::FaultyDevice;
        let path = temp_image("power_loss_semantics");
        let inner = FileDevice::create(path.to_str().unwrap(), (8 * BLOCK_SIZE) as u64).unwrap();
        let mut device = FaultyDevice::losing_unsynced(inner);
        let block = |v: u8| [v; BLOCK_SIZE];

        device.write(1, &block(1)).unwrap();
        device.sync().unwrap();
        device.write(2, &block(2)).unwrap();
        device.write(3, &block(3)).unwrap();
        device.ops_left = Some(0);
        assert_eq!(device.sync(), Err(crate::test_utils::CRASH));

        let mut disk = FileDevice::open(path.to_str().unwrap()).unwrap();
        let mut out = [0u8; BLOCK_SIZE];
        disk.read(1, &mut out).unwrap();
        assert_eq!(out, block(1), "a synced write survives");
        disk.read(2, &mut out).unwrap();
        assert_eq!(out, block(0), "an older unsynced write is lost");
        disk.read(3, &mut out).unwrap();
        assert_eq!(out, block(3), "the newest unsynced write may reach the disk");
    }
}
