use aes_gcm::{
    Aes256Gcm, Nonce,
    aead::{Aead, KeyInit},
};
use anyhow::{Context, Result, bail};
use argon2::{Algorithm, Argon2, Params, Version};
use std::{
    cmp::Reverse,
    env::var_os,
    fs::{self, DirBuilder, OpenOptions},
    io::Write,
    os::unix::fs::{DirBuilderExt, OpenOptionsExt},
    path::{Path, PathBuf},
    time::SystemTime,
};
use zeroize::Zeroizing;

use crate::{config::Config, entry::Entry};

const SALT_LEN: usize = 16;
const NONCE_LEN: usize = 12;
const TAG_LEN: usize = 16;
pub(crate) const DEFAULT_NAME: &str = "eye";
// m KiB, t, p. not stored in the file: `open` also tries LEGACY, and the next save upgrades
#[cfg(not(test))]
const ARGON: (u32, u32, u32) = (19 * 1024, 2, 1);
#[cfg(test)]
const ARGON: (u32, u32, u32) = (64, 1, 1);
const LEGACY: (u32, u32, u32) = (64 * 1024, 3, 1);

/// an unlocked slate: decrypted entries plus what is needed to re-encrypt them
pub(crate) struct Slate {
    pub(crate) path: PathBuf,
    pass: Zeroizing<String>,
    pub(crate) config: Config,
    pub(crate) entries: Vec<Entry>,
}

/// plaintext inside the slate; older slates hold only the entry list
#[derive(serde::Deserialize)]
#[serde(untagged)]
enum Stored {
    Full {
        #[serde(default)]
        config: Box<Config>,
        entries: Vec<Entry>,
    },
    Legacy(Vec<Entry>),
}

pub(crate) fn dir() -> Result<PathBuf> {
    if let Some(d) = crate::portable::data_dir() {
        return Ok(d);
    }
    let home = var_os("HOME")
        .or_else(|| var_os("XDG_DATA_HOME"))
        .context("neither $HOME nor $XDG_DATA_HOME is set")?;
    Ok(PathBuf::from(home).join(".sheikah"))
}

/// `name` is either a bare slate name inside `~/.sheikah/` or a path
fn named(name: &str) -> Result<PathBuf> {
    if name.contains('/') {
        Ok(PathBuf::from(name))
    } else {
        Ok(dir()?.join(name))
    }
}

/// target path for `init`: the given name/path, else `~/.sheikah/eye`
pub(crate) fn init_path(name: Option<&str>) -> Result<PathBuf> {
    named(name.unwrap_or(DEFAULT_NAME))
}

/// every slate in `~/.sheikah/`, sorted
pub(crate) fn all() -> Result<Vec<PathBuf>> {
    let dir = dir()?;
    let mut slates: Vec<PathBuf> = fs::read_dir(&dir)
        .with_context(|| format!("cannot read {} (run `sheikah init` first)", dir.display()))?
        .filter_map(|e| e.ok().map(|e| e.path()))
        .filter(|p| p.is_file() && p.extension().is_none_or(|e| e != "bak"))
        .collect();
    slates.sort();
    Ok(slates)
}

fn file_name(p: &Path) -> String {
    p.file_name()
        .map(|f| f.to_string_lossy().into_owned())
        .unwrap_or_default()
}

fn pick_slate(slates: &[PathBuf], query: &str) -> Result<PathBuf> {
    let lines: Vec<(usize, String)> = slates
        .iter()
        .enumerate()
        .map(|(i, p)| (i, file_name(p)))
        .collect();
    Ok(slates[crate::ui::choose(&lines, query)?].clone())
}

/// existing slate: the given name/path or a unique name prefix, else the only slate in
/// `~/.sheikah/`. ambiguity opens fzf
pub(crate) fn resolve(name: Option<&str>) -> Result<PathBuf> {
    if let Some(n) = name {
        let p = named(n)?;
        if p.is_file() {
            return Ok(p);
        }
        if !n.contains('/') {
            let hits: Vec<PathBuf> = all()
                .unwrap_or_default()
                .into_iter()
                .filter(|s| file_name(s).starts_with(n))
                .collect();
            match hits.as_slice() {
                [] => {}
                [one] => return Ok(one.clone()),
                many => return pick_slate(many, n),
            }
        }
        bail!("no slate at {}", p.display());
    }

    match all()?.as_slice() {
        [only] => Ok(only.clone()),
        [] => bail!("no slate in {} (run `sheikah init`)", dir()?.display()),
        many => pick_slate(many, ""),
    }
}

