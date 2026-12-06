# Firmware inputs

One copy of each container, used by the CLI tests, the wasm build and the page.

| file | what it is | tracked in git |
| --- | --- | --- |
| `armfir-2025-15270.elf` | PrimeShim's retained HP Prime OS 15270 ELF — the container that actually executes in this emulator (entry `0x30604ae8`, single LOAD segment at `0x30600000`) | yes — tests and the page need it |
| `HPPrime_OS.img` | the official OS update image (XOR-obfuscated payload); boots its loader only, kept as the second container the page can select | yes — tracked so every checkout, worktree and node can run the `--fw=img` container (owner ruling 2026-12-06); 18.6 MB, listed in `SHA256SUMS` |
| `dist/HP_Prime_Virtual_Calculator_x64_2026_09_09.exe` | official Windows Virtual Calculator installer, the reference implementation on x86 | no — ignored |
| `dist/com.hp.primecalculator.free.2.1.apk` | official Android app, the other reference implementation | no — ignored |

`SHA256SUMS` covers every file above, so an ignored input can still be checked
rather than trusted.

Provenance: the ELF is the firmware retained by
[PrimeShim](https://github.com/Natsuki-Min/PrimeShim) (`firmware/2025-15270/`),
which is why `refs/primeshim` and this directory carry the same bytes. The update
image and both installers were supplied by the project owner.
