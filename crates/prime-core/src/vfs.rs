//! In-memory DOS filesystem over the committed `workspace/` tree.
//!
//! The firmware spends its first million instructions asking the service layer
//! what is on Disk `A:`/`C:` — `_wfindfirst`, `_wfindnext`, `_OpenFile`,
//! `_filesize` — and until now that layer answered from a five-entry table with
//! no bytes behind it (`crates/prime-core/src/svc.rs`, "The file table,
//! honestly"). The tree the reference serves lives in
//! `refs/primeshim/runtime/prime_data` (read-only evidence) and is committed
//! here as `workspace/`, exactly as the plan requires, so a boot has real
//! directories, real names and real file sizes to enumerate.
//!
//! # Why a host walk is allowed here and nowhere else
//!
//! Reading the tree is host I/O, which `prime-core` forbids inside a running
//! machine. [`Vfs::from_dir`] performs the walk **once, on load**, and hands
//! back a plain value: after that, every lookup is a map lookup and no service
//! can reach the host. That is the same split the loader makes with the firmware
//! image: bytes enter at the boundary, the emulated machine only sees the result.
//!
//! # Names
//!
//! Keys are normalised DOS paths — ASCII upper case, `\` separators, no leading
//! or trailing separator, and no `X:` prefix (the drive is the first component,
//! so `A:\WINDOW\SYSTEM\SDKLIB.DLL` and `a:/window/system/sdklib.dll` are one
//! key, review focus 2 and 4). Lookup is therefore case-insensitive without a
//! second index. Nothing here invents 8.3 aliases: `SDKLIB.DL~` is not a name
//! that exists, and the file that *is* there answers to its real name. The 8.3
//! question the firmware actually asks — how a long name is reported in a fixed
//! 11-byte DOS field — is answered in [`Entry::name`], at the point where the
//! field exists.
//!
//! # Identity
//!
//! [`Vfs::fingerprint`] is the workspace half of the replay feed: it folds every
//! directory and file through [`crate::feed::Fnv64::workspace_entry`], the same
//! function `Feed::workspace_fnv` is pinned with, so a feed recorded against
//! another tree is refused instead of replayed (review focus 5).

use crate::feed::Fnv64;
use std::collections::{BTreeMap, BTreeSet};
use std::io;
use std::path::Path;

/// Bytes of a DOS name field: 11 characters of `name.ext` plus a terminator.
pub const NAME_BYTES: usize = 12;

/// One directory entry, in the form the guest's find-first/find-next handler
/// needs: a fixed-width name, whether it is a directory, and its size.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Entry {
    /// The entry's name in upper case, NUL-padded to [`NAME_BYTES`]. A name
    /// longer than the field is truncated *here only*: the store keeps the full
    /// name and [`Vfs::resolve`] matches it, so truncation can never make a file
    /// unreachable, only less printable. (The workspace's long names are the
    /// `.hpappdir` directories and the `.hpapp` programs inside them.)
    pub name: [u8; NAME_BYTES],
    /// True for a directory.
    pub is_dir: bool,
    /// File size in bytes; 0 for directories.
    pub size: u32,
}

impl Entry {
    /// The name as text, without the NUL padding.
    pub fn name_str(&self) -> &str {
        let end = self.name.iter().position(|b| *b == 0).unwrap_or(NAME_BYTES);
        std::str::from_utf8(&self.name[..end]).unwrap_or("")
    }
}

/// A loaded disk tree: the files, the directories, and nothing else.
#[derive(Debug)]
pub struct Vfs {
    /// Normalised DOS path → file bytes.
    files: BTreeMap<String, Vec<u8>>,
    /// Normalised DOS paths of every directory, including `""` for the root.
    dirs: BTreeSet<String>,
    /// Normalised path → its last component as it was spelled on creation.
    /// Lookup ignores case, but enumeration must not: the firmware matches its
    /// own extensions (`.hpapp`, `.hpprgm`) case-sensitively.
    names: BTreeMap<String, String>,
    /// Counts changes since loading; see [`Vfs::version`].
    version: u64,
}

/// First bytes of a disk archive ([`Vfs::to_archive`]).
const ARCHIVE_MAGIC: &[u8; 8] = b"PRIMEDSK";