/// `<slate>.1.bak` ..= `<slate>.N.bak`, at least one slot
fn backup_slots(path: &Path, keep: usize) -> Vec<PathBuf> {
    let name = file_name(path);
    (1..=keep.max(1))
        .map(|n| path.with_file_name(format!("{name}.{n}.bak")))
        .collect()
}

fn mtime(p: &Path) -> Option<SystemTime> {
    fs::metadata(p).and_then(|m| m.modified()).ok()
}

/// existing backups of a slate, newest first: every `<slate>.N.bak`, so slots left over
/// from a larger `backup.keep` still show, plus the pre-0.2 `<slate>.bak`
pub(crate) fn backups(path: &Path) -> Vec<(PathBuf, SystemTime)> {
    let name = file_name(path);
    let dir = path
        .parent()
        .filter(|p| !p.as_os_str().is_empty())
        .unwrap_or(Path::new("."));
    let is_backup = |f: &str| {
        f.strip_prefix(&name)
            .and_then(|r| r.strip_prefix('.'))
            .and_then(|r| r.strip_suffix("bak"))
            .is_some_and(|n| {
                n.is_empty()
                    || n.strip_suffix('.')
                        .is_some_and(|d| d.parse::<usize>().is_ok())
            })
    };
    let mut found: Vec<(PathBuf, SystemTime)> = fs::read_dir(dir)
        .into_iter()
        .flatten()
        .filter_map(|e| e.ok().map(|e| e.path()))
        .filter(|p| is_backup(&file_name(p)))
        .filter_map(|p| mtime(&p).map(|t| (p, t)))
        .collect();
    found.sort_by_key(|b| Reverse(b.1));
    found
}

/// first free slot, else the oldest. slots get overwritten, never deleted: `chattr +a`
fn next_backup(path: &Path, keep: usize) -> PathBuf {
    let slots = backup_slots(path, keep);
    match slots.iter().find(|p| !p.exists()) {
        Some(free) => free.clone(),
        None => slots
            .into_iter()
            .min_by_key(|p| mtime(p))
            .expect("at least one slot"),
    }
}

fn parse(plain: &[u8]) -> Result<(Config, Vec<Entry>)> {
    Ok(
        match serde_json::from_slice(plain).context("slate contents are malformed")? {
            Stored::Full { config, entries } => (*config, entries),
            Stored::Legacy(entries) => (Config::default(), entries),
        },
    )
}

/// config & entries of a slate or backup file, without making it the live slate
pub(crate) fn peek(path: &Path, pass: &str) -> Result<(Config, Vec<Entry>)> {
    let blob = fs::read(path).with_context(|| format!("cannot read {}", path.display()))?;
    parse(&open(pass, &blob)?.0)
}

/// replaces the slate with `backup` if `pass` opens it; the current slate becomes a backup
pub(crate) fn restore(path: &Path, backup: &Path, pass: &str, keep: usize) -> Result<()> {
    let blob = fs::read(backup).with_context(|| format!("cannot read {}", backup.display()))?;
    open(pass, &blob)?;
    let _guard = crate::signal::Critical::enter();
    write_file(&next_backup(path, keep), &fs::read(path)?)?;
    write_file(path, &blob)
}

/// the slate, then every backup of it
pub(crate) fn files(path: &Path) -> Vec<PathBuf> {
    let used = path.with_file_name(format!("{}.used.bak", file_name(path)));
    std::iter::once(path.to_path_buf())
        .chain(backups(path).into_iter().map(|(p, _)| p))
        .chain(used.exists().then_some(used))
        .collect()
}

/// deletes `files`, stopping at the first one that fails
pub(crate) fn remove(files: &[PathBuf]) -> Result<()> {
    let _guard = crate::signal::Critical::enter();
    for f in files {
        match fs::remove_file(f) {
            Ok(()) => {}
            Err(e) if e.kind() == std::io::ErrorKind::PermissionDenied => {
                let dir = f.parent().unwrap_or(Path::new("."));
                bail!(
                    "cannot delete {}, {} is protected: run `sudo chattr -a {}` first",
                    f.display(),
                    dir.display(),
                    dir.display()
                );
            }
            Err(e) => return Err(e).with_context(|| format!("cannot delete {}", f.display())),
        }
    }
    Ok(())
}

