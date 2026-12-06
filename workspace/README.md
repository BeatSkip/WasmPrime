# `workspace/` — the Disk `A:`/`C:` tree the guest sees

The HP Prime's OS does not ship its user files inside the firmware image: it boots
and then enumerates Disk `A:` (the system disk) and Disk `C:` (the user disk).
This directory *is* those disks, committed so that a boot reads the same tree on
every machine and so that a recorded replay feed can name it by hash.

## Provenance

Copied verbatim from PrimeShim's runtime tree, which is the read-only reference
clone at `refs/primeshim/runtime/prime_data` (`refs/` is git-ignored; see
`refs/README.md` for how to get it). Nothing in the tree was edited, renamed or
regenerated — the point of committing it is that the bytes are the reference's.

## Shape (measured when the tree was copied, 2026-12-06)

```
files               45
directories         25   (including the tree root, `A` and `C`)
bytes, Disk A:      8,926,720   (2 files: A:\dummy.DAT, A:\WINDOW\SYSTEM\SDKLIB.DLL)
bytes, Disk C:      33,578      (43 files: C:\DATA, C:\SYSTEM and 18 .hpappdirs)
digest              6,370,200,182,568,858,766  (0x5867_7f50_b625_348e)
```

The digest is FNV-1a 64 over every path, kind and file byte in ascending path
order, computed by `prime_core::feed::Fnv64::workspace_entry` — the same function
`prime_core::vfs::Vfs::fingerprint()` uses. `Feed::default_for_boot()` pins it as
`workspace_fnv`, so a replay feed recorded against a different tree is refused
with a named error instead of being replayed against these bytes. `tests/vfs.rs`
holds the count, the layout and the digest together: change the tree and that
test fails before any feed can silently disagree.

## Drives

`A:` and `C:` are DOS drives, so the two top-level directories are the two drives:
`A:\WINDOW\SYSTEM\SDKLIB.DLL` is `A/WINDOW/SYSTEM/SDKLIB.DLL` here. Lookup is
case-insensitive and accepts either separator (`prime_core::vfs`), which is what
the OS's `_wfindfirst` / `_OpenFile` calls expect.

Free space is *not* measured from this host's disk: the plan pins it to the byte
sizes above (`Feed::free_space`), because neither reference is deterministic about
it (PrimeShim answers the host's `statvfs` free bytes, PrimeU2 answers
`0xffff_ffff`).

## Licence

The tree is HP's shipped calculator content, committed with the owner's approval
(spec §10). It is evidence and runtime data, not source: treat it as read-only
when debugging a boot, and do not "fix" a name to make a test pass.
