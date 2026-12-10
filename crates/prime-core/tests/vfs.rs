//! The committed Disk `A:`/`C:` tree, and what the guest can ask of it.
//!
//! The workspace is a real tree copied from PrimeShim (`refs/primeshim/runtime/prime_data`),
//! so these tests are as much a guard on the commit as on the loader: the shape
//! below is the shape that was measured when the tree was copied, and the
//! fingerprint is the one `Feed::default_for_boot()` pins, so a recorded feed and
//! a loaded tree cannot disagree.

fn workspace() -> std::path::PathBuf {
    std::path::PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../../workspace")
}

#[test]
fn the_committed_workspace_has_the_shape_we_measured() {
    let vfs = prime_core::vfs::Vfs::from_dir(&workspace()).unwrap();
    assert_eq!(vfs.file_count(), 45);
    assert_eq!(vfs.dir_count(), 25);
    assert!(vfs.resolve("A:\\WINDOW\\SYSTEM\\SDKLIB.DLL").is_some());
}

#[test]
fn lookup_is_case_insensitive_and_ignores_the_drive_separator() {
    let vfs = prime_core::vfs::Vfs::from_dir(&workspace()).unwrap();
    assert!(vfs.resolve("a:/window/system/sdklib.dll").is_some());
    assert!(vfs.resolve("A:\\WINDOW\\SYSTEM\\NOPE.DLL").is_none());
}

#[test]
fn a_name_outside_dos_8_3_reaches_the_file_that_is_there() {
    // Review focus 4: the OS asks in 8.3, and the answer must be the file that exists.
    let vfs = prime_core::vfs::Vfs::from_dir(&workspace()).unwrap();
    assert!(
        vfs.resolve("A:\\WINDOW\\SYSTEM\\SDKLIB.DL~").is_none(),
        "a truncated alias is not a real name"
    );
    assert!(
        vfs.resolve("A:\\WINDOW\\SYSTEM\\SDKLIB.DLL").is_some(),
        "the real name still resolves"
    );
    assert_eq!(
        vfs.list("A:\\WINDOW\\SYSTEM", "sdklib.dll").len(),
        1,
        "wildcard match is case-insensitive"
    );
}

#[test]
fn repo_documentation_at_the_root_is_not_part_of_the_disks() {
    // `workspace/README.md` documents the tree; it is not a file on A: or C:.
    // The root holds drives only, so the loader ignores everything else — and
    // editing the README must not move the counts or the fingerprint.
    let vfs = prime_core::vfs::Vfs::from_dir(&workspace()).unwrap();
    let root = vfs.list("\\", "*.*");
    assert_eq!(root.len(), 2, "the root holds the two drives, nothing else");
    assert!(root.iter().all(|entry| entry.is_dir));
    assert_eq!(root[0].name_str(), "A");
    assert_eq!(root[1].name_str(), "C");
    assert!(vfs.resolve("A:\\README.MD").is_none(), "a repo file is not on Disk A:");
}

#[test]
fn the_pinned_workspace_hash_is_the_one_the_tree_hashes_to() {
    // The feed's `workspace_fnv` and `Vfs::fingerprint()` are one function over
    // one byte layout (`feed::Fnv64`): if they ever disagree, every recorded
    // feed is refused by a valid workspace.
    let vfs = prime_core::vfs::Vfs::from_dir(&workspace()).unwrap();
    assert_eq!(
        vfs.fingerprint(),
        prime_core::feed::WORKSPACE_FNV,
        "the committed tree no longer hashes to the pinned workspace fingerprint"
    );
    assert_eq!(
        vfs.fingerprint(),
        prime_core::feed::Feed::default_for_boot().workspace_fnv,
        "the feed and the VFS must agree on what the workspace is"
    );
    // Same rule for the drive sizes: the feed records them, the tree measures
    // them, and the guest must not hear two different numbers.
    let feed = prime_core::feed::Feed::default_for_boot();
    assert_eq!(vfs.free_space(b'A'), feed.free_space[0]);
    assert_eq!(vfs.free_space(b'c'), feed.free_space[1], "drive letters are case-insensitive");
}