fn derive_key(pass: &str, salt: &[u8], (m, t, p): (u32, u32, u32)) -> Result<Zeroizing<[u8; 32]>> {
    let params = Params::new(m, t, p, Some(32)).map_err(|e| anyhow::anyhow!("argon2: {e}"))?;
    let mut key = Zeroizing::new([0u8; 32]);
    Argon2::new(Algorithm::Argon2id, Version::V0x13, params)
        .hash_password_into(pass.as_bytes(), salt, key.as_mut())
        .map_err(|e| anyhow::anyhow!("argon2: {e}"))?;
    Ok(key)
}

/// `[salt 16B][nonce 12B][ciphertext + 16B gcm tag]`
pub(crate) fn seal(pass: &str, plain: &[u8]) -> Result<Vec<u8>> {
    let mut salt = [0u8; SALT_LEN];
    let mut nonce = [0u8; NONCE_LEN];
    rand::fill(&mut salt);
    rand::fill(&mut nonce);

    let key = derive_key(pass, &salt, ARGON)?;
    let cipher = Aes256Gcm::new_from_slice(key.as_ref()).expect("32 byte key");
    let ct = cipher
        .encrypt(&Nonce::from(nonce), plain)
        .map_err(|_| anyhow::anyhow!("encryption failed"))?;

    let mut out = Vec::with_capacity(SALT_LEN + NONCE_LEN + ct.len());
    out.extend_from_slice(&salt);
    out.extend_from_slice(&nonce);
    out.extend_from_slice(&ct);
    Ok(out)
}

/// decrypted plaintext, and whether it was sealed with the slower LEGACY params
pub(crate) fn open(pass: &str, blob: &[u8]) -> Result<(Zeroizing<Vec<u8>>, bool)> {
    if blob.len() < SALT_LEN + NONCE_LEN + TAG_LEN {
        bail!("slate file is truncated or not a sheikah slate");
    }
    let (salt, rest) = blob.split_at(SALT_LEN);
    let (nonce, ct) = rest.split_at(NONCE_LEN);
    let nonce: [u8; NONCE_LEN] = nonce.try_into().expect("12 byte nonce");

    for params in [ARGON, LEGACY] {
        let key = derive_key(pass, salt, params)?;
        let cipher = Aes256Gcm::new_from_slice(key.as_ref()).expect("32 byte key");
        if let Ok(plain) = cipher.decrypt(&Nonce::from(nonce), ct) {
            return Ok((Zeroizing::new(plain), params == LEGACY));
        }
    }
    bail!("wrong master password or corrupted slate")
}

/// create `~/.sheikah/` (0700) and an empty slate file (0600)
pub(crate) fn init(path: &Path, pass: &str) -> Result<()> {
    if path.exists() {
        bail!("refusing to overwrite existing file: {}", path.display());
    }
    if let Some(parent) = path.parent().filter(|p| !p.as_os_str().is_empty()) {
        DirBuilder::new()
            .recursive(true)
            .mode(0o700)
            .create(parent)
            .with_context(|| format!("cannot create {}", parent.display()))?;
    }

    let blob = seal(pass, b"[]")?;
    let mut f = OpenOptions::new()
        .create_new(true)
        .write(true)
        .mode(0o600)
        .open(path)
        .with_context(|| format!("cannot create {}", path.display()))?;
    f.write_all(&blob)?;
    f.sync_all()?;
    Ok(())
}

impl Slate {
    pub(crate) fn load(path: PathBuf, pass: Zeroizing<String>) -> Result<Self> {
        let blob = fs::read(&path).with_context(|| format!("cannot read {}", path.display()))?;
        let (plain, legacy) = open(&pass, &blob)?;
        let (config, entries) = parse(&plain)?;
        let slate = Slate {
            path,
            pass,
            config,
            entries,
        };
        if legacy {
            slate.save()?;
        }
        Ok(slate)
    }

    /// re-encrypts with a fresh salt + nonce.
    ///
    /// writes in place (after copying the old file to a backup slot) instead of
    /// tmp + rename, since rename cannot replace files in a `chattr +a` dir
    pub(crate) fn save(&self) -> Result<()> {
        self.write(&next_backup(&self.path, self.config.backup.keep))
    }

    /// like `save`, but the old file goes to `<slate>.used.bak` instead of a rotating slot,
    /// so read-only stamps (`used`) never push real backups out
    pub(crate) fn save_used(&self) -> Result<()> {
        self.write(
            &self
                .path
                .with_file_name(format!("{}.used.bak", file_name(&self.path))),
        )
    }

