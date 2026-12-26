//! A chain of directories, one inside the other, far below what a path or a
//! recursive walk reaches. `edger-isolation` uses this file too.

use std::fs;
use std::path::{Path, PathBuf};

/// `<base>/deep`, `levels` directories counting itself, with an empty file
/// `end` in the last one. Dropping it removes what is left, one level at a time
/// from the top: the removal of `tempfile` calls itself for each level.
pub struct Chain {
    base: PathBuf,
}

impl Chain {
    pub fn new(base: &Path, levels: usize) -> Self {
        let chain = Self { base: base.into() };
        let (deep, up) = chain.places();
        fs::create_dir(&deep).unwrap();
        fs::write(deep.join("end"), "").unwrap();
        for _ in 1..levels {
            fs::create_dir(&up).unwrap();
            fs::rename(&deep, up.join("d")).unwrap();
            fs::rename(&up, &deep).unwrap();
        }
        chain
    }

    fn places(&self) -> (PathBuf, PathBuf) {
        (self.base.join("deep"), self.base.join(".up"))
    }
}

impl Drop for Chain {
    fn drop(&mut self) {
        let (deep, up) = self.places();
        while deep.join("d").is_dir() {
            fs::rename(deep.join("d"), &up).unwrap();
            fs::remove_dir(&deep).unwrap();
            fs::rename(&up, &deep).unwrap();
        }
        if deep.is_dir() {
            fs::remove_file(deep.join("end")).unwrap();
            fs::remove_dir(&deep).unwrap();
        }
    }
}
