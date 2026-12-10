use file_system_project::{
    error::{FsError, Result},
    fs::Fs,
    path::resolve_full,
    raw_device::{BLOCK_SIZE, FileDevice},
    test_utils::{MIB, formatted_fs},
};

struct Rng(u64);

impl Rng {
    fn new(seed: u64) -> Self {
        Self(seed.wrapping_mul(0x9E37_79B9_7F4A_7C15) | 1)
    }

    fn next(&mut self) -> u64 {
        self.0 ^= self.0 << 13;
        self.0 ^= self.0 >> 7;
        self.0 ^= self.0 << 17;
        self.0
    }

    fn below(&mut self, n: u64) -> u64 {
        self.next() % n
    }

    fn pick<'a, T>(&mut self, items: &'a [T]) -> &'a T {
        &items[self.below(items.len() as u64) as usize]
    }
}

fn with_time_limit(limit: std::time::Duration, name: &str, body: fn()) {
    let (tx, rx) = std::sync::mpsc::channel();
    let handle = std::thread::spawn(move || {
        body();
        let _ = tx.send(());
    });
    match rx.recv_timeout(limit) {
        Ok(()) => handle.join().unwrap(),
        Err(std::sync::mpsc::RecvTimeoutError::Disconnected) => {
            if let Err(e) = handle.join() { std::panic::resume_unwind(e) }
        }
        Err(std::sync::mpsc::RecvTimeoutError::Timeout) => panic!("{name} ran for more than {limit:?}"),
    }
}

const BS: u64 = BLOCK_SIZE as u64;
const BOUNDARIES: [u64; 4] = [0, BS, 12 * BS, (12 + 1024) * BS];

fn offset_near_boundary(rng: &mut Rng) -> u64 {
    let base = *rng.pick(&BOUNDARIES);
    let delta = rng.below(2 * BS) as i64 - BS as i64;
    base.saturating_add_signed(delta)
}

fn check_against_model(fs: &mut Fs<FileDevice>, model: &[u8], ctx: &str) {
    let size = fs.stat_file("/f").unwrap().size;
    assert_eq!(size, model.len() as u64, "{ctx}: size");
    let data = fs.read("/f", 0, model.len()).unwrap();
    if let Some(i) = data.iter().zip(model).position(|(a, b)| a != b) {
        panic!("{ctx}: first differing byte at offset {i} (fs {}, model {})", data[i], model[i]);
    }
    assert_eq!(data.len(), model.len(), "{ctx}: read length");
}

#[test]
fn pp2_file_content_matches_a_byte_vector_model() {
    with_time_limit(std::time::Duration::from_secs(120), "pp2", pp2_body);
}

fn pp2_body() {
    for seed in 1..=4u64 {
        let (_image, mut fs) = formatted_fs(&format!("pp2_{seed}"), 32 * MIB);
        fs.create_file("/f", 0o644).unwrap();
        let mut model: Vec<u8> = Vec::new();
        let mut rng = Rng::new(seed);

        for step in 0..40 {
            let ctx = format!("seed {seed}, step {step}");
            if rng.below(4) == 0 {
                let new_size = if rng.below(2) == 0 && !model.is_empty() {
                    rng.below(model.len() as u64 + 1)
                } else {
                    offset_near_boundary(&mut rng)
                };
                fs.truncate("/f", new_size).unwrap();
                model.resize(new_size as usize, 0);
            } else {
                let offset = offset_near_boundary(&mut rng);
                let len = 1 + rng.below(3 * BS) as usize;
                let byte = 1 + rng.below(255) as u8;
                let data = vec![byte; len];
                assert_eq!(fs.write("/f", offset, &data), Ok(len as u64), "{ctx}: write");
                let end = offset as usize + len;
                if model.len() < end {
                    model.resize(end, 0);
                }
                model[offset as usize..end].copy_from_slice(&data);
            }
            check_against_model(&mut fs, &model, &ctx);
        }
        assert_eq!(fs.pool.in_use(), 0);
    }
}

#[cfg(unix)]
mod pp3 {
    use super::*;
    use std::path::{Path, PathBuf};

    const NAMES: [&str; 4] = ["a", "b", "c", "d"];
    const ALL_NAMES: [&str; 7] = ["a", "b", "c", "d", "l0", "l1", "l2"];

    #[derive(Clone)]
    enum Kind {
        Dir,
        File,
        Symlink(String),
    }

    struct Tree {
        nodes: Vec<(String, Kind)>,
    }

    fn join(parent: &str, name: &str) -> String {
        if parent.is_empty() { name.to_string() } else { format!("{parent}/{name}") }
    }

    fn random_target(rng: &mut Rng) -> String {
        let parts = 1 + rng.below(3);
        let comps: Vec<&str> = (0..parts)
            .map(|_| *rng.pick(&["a", "b", "c", "d", "l0", "l1", "l2", "..", "."]))
            .collect();
        let rel = comps.join("/");
        if rng.below(3) == 0 { format!("/{rel}") } else { rel }
    }

    fn random_tree(rng: &mut Rng) -> Tree {
        let mut nodes: Vec<(String, Kind)> = Vec::new();
        let mut dirs = vec![String::new()];
        for i in 0..14 {
            let parent = rng.pick(&dirs).clone();
            let name = if i % 3 == 2 { format!("l{}", rng.below(3)) } else { rng.pick(&NAMES).to_string() };
            let path = join(&parent, &name);
            if nodes.iter().any(|(p, _)| *p == path) {
                continue;
            }
            let kind = match rng.below(3) {
                _ if name.starts_with('l') => Kind::Symlink(random_target(rng)),
                0 => Kind::File,
                _ => Kind::Dir,
            };
            if matches!(kind, Kind::Dir) {
                dirs.push(path.clone());
            }
            nodes.push((path, kind));
        }
        Tree { nodes }
    }