impl Vfs {
    /// Load a tree from the host. Walks once; the result owns its bytes.
    pub fn from_dir(root: &Path) -> io::Result<Vfs> {
        let mut vfs = Vfs::empty();
        vfs.walk(root, "")?;
        Ok(vfs)
    }

    fn empty() -> Vfs {
        Vfs {
            files: BTreeMap::new(),
            // The tree root is a real DOS directory even though it has no name.
            dirs: BTreeSet::from([String::new()]),
            names: BTreeMap::new(),
            version: 0,
        }
    }

    /// Changes whenever the guest changes the disks, so a host knows when there
    /// is something new to save.
    pub fn version(&self) -> u64 {
        self.version
    }

    /// Pack the disks (or only drive `drive`) into one byte string: the magic,
    /// then per entry, parents first, `kind u8 (0 directory, 1 file)`,
    /// `path length u32`, UTF-8 path, `size u32`, contents. Little-endian.
    pub fn to_archive(&self, drive: Option<char>) -> Vec<u8> {
        let mut out = ARCHIVE_MAGIC.to_vec();
        let mut keys: Vec<&String> = self.dirs.iter().chain(self.files.keys()).collect();
        keys.sort();
        for key in keys {
            let wanted = drive.is_none_or(|d| key.starts_with(d.to_ascii_uppercase()));
            if key.is_empty() || !wanted {
                continue;
            }
            let path = self.spelled(key);
            let file = self.files.get(key);
            out.push(file.is_some() as u8);
            out.extend((path.len() as u32).to_le_bytes());
            out.extend(path.as_bytes());
            let bytes = file.map_or(&[][..], Vec::as_slice);
            out.extend((bytes.len() as u32).to_le_bytes());
            out.extend(bytes);
        }
        out
    }

