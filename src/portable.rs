//! portable mode: a `data/` dir beside the binary holds the slates, and tools
//! shipped next to it (fzf) win over the system ones
use std::{
    env::{self, current_exe, join_paths, split_paths, var_os},
    path::PathBuf,
};

fn exe_dir() -> Option<PathBuf> {
    current_exe().ok()?.parent().map(PathBuf::from)
}

/// `data/` beside the running binary, when it exists
pub(crate) fn data_dir() -> Option<PathBuf> {
    let dir = exe_dir()?.join("data");
    dir.is_dir().then_some(dir)
}

/// must run before any thread starts
pub(crate) fn init() {
    if data_dir().is_none() {
        return;
    }
    let Some(bin) = exe_dir() else { return };
    let mut paths = vec![bin];
    if let Some(p) = var_os("PATH") {
        paths.extend(split_paths(&p));
    }
    if let Ok(joined) = join_paths(paths) {
        // SAFETY: called first thing in main, still single threaded
        unsafe { env::set_var("PATH", joined) };
    }
}