    fn build_image(fs: &mut Fs<FileDevice>, tree: &Tree) {
        for (path, kind) in &tree.nodes {
            let p = format!("/{path}");
            match kind {
                Kind::Dir => fs.mkdir(&p, 0o755).map(|_| ()),
                Kind::File => fs.create_file(&p, 0o644).map(|_| ()),
                Kind::Symlink(t) => fs.symlink(t, &p).map(|_| ()),
            }
            .unwrap();
        }
    }

    fn build_host(root: &Path, tree: &Tree) {
        std::fs::create_dir_all(root).unwrap();
        for (path, kind) in &tree.nodes {
            let p = root.join(path);
            match kind {
                Kind::Dir => std::fs::create_dir(&p).unwrap(),
                Kind::File => drop(std::fs::File::create(&p).unwrap()),
                Kind::Symlink(t) => {
                    let target = match t.strip_prefix('/') {
                        Some(rel) => root.join(rel),
                        None => PathBuf::from(t),
                    };
                    std::os::unix::fs::symlink(target, &p).unwrap();
                }
            }
        }
    }

    fn random_path(rng: &mut Rng) -> String {
        let parts = 1 + rng.below(5);
        let comps: Vec<&str> = (0..parts)
            .map(|_| *rng.pick(&["a", "b", "c", "d", "l0", "l1", "l2", "..", "."]))
            .collect();
        format!("/{}", comps.join("/"))
    }

    #[derive(Debug, PartialEq)]
    enum Outcome {
        Found(String),
        Err(FsError),
    }

    #[cfg(target_os = "linux")]
    const ELOOP: i32 = 40;
    #[cfg(not(target_os = "linux"))]
    const ELOOP: i32 = 62;

    fn host_resolve(root: &Path, path: &str) -> Option<Outcome> {
        let full = root.join(path.trim_start_matches('/'));
        if let Err(e) = std::fs::metadata(&full) {
            return Some(Outcome::Err(match e.raw_os_error() {
                Some(2) => FsError::ENOENT,
                Some(20) => FsError::ENOTDIR,
                Some(code) if code == ELOOP => FsError::ELOOP,
                _ => return None,
            }));
        }
        let c = std::fs::canonicalize(&full).ok()?;
        let root = std::fs::canonicalize(root).unwrap();
        let rel = c.strip_prefix(&root).ok()?;
        Some(Outcome::Found(rel.to_string_lossy().into_owned()))
    }

    fn image_resolve(fs: &mut Fs<FileDevice>, path: &str) -> Result<u32> {
        resolve_full(&mut fs.device, &fs.pool, &mut fs.superblock, fs.cwd, &fs.current_user, path)
    }

    #[test]
    fn pp3_path_resolution_matches_the_host_file_system() {
        super::with_time_limit(std::time::Duration::from_secs(120), "pp3", pp3_body);
    }

    fn pp3_body() {
        let base = std::env::temp_dir().join(format!("fs_pp3_{}", std::process::id()));
        let mut compared = 0;

        for seed in 1..=30u64 {
            let mut rng = Rng::new(seed);
            let tree = random_tree(&mut rng);

            let (_image, mut fs) = formatted_fs(&format!("pp3_{seed}"), 4 * MIB);
            build_image(&mut fs, &tree);
            let host_a = base.join(format!("{seed}/one/root"));
            let host_b = base.join(format!("{seed}/two/x/root"));
            build_host(&host_a, &tree);
            build_host(&host_b, &tree);
            for dir in [format!("{seed}/one"), format!("{seed}")] {
                for name in ALL_NAMES {
                    let _ = std::fs::write(base.join(&dir).join(name), b"escape marker");
                }
            }
            for dir in [format!("{seed}/two/x"), format!("{seed}/two")] {
                for name in ALL_NAMES {
                    let _ = std::fs::create_dir(base.join(&dir).join(name));
                }
            }

            for _ in 0..200 {
                let path = random_path(&mut rng);
                let (Some(expected), Some(other)) = (host_resolve(&host_a, &path), host_resolve(&host_b, &path)) else {
                    continue;
                };
                if expected != other {
                    continue;
                }
                let got = match image_resolve(&mut fs, &path) {
                    Ok(id) => {
                        let name = match &expected {
                            Outcome::Found(rel) => format!("/{rel}"),
                            Outcome::Err(_) => String::from("?"),
                        };
                        let same = image_resolve(&mut fs, &name).ok() == Some(id);
                        if same { expected_found(&expected) } else { Outcome::Found(format!("inode {id}")) }
                    }
                    Err(e) => Outcome::Err(e),
                };
                assert_eq!(got, expected, "seed {seed}, path {path}");
                compared += 1;
            }
        }
        let _ = std::fs::remove_dir_all(&base);
        assert!(compared > 3000, "too few comparable paths: {compared}");
    }

    fn expected_found(expected: &Outcome) -> Outcome {
        match expected {
            Outcome::Found(rel) => Outcome::Found(rel.clone()),
            Outcome::Err(e) => Outcome::Found(format!("{e:?}")),
        }
    }
}