    /// Unpack [`Vfs::to_archive`]. `None` for anything malformed.
    pub fn from_archive(archive: &[u8]) -> Option<Vfs> {
        fn take<'a>(rest: &mut &'a [u8], n: usize) -> Option<&'a [u8]> {
            let (head, tail) = rest.split_at_checked(n)?;
            *rest = tail;
            Some(head)
        }
        fn sized<'a>(rest: &mut &'a [u8]) -> Option<&'a [u8]> {
            let n = u32::from_le_bytes(take(rest, 4)?.try_into().ok()?);
            take(rest, n as usize)
        }
        let mut rest = archive.strip_prefix(ARCHIVE_MAGIC)?;
        let mut vfs = Vfs::empty();
        while !rest.is_empty() {
            let is_file = take(&mut rest, 1)?[0] != 0;
            let path = std::str::from_utf8(sized(&mut rest)?).ok()?;
            let bytes = sized(&mut rest)?;
            let key = normalise(path)?;
            let parent = split_parent(&key).map_or("", |(parent, _)| parent);
            if !vfs.dirs.contains(parent) {
                return None;
            }
            vfs.names.insert(key.clone(), last_component(path).to_string());
            if is_file {
                vfs.files.insert(key, bytes.to_vec());
            } else {
                vfs.dirs.insert(key);
            }
        }
        Some(vfs)
    }

    /// Replace every drive that `other` has with its version of it.
    pub fn adopt(&mut self, other: Vfs) {
        let drive = |key: &str| key.split('\\').next().unwrap_or("").to_string();
        let keep = |key: &str| key.is_empty() || !other.dirs.contains(&drive(key));
        self.files.retain(|key, _| keep(key));
        self.names.retain(|key, _| keep(key));
        self.dirs.retain(|key| keep(key));
        self.files.extend(other.files);
        self.names.extend(other.names);
        self.dirs.extend(other.dirs);
        self.version += 1;
    }

    /// A normalised path in the spelling its components were created with.
    fn spelled(&self, key: &str) -> String {
        let ends = key.match_indices('\\').map(|(i, _)| i).chain([key.len()]);
        let name = |end: usize| {
            let part = &key[..end];
            self.names.get(part).map_or(last_component(part), String::as_str)
        };
        ends.map(name).collect::<Vec<_>>().join("\\")
    }

    fn walk(&mut self, abs: &Path, rel: &str) -> io::Result<()> {
        let mut items = Vec::new();
        for entry in std::fs::read_dir(abs)? {
            items.push(entry?);
        }
        // Read the directory in name order so a walk is reproducible even
        // before the BTreeMap sorts the results.
        items.sort_by_key(|entry| entry.file_name());
        for entry in items {
            let name = match entry.file_name().into_string() {
                Ok(name) => name,
                Err(raw) => {
                    // A lossy name would hash differently from the bytes on
                    // disk; refuse instead of recording a tree we cannot name.
                    return Err(io::Error::new(
                        io::ErrorKind::InvalidData,
                        format!("workspace entry {raw:?} in {} is not valid UTF-8", abs.display()),
                    ));
                }
            };
            let kind = entry.file_type()?;
            if rel.is_empty() && !is_drive(&name, kind.is_dir()) {
                // The tree root holds drives only (`A`, `C`). Anything else
                // there is repository documentation — `workspace/README.md` is
                // the obvious one — and must never reach the guest, or editing
                // a README would change what the disks contain.
                continue;
            }
            let key = if rel.is_empty() {
                normalise(&name)
            } else {
                normalise(&format!("{rel}\\{name}"))
            };
            let Some(key) = key else {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidData,
                    format!("workspace entry {name:?} in {} is not a DOS name", abs.display()),
                ));
            };
            self.names.insert(key.clone(), name);
            if kind.is_dir() {
                self.dirs.insert(key.clone());
                self.walk(&entry.path(), &key)?;
            } else if kind.is_file() {
                let bytes = std::fs::read(entry.path())?;
                self.files.insert(key, bytes);
            }
            // Anything else (a symlink, a device) is not part of a DOS disk.
        }
        Ok(())
    }

    /// The tree's identity: [`Fnv64`] over every entry, in ascending path order.
    ///
    /// Equal to [`crate::feed::WORKSPACE_FNV`] for the committed tree, and to
    /// `Feed::default_for_boot().workspace_fnv` always — one function, one byte
    /// layout ([`Fnv64::workspace_entry`]), so the two cannot drift.
    pub fn fingerprint(&self) -> u64 {
        let mut all: Vec<(&str, Option<&[u8]>)> = Vec::new();
        for dir in &self.dirs {
            all.push((dir.as_str(), None));
        }
        for (path, bytes) in &self.files {
            all.push((path.as_str(), Some(bytes.as_slice())));
        }
        // Sorting the union (not the two halves) is what makes the order a
        // property of the paths alone; a `\` sorts below every name byte, so
        // "A" precedes "A\..." in both halves either way, but the union is the
        // order the pinned constant was measured in.
        all.sort_by(|a, b| a.0.as_bytes().cmp(b.0.as_bytes()));
        let mut hash = Fnv64::new();
        for (path, bytes) in all {
            match bytes {
                Some(bytes) => hash.workspace_entry(path, false, bytes),
                None => hash.workspace_entry(path, true, &[]),
            }
        }
        hash.finish()
    }

    /// File bytes for a DOS path, or `None` when no file is there.
    ///
    /// Directories are not files: asking for one by path (review focus 2)
    /// answers `None` rather than the directory's contents.
    pub fn resolve(&self, dos_path: &str) -> Option<Vec<u8>> {
        let key = normalise(dos_path)?;
        self.files.get(&key).cloned()
    }

    /// Enumerate one directory with the entries' full names: `(long name,
    /// entry)` pairs, in the same deterministic order as [`Vfs::list`].
    ///
    /// The long name is the component as it was spelled on disk —
    /// [`Vfs::resolve`] accepts it back in any case — and it is the whole name:
    /// [`Entry::name`] truncates at [`NAME_BYTES`] bytes, but a find context
    /// has to report the full name (Batch B's review minor 8) or the guest
    /// could never ask for the file it was told about. Sorting is by that
    /// full name; within one directory it is equivalent to sorting by path
    /// (the parent prefix is shared), so [`Vfs::list`] order is unchanged.
    pub fn list_named(&self, dos_dir: &str, pattern: &str) -> Vec<(String, Entry)> {
        let Some(key) = normalise(dos_dir) else {
            return Vec::new();
        };
        if !self.dirs.contains(&key) {
            return Vec::new();
        }
        let mut out: Vec<(&str, Entry)> = Vec::new();
        for path in self.dirs.iter().chain(self.files.keys()) {
            let Some((parent, name)) = split_parent(path) else {
                continue;
            };
            if parent != key || !wildcard(pattern, name) {
                continue;
            }
            let is_dir = self.dirs.contains(path);
            let size = match is_dir {
                true => 0,
                false => self.files.get(path).map_or(0, |b| b.len() as u32),
            };
            let name = self.names.get(path).map_or(name, String::as_str);
            out.push((
                name,
                Entry {
                    name: name_field(name),
                    is_dir,
                    size,
                },
            ));
        }
        // Sort on the full path, not on the 12-byte field: two long names can
        // truncate to the same field, and enumeration order must not depend on
        // which map they came from. Within one directory the entries share
        // their parent, so sorting by component equals sorting by path.
        out.sort_by_cached_key(|(name, _)| name.to_ascii_uppercase());
        out.into_iter().map(|(name, entry)| (name.to_string(), entry)).collect()
    }

    /// Enumerate one directory: entries whose name matches the DOS `pattern`
    /// (`*` and `?`), sorted by name so enumeration order is deterministic.
    ///
    /// A directory that does not exist, or that names a file, yields nothing —
    /// the shell's "no more files" answer, and the reason a scan that matches
    /// nothing terminates instead of spinning (review focus 1).
    pub fn list(&self, dos_dir: &str, pattern: &str) -> Vec<Entry> {
        self.list_named(dos_dir, pattern).into_iter().map(|(_, entry)| entry).collect()
    }

    /// Create a directory (`_wmkdir`). One level, like DOS: the parent must
    /// exist, and an existing name of either kind is a failure.
    pub fn mkdir(&mut self, dos_path: &str) -> bool {
        let Some(key) = normalise(dos_path) else {
            return false;
        };
        if key.is_empty() || self.dirs.contains(&key) || self.files.contains_key(&key) {
            return false;
        }
        match split_parent(&key) {
            Some((parent, _)) if self.dirs.contains(parent) => {
                self.version += 1;
                self.names.insert(key.clone(), last_component(dos_path).to_string());
                self.dirs.insert(key)
            }
            _ => false,
        }
    }

    /// Forget the saved settings, so the next boot is a calculator's first: the
    /// unlock screen, the language choice and the initial configuration. The
    /// committed tree carries the reference author's settings (Chinese).
    pub fn forget_settings(&mut self) {
        for name in ["settings", "calc.hpsettings"] {
            self.remove(&format!("C:\\DATA\\{name}"));
        }
    }

    /// Does a directory exist at this path?
    pub fn is_dir(&self, dos_path: &str) -> bool {
        normalise(dos_path).is_some_and(|key| self.dirs.contains(&key))
    }

    /// Borrow a file's contents.
    pub fn file(&self, dos_path: &str) -> Option<&Vec<u8>> {
        self.files.get(&normalise(dos_path)?)
    }

    /// Borrow a file's contents for writing.
    pub fn file_mut(&mut self, dos_path: &str) -> Option<&mut Vec<u8>> {
        self.version += 1;
        self.files.get_mut(&normalise(dos_path)?)
    }

    /// Create an empty file, or empty an existing one. Fails when the parent
    /// directory is missing or the name is a directory.
    pub fn create(&mut self, dos_path: &str) -> bool {
        let Some(key) = normalise(dos_path) else {
            return false;
        };
        if self.dirs.contains(&key) {
            return false;
        }
        match split_parent(&key) {
            Some((parent, _)) if !parent.is_empty() && self.dirs.contains(parent) => {
                if !self.files.contains_key(&key) {
                    self.names.insert(key.clone(), last_component(dos_path).to_string());
                }
                self.version += 1;
                self.files.insert(key, Vec::new());
                true
            }
            _ => false,
        }
    }

    /// Delete a file. `false` when there is none (directories included).
    pub fn remove(&mut self, dos_path: &str) -> bool {
        let Some(key) = normalise(dos_path) else {
            return false;
        };
        let removed = self.files.remove(&key).is_some();
        if removed {
            self.version += 1;
            self.names.remove(&key);
        }
        removed
    }

    /// Delete an *empty* directory. A drive root cannot be removed.
    pub fn rmdir(&mut self, dos_path: &str) -> bool {
        let Some(key) = normalise(dos_path) else {
            return false;
        };
        let prefix = format!("{key}\\");
        let occupied = self.files.keys().chain(&self.dirs).any(|path| path.starts_with(&prefix));
        if !key.contains('\\') || occupied || !self.dirs.remove(&key) {
            return false;
        }
        self.version += 1;
        self.names.remove(&key);
        true
    }

    /// Rename a file or a whole directory. Fails when the source is missing,
    /// the target exists under another key, or its parent does not.
    pub fn rename(&mut self, from: &str, to: &str) -> bool {
        let (Some(old), Some(new)) = (normalise(from), normalise(to)) else {
            return false;
        };
        let exists = |v: &Self, key: &str| v.files.contains_key(key) || v.dirs.contains(key);
        let parent_ok =
            split_parent(&new).is_some_and(|(parent, _)| !parent.is_empty() && self.dirs.contains(parent));
        let into_itself = new.starts_with(&format!("{old}\\"));
        if !old.contains('\\')
            || !exists(self, &old)
            || (new != old && exists(self, &new))
            || !parent_ok
            || into_itself
        {
            return false;
        }
        let moved = |path: &str| -> Option<String> {
            let rest = path.strip_prefix(old.as_str())?;
            (rest.is_empty() || rest.starts_with('\\')).then(|| format!("{new}{rest}"))
        };
        let rekey = |path: String| moved(&path).unwrap_or(path);
        self.files = std::mem::take(&mut self.files).into_iter().map(|(k, v)| (rekey(k), v)).collect();
        self.dirs = std::mem::take(&mut self.dirs).into_iter().map(rekey).collect();
        self.names = std::mem::take(&mut self.names).into_iter().map(|(k, v)| (rekey(k), v)).collect();
        self.names.insert(new, last_component(to).to_string());
        self.version += 1;
        true
    }

    /// Reported free space on `drive` (`'A'` or `'C'`, either case).
    ///
    /// The plan pins the feed's `free_space` to "the workspace's real byte
    /// sizes", so this returns the same measurement the feed records: the bytes
    /// of file content stored on that drive. The two come from one tree, so a
    /// feed-driven answer and a loaded-tree answer agree. (Neither reference
    /// helps here: PrimeShim reports the host's `statvfs` free bytes —
    /// `refs/primeshim/src/system_shim.c:862` — and PrimeU2 reports
    /// `0xffff_ffff`, `refs/primeu2/PrimU/svc_system.cpp:1987`; both are
    /// non-deterministic or empty, which is why the feed pins a measurement.)
    pub fn free_space(&self, drive: u8) -> u32 {
        let letter = (drive as char).to_ascii_uppercase();
        let prefix = format!("{letter}\\");
        self.files
            .iter()
            .filter(|(path, _)| path.starts_with(&prefix))
            .map(|(_, bytes)| bytes.len() as u32)
            .fold(0u32, u32::saturating_add)
    }

    /// Files in the tree (45 for the committed workspace).
    pub fn file_count(&self) -> usize {
        self.files.len()
    }

    /// Directories in the tree, including the root (25 for the committed
    /// workspace).
    pub fn dir_count(&self) -> usize {
        self.dirs.len()
    }
}