#[test]
fn mkdir_is_one_level_and_refuses_what_is_already_there() {
    let mut vfs = prime_core::vfs::Vfs::from_dir(&workspace()).unwrap();
    assert!(vfs.mkdir("A:\\NEWDIR"), "a new directory under an existing one");
    assert_eq!(vfs.dir_count(), 26);
    assert!(vfs.list("A:\\", "*.*").iter().any(|e| e.is_dir && e.name_str() == "NEWDIR"));
    assert!(!vfs.mkdir("A:\\NEWDIR"), "already there");
    assert!(!vfs.mkdir("A:\\MISSING\\DEEPER"), "DOS _wmkdir is one level, not a path walk");
    assert!(!vfs.mkdir("A:\\WINDOW\\SYSTEM\\SDKLIB.DLL"), "a file is not a directory");
    assert_eq!(vfs.dir_count(), 26, "nothing was created by the refusals");
}

#[test]
fn files_can_be_created_renamed_and_removed_and_keep_their_spelling() {
    let mut vfs = prime_core::vfs::Vfs::from_dir(&workspace()).unwrap();
    let names = |vfs: &prime_core::vfs::Vfs, pattern: &str| -> Vec<String> {
        vfs.list_named("C:\\DATA\\", pattern).into_iter().map(|(name, _)| name).collect()
    };
    assert_eq!(names(&vfs, "*.hpsettings"), ["calc.hpsettings", "cas.hpsettings"]);

    assert!(vfs.create("C:\\DATA\\My Note.hpnote"));
    vfs.file_mut("c:/data/my note.HPNOTE").unwrap().extend(b"hi");
    assert_eq!(names(&vfs, "*.hpnote"), ["My Note.hpnote"]);
    assert!(!vfs.create("C:\\NOWHERE\\x"), "the parent must exist");
    assert!(!vfs.create("C:\\DATA"), "a directory is not a file");

    assert!(vfs.rename("C:\\DATA\\My Note.hpnote", "C:\\DATA\\Other.hpnote"));
    assert_eq!(vfs.file("C:\\DATA\\Other.hpnote").unwrap(), b"hi");
    assert!(!vfs.rename("C:\\DATA\\Other.hpnote", "C:\\DATA\\settings"), "never overwrites");
    assert!(vfs.remove("C:\\DATA\\Other.hpnote") && !vfs.remove("C:\\DATA\\Other.hpnote"));

    // Directories move with their contents and go only when empty.
    assert!(vfs.rename("C:\\DATA\\&Solve.hpappdir", "C:\\DATA\\Mine.hpappdir"));
    assert!(vfs.file("C:\\DATA\\Mine.hpappdir\\&Solve.hpapp").is_some());
    assert!(!vfs.rmdir("C:\\DATA\\Mine.hpappdir"));
    assert!(vfs.remove("C:\\DATA\\Mine.hpappdir\\&Solve.hpapp"));
    assert!(vfs.rmdir("C:\\DATA\\Mine.hpappdir"));
    assert!(!vfs.rmdir("C:"), "a drive root stays");
}

#[test]
fn an_archive_restores_the_disks_and_one_drive_can_replace_another() {
    use prime_core::vfs::Vfs;
    let original = Vfs::from_dir(&workspace()).unwrap();
    let archive = original.to_archive(None);
    let mut copy = Vfs::from_archive(&archive).unwrap();
    assert_eq!(copy.fingerprint(), original.fingerprint());
    assert_eq!(copy.to_archive(None), archive, "spelling survives too");

    let before = copy.version();
    assert!(copy.remove("C:\\DATA\\settings") && copy.create("C:\\DATA\\New.hpnote"));
    assert!(copy.version() > before);
    let drive_c = copy.to_archive(Some('c'));
    assert!(drive_c.len() < 100_000, "drive A stays out of it");
    let mut other = Vfs::from_dir(&workspace()).unwrap();
    other.adopt(Vfs::from_archive(&drive_c).unwrap());
    assert_eq!(other.fingerprint(), copy.fingerprint());

    assert!(Vfs::from_archive(b"").is_none() && Vfs::from_archive(b"PRIMEDSK\x01\xff").is_none());
    assert!(Vfs::from_archive(&archive[..archive.len() - 1]).is_none(), "truncated");
}
