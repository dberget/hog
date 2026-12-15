//! Exercise the real CLI with an isolated snapshot directory.
use std::fs;
use std::path::PathBuf;
use std::process::Command;

struct Fixture(PathBuf);

impl Fixture {
    fn new(name: &str) -> Self {
        let path = std::env::temp_dir().join(format!("hog-{name}-{}", std::process::id()));
        fs::create_dir(&path).unwrap();
        Self(path.canonicalize().unwrap())
    }

    fn run(&self, args: &[&str]) -> String {
        let out = Command::new(env!("CARGO_BIN_EXE_hog"))
            .env("HOG_HOME", self.0.join("state"))
            .args(args)
            .arg("--json")
            .current_dir(&self.0)
            .output()
            .unwrap();
        assert!(
            out.status.success(),
            "{}",
            String::from_utf8_lossy(&out.stderr)
        );
        String::from_utf8(out.stdout).unwrap()
    }
}

impl Drop for Fixture {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

#[test]
fn fast_preserves_counts_and_descendants_and_invalidates_on_replacement() {
    let f = Fixture::new("fast");
    let deps = f.0.join("root/node_modules");
    fs::create_dir_all(deps.join("package")).unwrap();
    // Above both the 10 MiB snapshot and 32 MiB change thresholds.
    fs::write(deps.join("package/big"), vec![0x5a; 33 << 20]).unwrap();
    let full = f.run(&["root"]);
    assert!(full.contains("\"files\": 1,"));
    for _ in 0..2 {
        let fast = f.run(&["--fast", "root"]);
        assert!(fast.contains("\"cached_subtrees\": 1,"), "{fast}");
        assert!(fast.contains("\"files\": 1,"));
        assert!(fast.contains("\"changed\": []"));
    }
    let full_again = f.run(&["--no-save", "root"]);
    assert!(full_again.contains("\"changed\": []"));
    let apparent = f.run(&["--fast", "--apparent", "root"]);
    assert!(apparent.contains("\"cached_subtrees\": 0,"));
    let cross = f.run(&["--fast", "--cross-mounts", "--no-save", "root"]);
    assert!(cross.contains("\"cached_subtrees\": 0,"));

    fs::rename(&deps, f.0.join("old")).unwrap();
    fs::create_dir(&deps).unwrap();
    fs::write(deps.join("one"), "one").unwrap();
    fs::write(deps.join("two"), "two").unwrap();
    let replaced = f.run(&["--fast", "root"]);
    assert!(replaced.contains("\"cached_subtrees\": 0,"));
    assert!(replaced.contains("\"files\": 2,"));
}

#[test]
fn legacy_history_orders_observations_and_keeps_distinct_prefixes() {
    let f = Fixture::new("hot");
    let dir = f.0.join("state/snapshots/test");
    fs::create_dir_all(&dir).unwrap();
    for (file, ts, size) in [(1, 200, 900_000_000), (2, 100, 800_000_000)] {
        let root = f.0.join("absent");
        let root = root.display();
        let data = format!(
            "#hog1\t{ts}\t{root}\n1000000000\t{root}/a\n{size}\t{root}/a/pkg\n500000000\t{root}/ab\n"
        );
        fs::write(dir.join(format!("{file}.tsv")), data).unwrap();
    }
    let hot = f.run(&["hot", "--no-save"]);
    assert!(hot.contains("/a/pkg\"") && hot.contains("/ab\""), "{hot}");
    assert!(!hot.contains("/a\""));
    assert!(hot.contains("\"prev_size\": 900000000"));
    assert!(hot.contains("\"seen\": 2,"));
}