/// Whether a directory in the tree root is a DOS drive: one letter, nothing else.
///
/// A workspace is a set of drives, so this is the whole rule for the root — and
/// the reason `workspace/README.md` cannot change the tree's fingerprint.
fn is_drive(name: &str, is_dir: bool) -> bool {
    is_dir && name.len() == 1 && name.as_bytes()[0].is_ascii_alphabetic()
}

/// Normalise a DOS path to the key form: ASCII upper case, `\` separators, no
/// `X:` prefix, no leading/trailing separator, no `.` component.
///
/// `None` for a path that could walk out of the tree (`..`) or that names the
/// drive twice; the caller answers "not there" instead of guessing.
fn normalise(path: &str) -> Option<String> {
    let mut out = String::new();
    let mut rest = path;
    if path.len() >= 2 && path.as_bytes()[1] == b':' {
        if !path.as_bytes()[0].is_ascii_alphabetic() {
            return None;
        }
        // The drive becomes the first key component, so one tree can hold
        // `A:` and `C:` side by side.
        out.push(path.as_bytes()[0].to_ascii_uppercase() as char);
        rest = &path[2..];
    }
    for part in rest.split(['\\', '/']) {
        if part.is_empty() || part == "." {
            continue;
        }
        if part == ".." {
            return None;
        }
        if !out.is_empty() {
            out.push('\\');
        }
        out.push_str(&part.to_ascii_uppercase());
    }
    Some(out)
}