    fn write(&self, backup: &Path) -> Result<()> {
        let plain = Zeroizing::new(serde_json::to_vec(&serde_json::json!({
            "config": self.config,
            "entries": self.entries,
        }))?);
        let blob = seal(&self.pass, &plain)?;

        let _guard = crate::signal::Critical::enter();
        write_file(backup, &fs::read(&self.path)?)?;
        write_file(&self.path, &blob)
    }

    pub(crate) fn rekey(&mut self, new_pass: Zeroizing<String>) -> Result<()> {
        self.pass = new_pass;
        self.save()
    }
}

fn write_file(path: &Path, data: &[u8]) -> Result<()> {
    let mut f = OpenOptions::new()
        .create(true)
        .write(true)
        .truncate(true)
        .mode(0o600)
        .open(path)
        .with_context(|| format!("cannot write {}", path.display()))?;
    f.write_all(data)?;
    f.sync_all()?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn tmp(name: &str) -> PathBuf {
        let p = std::env::temp_dir().join(format!("sheikah-test-{}-{name}", std::process::id()));
        cleanup(&p);
        p
    }

    fn cleanup(p: &Path) {
        let _ = fs::remove_file(p);
        for (b, _) in backups(p) {
            let _ = fs::remove_file(b);
        }
    }

    #[test]
    fn seal_open_round_trip() {
        let blob = seal("hunter2", b"[]").unwrap();
        assert_eq!(blob.len(), SALT_LEN + NONCE_LEN + 2 + TAG_LEN);
        assert_eq!(open("hunter2", &blob).unwrap().0.as_slice(), b"[]");
        assert!(open("wrong", &blob).is_err());
    }

    #[test]
    fn fresh_salt_and_nonce_each_seal() {
        let a = seal("pw", b"x").unwrap();
        let b = seal("pw", b"x").unwrap();
        assert_ne!(a[..SALT_LEN + NONCE_LEN], b[..SALT_LEN + NONCE_LEN]);
    }

    #[test]
    fn init_save_load_rekey() {
        let path = tmp("slate");
        init(&path, "old").unwrap();
        assert!(init(&path, "old").is_err());

        let mut v = Slate::load(path.clone(), Zeroizing::new("old".into())).unwrap();
        assert!(v.entries.is_empty());
        v.entries.push(Entry::new("github".into(), "s3cret".into()));
        v.save().unwrap();

        let mut v = Slate::load(path.clone(), Zeroizing::new("old".into())).unwrap();
        assert_eq!(v.entries[0].service, "github");
        assert_eq!(v.entries[0].password, "s3cret");

        v.rekey(Zeroizing::new("new".into())).unwrap();
        assert!(Slate::load(path.clone(), Zeroizing::new("old".into())).is_err());
        let v = Slate::load(path.clone(), Zeroizing::new("new".into())).unwrap();
        assert_eq!(v.entries.len(), 1);

        cleanup(&path);
    }

    #[test]
    fn files_then_remove() {
        let path = tmp("remove");
        init(&path, "pw").unwrap();
        let v = Slate::load(path.clone(), Zeroizing::new("pw".into())).unwrap();
        v.save().unwrap();
        v.save_used().unwrap();
        let f = files(&path);
        assert_eq!(f.len(), 3);
        assert_eq!(f[0], path);
        remove(&f).unwrap();
        assert!(f.iter().all(|p| !p.exists()));
    }

    #[test]
    fn backups_rotate_and_restore() {
        let path = tmp("rotate");
        init(&path, "pw").unwrap();
        let keep = 3;
        let mut v = Slate::load(path.clone(), Zeroizing::new("pw".into())).unwrap();
        v.config.backup.keep = keep;
        for i in 0..keep + 2 {
            v.entries.push(Entry::new(format!("s{i}"), "x".into()));
            v.save().unwrap();
            // slots rotate by mtime
            std::thread::sleep(std::time::Duration::from_millis(20));
        }
        let baks = backups(&path);
        assert_eq!(baks.len(), keep);

        let newest = &baks[0].0;
        assert!(restore(&path, newest, "wrong", keep).is_err());
        restore(&path, newest, "pw", keep).unwrap();
        let v = Slate::load(path.clone(), Zeroizing::new("pw".into())).unwrap();
        assert_eq!(v.entries.len(), keep + 1);
        assert_eq!(backups(&path).len(), keep);

        cleanup(&path);
    }
}
