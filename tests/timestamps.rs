use file_system_project::{
    fs::Fs,
    inode::set_test_clock,
    raw_device::FileDevice,
    test_utils::{MIB, TempImage, formatted_fs},
};

const BEFORE: u64 = 1000;
const DURING: u64 = 2000;

type Op = fn(&mut Fs<FileDevice>);

fn setup(name: &str) -> (TempImage, Fs<FileDevice>) {
    set_test_clock(Some(BEFORE));
    let (image, mut fs) = formatted_fs(name, 4 * MIB);
    fs.mkdir("/d", 0o755).unwrap();
    fs.mkdir("/e", 0o755).unwrap();
    fs.create_file("/d/f", 0o644).unwrap();
    fs.write("/d/f", 0, b"hello").unwrap();
    fs.create_file("/d/g", 0o644).unwrap();
    (image, fs)
}

fn times(fs: &mut Fs<FileDevice>, path: &str) -> (u64, u64) {
    let i = fs.stat_file(path).unwrap();
    (i.mtime, i.ctime)
}

#[test]
fn every_operation_sets_the_documented_timestamps_of_the_file() {
    let cases: [(&str, Op, &str, (u64, u64)); 11] = [
        ("rename", |fs| fs.rename("/d/f", "/d/f2").unwrap(), "/d/f2", (BEFORE, DURING)),
        ("move_file", |fs| fs.move_file("/d/f", "/e/f").unwrap(), "/e/f", (BEFORE, DURING)),
        ("rename_replace", |fs| fs.rename_replace("/d/f", "/d/g").unwrap(), "/d/g", (BEFORE, DURING)),
        ("link", |fs| fs.link("/d/f", "/e/l").unwrap(), "/d/f", (BEFORE, DURING)),
        ("unlink of a second name", |fs| { set_test_clock(Some(BEFORE)); fs.link("/d/f", "/e/l").unwrap(); set_test_clock(Some(DURING)); fs.unlink("/e/l").unwrap() }, "/d/f", (BEFORE, DURING)),
        ("chmod", |fs| fs.chmod("/d/f", 0o600).unwrap(), "/d/f", (BEFORE, DURING)),
        ("chown", |fs| fs.chown("/d/f", 5, 5).unwrap(), "/d/f", (BEFORE, DURING)),
        ("write", |fs| { fs.write("/d/f", 0, b"x").unwrap(); }, "/d/f", (DURING, DURING)),
        ("truncate to a new size", |fs| fs.truncate("/d/f", 2).unwrap(), "/d/f", (DURING, DURING)),
        ("truncate to the same size", |fs| fs.truncate("/d/f", 5).unwrap(), "/d/f", (BEFORE, BEFORE)),
        ("utimes", |fs| fs.utimes("/d/f", 777).unwrap(), "/d/f", (777, DURING)),
    ];

    for (i, (name, op, path, expected)) in cases.into_iter().enumerate() {
        let (_image, mut fs) = setup(&format!("ts_file_{i}"));
        set_test_clock(Some(DURING));
        op(&mut fs);
        assert_eq!(times(&mut fs, path), expected, "{name}: (mtime, ctime) of {path}");
        set_test_clock(None);
    }
}

#[test]
fn a_move_changes_both_times_of_both_parent_directories() {
    let (_image, mut fs) = setup("ts_parents");
    set_test_clock(Some(DURING));
    fs.move_file("/d/f", "/e/f").unwrap();
    assert_eq!(times(&mut fs, "/d"), (DURING, DURING), "old parent lost an entry");
    assert_eq!(times(&mut fs, "/e"), (DURING, DURING), "new parent got an entry");
    set_test_clock(None);
}
