use file_system_project::{
    counting_alloc::{CountingAlloc, live_bytes, peak_bytes, reset_peak},
    fs::Fs,
    mem::{BufferPooll, MEMORY_BUDGET, POOLL_BUFFERS},
    perm::{R, W},
    raw_device::{BLOCK_SIZE, FileDevice},
    test_utils::{MIB, temp_image},
};

#[global_allocator]
static GLOBAL: CountingAlloc = CountingAlloc;

fn setup_with(name: &str, size: u64, inodes: Option<u32>) -> Fs<FileDevice> {
    let image = temp_image(name);
    let device = FileDevice::create(image.to_str().unwrap(), size).unwrap();
    Fs::format_fs(device, BufferPooll::new(), inodes).unwrap()
}

fn mount_cost(name: &str, size: u64) -> isize {
    let image = temp_image(name);
    let path = image.to_str().unwrap();
    let device = FileDevice::create(path, size).unwrap();
    let fs = Fs::format_fs(device, BufferPooll::new(), None).unwrap();
    fs.unmount().unwrap();

    let device = FileDevice::open(path).unwrap();
    let before = live_bytes();
    let fs = Fs::mount(device, BufferPooll::new()).unwrap();
    let after = live_bytes();
    drop(fs);
    after - before
}

#[test]
fn mount_costs_about_100_kib_for_any_image_size() {
    let costs: Vec<isize> = [(2, "mount_2m"), (64, "mount_64m"), (1024, "mount_1g")]
        .iter()
        .map(|(mib, name)| mount_cost(name, mib * MIB))
        .collect();
    println!("mount cost for 2 MiB / 64 MiB / 1 GiB: {:?}", costs);

    let budget = MEMORY_BUDGET as isize;
    for c in &costs {
        assert!(*c >= budget - 4096, "менше за пул і журнал: {c}");
        assert!(*c <= budget + 8 * 1024, "більше за бюджет: {c}");
    }
    assert!(costs.iter().all(|c| *c == costs[0]), "залежить від розміру диска: {:?}", costs);
}

fn scenario_cost(name: &str, size: u64) -> (isize, isize) {
    let image = temp_image(name);
    let path = image.to_str().unwrap();
    let device = FileDevice::create(path, size).unwrap();
    let fs = Fs::format_fs(device, BufferPooll::new(), None).unwrap();
    fs.unmount().unwrap();

    let device = FileDevice::open(path).unwrap();
    let before = live_bytes();
    reset_peak();
    let mut fs = Fs::mount(device, BufferPooll::new()).unwrap();

    fs.mkdir("d", 0o755).unwrap();
    fs.create_file("d/f", 0o644).unwrap();
    fs.write("d/f", 0, &vec![7u8; 8 * BLOCK_SIZE]).unwrap();
    fs.read("d/f", 0, 8 * BLOCK_SIZE).unwrap();
    fs.link("d/f", "d/g").unwrap();
    fs.symlink("d/f", "s").unwrap();
    fs.move_file("d", "e").unwrap();
    fs.unlink("e/f").unwrap();
    fs.unlink("e/g").unwrap();
    fs.unlink("s").unwrap();
    fs.rmdir("e").unwrap();
    assert_eq!(fs.pool.in_use(), 0);

    (live_bytes() - before, peak_bytes() - before)
}

#[test]
fn same_scenario_costs_the_same_on_any_image_size() {
    let results: Vec<(isize, isize)> = [(2, "scn_2m"), (64, "scn_64m"), (1024, "scn_1g")]
        .iter()
        .map(|(mib, name)| scenario_cost(name, mib * MIB))
        .collect();
    println!("(live, peak) for 2 MiB / 64 MiB / 1 GiB: {:?}", results);

    let budget = MEMORY_BUDGET as isize;
    for (live, peak) in &results {
        assert!(*live <= budget + 8 * 1024, "після сценарію: {live}");
        assert!(*peak <= budget + 256 * 1024, "пік: {peak}");
    }
    assert!(results.iter().all(|r| *r == results[0]), "залежить від розміру диска: {:?}", results);
}

#[test]
fn heavy_ops_do_not_grow_heap() {
    let mut fs = setup_with("heap_growth", 64 * MIB, None);
    fs.create_file("f", 0o644).unwrap();
    let base = live_bytes();
    for _ in 0..20 {
        let fd = fs.open_fd("f", R | W).unwrap();
        fs.write_fd(fd, &vec![1u8; 70 * BLOCK_SIZE]).unwrap();
        fs.close_fd(fd).unwrap();
        fs.truncate("f", 0).unwrap();
    }
    assert!(live_bytes() - base <= 8 * 1024, "heap виріс на {}", live_bytes() - base);
}

#[test]
fn image_is_never_loaded_into_memory_whole() {
    const IMAGE: u64 = 1024 * MIB;
    let mut fs = setup_with("never_whole", IMAGE, None);
    fs.mkdir("d", 0o755).unwrap();

    let base = live_bytes();
    reset_peak();

    fs.create_file("d/f", 0o644).unwrap();
    fs.write("d/f", 0, &vec![7u8; 8 * BLOCK_SIZE]).unwrap();
    fs.read("d/f", 0, 8 * BLOCK_SIZE).unwrap();
    fs.ls("d").unwrap();
    fs.unlink("d/f").unwrap();
    fs.rmdir("d").unwrap();

    let peak = peak_bytes() - base;
    println!("peak above base: {peak} bytes, image: {IMAGE} bytes");
    assert!(peak < 256 * 1024, "пік {peak} байт");
    assert!((peak as u64) < IMAGE / 1000);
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