/// The last component of a path, spelled as given.
fn last_component(path: &str) -> &str {
    path.trim_end_matches(['\\', '/']).rsplit(['\\', '/', ':']).next().unwrap_or(path)
}

/// Split a key into (parent key, last component). `None` for the root.
fn split_parent(key: &str) -> Option<(&str, &str)> {
    if key.is_empty() {
        return None;
    }
    match key.rsplit_once('\\') {
        Some((parent, name)) => Some((parent, name)),
        None => Some(("", key)),
    }
}

/// The fixed-width name field for `name`.
fn name_field(name: &str) -> [u8; NAME_BYTES] {
    let mut field = [0u8; NAME_BYTES];
    let bytes = name.as_bytes();
    let n = bytes.len().min(NAME_BYTES);
    field[..n].copy_from_slice(&bytes[..n]);
    field
}

/// DOS wildcard match, case-insensitive: `*` any run of characters, `?` exactly
/// one.
///
/// `*` and `*.*` match every name, including names with no extension — that is
/// DOS, not glob: `DIR *.*` lists `SETTINGS` too. Any other pattern is matched
/// literally, so `*.ZZZ` matches nothing (review focus 1).
fn wildcard(pattern: &str, name: &str) -> bool {
    let pattern = pattern.to_ascii_uppercase();
    let name = name.to_ascii_uppercase();
    if pattern == "*" || pattern == "*.*" {
        return true;
    }
    let (p, n) = (pattern.as_bytes(), name.as_bytes());
    let (mut pi, mut ni) = (0, 0);
    let (mut star, mut mark) = (usize::MAX, 0);
    while ni < n.len() {
        if pi < p.len() && (p[pi] == b'?' || p[pi] == n[ni]) {
            pi += 1;
            ni += 1;
        } else if pi < p.len() && p[pi] == b'*' {
            star = pi;
            pi += 1;
            mark = ni;
        } else if star != usize::MAX {
            pi = star + 1;
            mark += 1;
            ni = mark;
        } else {
            return false;
        }
    }
    while pi < p.len() && p[pi] == b'*' {
        pi += 1;
    }
    pi == p.len()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn wildcards_are_dos_shaped() {
        assert!(wildcard("*", "SETTINGS"));
        assert!(wildcard("*.*", "SETTINGS"));
        assert!(wildcard("*.*", "SDKLIB.DLL"));
        assert!(wildcard("*.DLL", "SDKLIB.DLL"));
        assert!(wildcard("sdklib.dll", "SDKLIB.DLL"));
        assert!(wildcard("S?KLIB.DLL", "SDKLIB.DLL"));
        assert!(!wildcard("*.ZZZ", "SDKLIB.DLL"));
        assert!(!wildcard("SDKLIB.DLL", "SDKLIB.DL~"));
        assert!(!wildcard("????.???", "HPAPPDIR"));
    }

    #[test]
    fn normalisation_is_case_insensitive_and_refuses_to_climb() {
        assert_eq!(normalise("a:/window/system/sdklib.dll").unwrap(), "A\\WINDOW\\SYSTEM\\SDKLIB.DLL");
        assert_eq!(normalise("A:\\").unwrap(), "A");
        assert_eq!(normalise("\\").unwrap(), "");
        assert!(normalise("A:\\..\\..\\etc").is_none());
    }
}
