# P4–P7 Research Agenda Findings (Part 2: `HPPrime_OS.img` Container & 47-Step Failure, `HPPrime.exe` `Derived` Workflow, 14-Service Audit & Wasm `10⁸`-Step Benchmark)

Date: 2026-12-06  
Fixtures:
- `firmware/HPPrime_OS.img` (`19,483,788` bytes, SHA-256 `80ba573472b3731bdbb0165bf13390579863ca1d3f5c003dfb21c17dd4871461`, from `origin/feature/p2-time-delivery` commit `afa7ac5`)
- `firmware/armfir-2025-15270.elf` (`8,230,724` bytes, SHA-256 `33d4c0f9f94180b03c1327e8c5668e7fe0dd14cce8a2daa859db7e9f426335f5` in `firmware/SHA256SUMS`)
- `analysis/vc-installer/vc-installer.{summary,evidence}.json` (`HP_Prime_Virtual_Calculator_x64_2026_09_09.exe`, `85,350,392` bytes, SHA-256 `8653a27d099d78e4fcdd5504dbca46373381d3646391f3364116eada02fbb6a9`)

References: `refs/primeshim` (`Natsuki-Min/PrimeShim`), `refs/primeu2` (`telecomadm1145/PrimeU2`), and `docs/evidence/2026-12-06-research-agenda-part1.md`.

This document completes the remaining four investigations from `docs/superpowers/research-agenda.md`: **Item #3** (`HPPrime_OS.img` 47-instruction `LeftImage` death & container architecture), **Item #6** (`HPPrime.exe` as a `Derived` evidence source), **Item #7** (full reference & VFS write-back mapping for all 14 `Unimplemented` services reached across `10⁸` steps), and **Item #8** (WebAssembly `10⁸`-step benchmark vs native).

---

## 1. Item #3 — `HPPrime_OS.img`: Exact Cause of the 47-Step Death at `0x8136389c` & Container Architecture

### 1.1 Headline Verdict
`HPPrime_OS.img` is **not** XOR-obfuscated and is **not** an alternative wrapper around the G1 BestaRTOS `armfir-2025-15270.elf` binary. Instead:
1. **Container format**: It is an unencrypted **86-record multi-file update archive** (`4`-byte total file size `0x01294c8c` followed by 86 `[rec_len, data_len, name_len, name[name_len], payload]` records summing to `0x01294c8c` with zero trailing bytes).
2. **Hardware/OS generation**: Record 0 (`8,192,863` bytes at file offset `0x000018..0x7d0377`) and Record 1 (`358,330` bytes at `0x7d038c..0x827b36`) are **HP Prime G2 (NXP i.MX6ULL Cortex-A7, ARMv7-A)** bare-metal images linked at `0x80000000`, complete with NXP ROM Bootloader **IVT + Boot Data + DCD** headers (`0x412000d1`), ARMv7 `CPS`/`MRC`/`MCR`/`DSB`/`ISB`, Cortex-A7 GIC/SCU discovery (`MRC p15, 4, r1, c15, c0, 0` = `CBAR`), and MMU startup — **zero** Besta `0x00602000` `SDKLIB_*` `svc` gates exist anywhere in `HPPrime_OS.img`.
3. **Why `prime-run` dies in 14 strict / 47 lenient instructions at `0x8136389c`**: Three compounding bugs in `loader.rs` + `soc.rs`:
   - **Bug A (`CPSR.T = 1` on ARM vectors)**: `Soc::boot_with_ram` (`crates/prime-core/src/soc.rs:325-327`) sets `cpu.cpsr |= 1 << 5` (Thumb mode) at `entry = 0x80002018` because an earlier comment mistook ARMv7 `cpsid i` (`0xf10c0080`) for a Thumb-2 instruction. At `0x80002018`, the ARM reset vector `0xe59ff018` (`ldr pc, [pc, #0x18]`) has little-endian halfwords `hw1 = 0xf018`, `hw2 = 0xe59f`, which Thumb-2 decodes as **`blx 0x8041ab5a` (switching to ARM mode!)** — jumping into the middle of Thumb application code at `0x8041ab58` in ARM state, faulting in 14 steps strictly (`0xf04fb0ad` at `0x8041ab9c`) or stumbling through 47 garbage ARM words leniently (even jumping into embedded `presource` asset data at `0x80fdebac` / `0x80fe07dc`) until `0x80fe0818: 0x0a0e0c1f` (`beq 0x8136389c`) branches past `payload_len` (`0x81294c8c`) and triggers `Fault::LeftImage`.
   - **Bug B (`+0x18` archive header shift)**: `loader::ram_for` (`crates/prime-core/src/loader.rs:84-87`) copies `image[0..]` to `0x80000000` instead of stripping the 24-byte (`0x18`) archive header + Record 0 header (`image[0x18..0x18 + 0x7d035f]`). Every virtual address in Record 0 is therefore shifted by `+0x18` in RAM!
   - **Bug C (`image.len()` mapped instead of Record 0 `0x7d035f`)**: Records 1..85 (`files.sig`, `Bridge.jpg`, `Demo_*.prgm`, `presource` chunks, `sFull.ttf`, etc.) are concatenated archive files, not RAM past `0x807d035f`.

### 1.2 Step-by-Step Forensic Trace of the 47-Instruction `LeftImage` Failure
Reproduced with `cargo run --offline --release -p prime-cli -- /tmp/HPPrime_OS.img [--lenient] --trace 55`:

1. **Step 0 (`pc = 0x80002018`, Thumb mode `cpsr = 0x000000f3`)**:
   - File bytes at `0x2018..0x201c` are `18 f0 9f e5` = ARM word `0xe59ff018` (`ldr pc, [pc, #0x18]`, intended to load `[0x80002020] = 0x80741ebc`).
   - Because `Soc::boot_with_ram` forced `CPSR.T = 1`, `thumb_step` reads `hw1 = 0xf018` (`11110_0_0000011000`) and `hw2 = 0xe59f` (`11_1_0_0_10110011111`) — the exact bit pattern of **Thumb-2 `BLX <label>`** (`imm32 = +0x00418b3e`, clearing `CPSR.T` to `0`)!
   - Execution leaps to `0x8041ab58` in **ARM** mode (`lr = 0x8000201d`).
2. **Steps 1..13 (`0x8041ab58..0x8041ab9c`, ARM mode inside Thumb code)**:
   - At `0x41ab58`, the image actually holds Thumb-1/Thumb-2 code (`02 05 28 46 0f b0 f0 bd` = `lsls r2, r0, #20 ; mov r0, r5 ; add sp, #0x3c ; pop {r4-r7, pc}`).
   - Decoded as 32-bit ARM words, `0x8041ab94: 0xa3d70a3e` (`bicges r0, r7, #0x3e000`) sets `CPSR.Z = 1` (`0x400000d3`), `0x8041ab98: 0x4fffe92d` (`svcmi #0xffe92d`) is condition-skipped (`MI` false), and **strict mode** halts at step 14 on `0x8041ab9c: 0xf04fb0ad` (`Unimplemented: unconditional ARM encoding` — actually Thumb-2 `sub.w sp, sp, #...` + `mov.w`!).
3. **Steps 14..46 (`--lenient` mode)**:
   - Lenient mode skips `0x8041ab9c` and `0x8041aba0`, then hits `0x8041aba4: 0x9a2f1000` (`bls 0x80fdebac`), taken because `Z == 1`!
   - `0x80fdebac` (file offset `0xfdebac`) is inside **Record 57 (`presource` binary resource blob)**! Executing resource bytes as ARM instructions hits `0x80fdebd0: 0x03009b00` (`tsteq r0, #0`, keeping `Z = 1`, setting `C = 1`), then `0x80fdebd4: 0x0b000700` (`bleq 0x80fe07dc`).
   - At `0x80fe07dc..0x80fe0814`, resource bytes write `0` to unmapped `0xfc07e060`, execute two bogus `MCR p15` encodings (`0x0c2a0f5e`, `0x0c260c26`), and reach step 46 at `0x80fe0818: 0x0a0e0c1f` (`beq 0x8136389c`).
   - Because `Z == 1`, `beq` sets `pc = 0x8136389c`, which exceeds `cpu.image_end = 0x81294c8c` (`0x80000000 + 19,483,788`), halting with `Fault::LeftImage` after **47 stepped instructions**.

### 1.3 Complete `HPPrime_OS.img` Container & i.MX6ULL Boot Header Specification
Parsing `/tmp/HPPrime_OS.img` from byte `0` accounts for all `19,483,788` bytes (`0x01294c8c`):

```text
Offset 0x0000000: u32 total_file_bytes = 0x01294c8c (19,483,788)
Repeated 86 times from offset 0x0000004 to 0x01294c8c:
  +0x00               u32 record_bytes      (total bytes of this record including header & 4B pad)
  +0x04               u32 payload_bytes     (exact unpadded file/image length)
  +0x08               u32 name_slot_bytes   (4-byte aligned length of NUL-padded ASCII filename; 4 when unnamed)
  +0x0c               u8  name[name_slot_bytes]
  +0x0c + name_slot   u8  data[payload_bytes]
  +...                0x00 padding to record_bytes
```

| Record(s) | Header Off | Data Off | `payload_bytes` | Name | Contents |
|---:|---:|---:|---:|---|---|
| `0` | `0x0000004` | `0x0000018` | `0x07d036f` (`8,192,879` B) | `""` (`name_len=4`) | **G2 Primary OS Image** — NXP i.MX6ULL IVT at `+0x400` (`foff 0x0418`), `boot_data.start = 0x80000000`, `boot_data.length = 0x007d035f`, DCD at `+0x440` (`foff 0x0458`), ARM vectors at `+0x2000` (`foff 0x2018`, VA `0x80002000`) |
| `1` | `0x07d0378` | `0x07d038c` | `0x00577ba` (`358,330` B) | `""` (`name_len=4`) | **G2 Secondary / Recovery Loader Image** — NXP i.MX6ULL IVT at `+0x400` (`foff 0x7d078c`), `entry = 0x80002000`, `boot_data.start = 0x80000000`, `boot_data.length = 0x000577aa` |
| `2` | `0x0827b38` | `0x0827b54` | `0x00010b9` (`4,281` B) | `"files.sig"` | Cryptographic signature table over bundled files |
| `3..50`, `60..70`, `74..85` | `0x0828bf8..` | — | `152` B – `37,926` B | `"Bridge.jpg"`, `"Custom_App.prgm"`, `"Demo_*.prgm"`, `"*.hpthemepng"` | Factory calculator demo programs, theme PNGs, and background JPEGs (69 files) |
| `51..59` | `0x0845ff8..` | — | `314` KB – `769` KB | `"presource"` (×9) | UI/system resource archives (`5.79 MiB` combined) |
| `71..73` | `0x0dde80c..` | — | `44` KB – `4.61` MB | `"sBold.ttf"`, `"sFull.ttf"`, `"sMono.ttf"` | TrueType system fonts (`4.76 MiB` combined) |

When Record 0's payload (`file[0x18 .. 0x18 + 0x7d035f]`) is mapped at `0x80000000`, **every single NXP IVT pointer and all 7 ARM exception vectors align to the byte**:
- **IVT (`VA 0x80000400`, `foff 0x0418`)**: `header = 0x412000d1` (IVT v4.1 tag `0xd1`, length `0x0020`), `entry = 0x80002000`, `dcd = 0x80000440`, `boot_data = 0x80000420`, `self = 0x80000400`.
- **Exception Vector Table (`VA 0x80002000..0x8000201c`, `foff 0x2018..0x2034`, ARM mode)**:
  - `[0] Reset` → `0x80741ebc` (ARM, `foff 0x741ed4`): `cpsid i ; mrc p15, 0, r0, c1, c0, 0 ; bic ... ; mcr p15, 0, r0, c1, c0, 0 ; b 0x80741f34` → sets IRQ (`0x807ce8f0`), SYS (`0x807ce4f0`), and SVC (`0x80741f90` literal) stacks via `cps #0x12/#0x1f/#0x13`, calls Thumb cache/SCU/GIC init `0x803a065d` (`blx r0`), enables IRQ (`cpsie i`), and jumps to `0x8078b55c`!
  - `[1] Undef` → `0x802b215d` (Thumb, `foff 0x2b2174`), `[2] SVC` → `0x8046b4c4` (ARM, `foff 0x46b4dc`: `srsdb sp!, #0x1f ; cps #0x1f ; push {r0-r12, lr}`), `[3] PrefetchAbt` → `0x802b2181` (Thumb), `[4] DataAbt` → `0x802b21a5` (Thumb), `[6] IRQ` → `0x8046b5b0` (ARM), `[7] FIQ` → `0x80473fa0` (ARM).

### 1.4 Verification Probe & Architectural Decision (`G1 HLE` vs `G2 Bare-Metal`)
Testing `HPPrime_OS.img` with Record 0 mapped at `0x80000000` (`foff 0x18`) and `pc = 0x80002000` in **ARM** mode:
- **Strict mode**: Steps `0x80002000` (`ldr pc, [pc, #0x18]`) → `0x80741ebc`, and stops cleanly at step 2 on `0xf10c0080` (`cpsid i` — ARMv6/v7 unconditional `CPS`, not yet implemented in our ARMv5TE decoder).
- **Lenient mode**: Cleanly executes the entire reset handler (`0x80741ebc..0x80741f50`), interworks into Thumb `0x803a065c` (`push {r4, lr}`, `mcr p15` cache invalidation, `dsb sy`, `isb sy`), and runs into GIC/MMU hardware initialization (`MRC p15, 4, r1, c15, c0, 0` reading Cortex-A7 `CBAR` to probe the GIC Distributor at `CBAR + 0x1000`, which reads `0` without a Cortex-A7 CP15/GIC model).
- **Strategic recommendation for `WasmPrime`**:
  1. **Fix `loader.rs` + `soc.rs` when touching the `.img` loader**: Map `image[0x18 .. 0x18 + 0x7d035f]` at `0x80000000`, set `entry = 0x80002000` in **ARM** mode (`CPSR.T = 0`), and document `HPPrime_OS.img` accurately in `firmware/README.md` (not XOR-obfuscated; 86-part G2 i.MX6ULL update container).
  2. **Do NOT try to unify `.img` execution with the G1 `SDKLIB` HLE layer**: `armfir-2025-15270.elf` (G1 userland ELF over Besta `SDKLIB` `svc` gates) and `HPPrime_OS.img` (G2 Cortex-A7 bare-metal RTOS + MMU + GIC + NXP i.MX6ULL peripherals) are two completely different hardware/OS stacks. `armfir-2025-15270.elf` remains the right P2–P7 HLE target; `HPPrime_OS.img` (specifically Records 2..85) is additionally a goldmine of official fonts (`sFull.ttf`, `sBold.ttf`, `sMono.ttf`), themes, and `presource` assets, while booting Record 0 to UI would be a separate full-system Cortex-A7 + i.MX6ULL emulator project.

---

## 2. Item #6 — `HPPrime.exe` as a `Derived` Evidence Source (`analysis/vc-installer/`)

### 2.1 Audit of What `analysis/vc-installer/` Currently Contains
Inspection of `analysis/README.md`, `analysis/vc-installer/vc-installer.summary.json`, `analysis/vc-installer/vc-installer.evidence.json`, and `firmware/SHA256SUMS` shows:
1. **Artifact hashed & inventoried**: `dist/HP_Prime_Virtual_Calculator_x64_2026_09_09.exe` (`85,350,392` bytes, 32-bit x86 PE installer, SHA-256 `8653a27d099d78e4fcdd5504dbca46373381d3646391f3364116eada02fbb6a9`) and `dist/com.hp.primecalculator.free.2.1.apk` (SHA-256 `79bf395562bd84bb49817cd7ab2568aad0d7f132230de3ce4054fea40c655ad9`).
2. **Current REA coverage**: `vc-installer.evidence.json` holds **only** the root-level `inventory_artifact` / `inspect_artifact` manifest (`node_count = 1`, `edge_count = 0`), explicitly noting:
   - `"Inventory covers root bytes only; child container entries were not examined."`
   - Seven `unexplored_branches` (`inspect_pe_imports`, `inspect_native_exports`, `inspect_pe_load_config`, `inspect_pe_resources`, `inspect_binary_hardening`, `audit_release_exposure`, `open_binary`), and `dist/` itself is git-ignored (`130 MB` of vendor binaries, not present in remote agent sandboxes).
3. **Architectural mismatch to watch out for**: The 2026 Virtual Calculator (`HPPrime.exe`) and Android APK (`libHPPrimeCalculator.so`) compile the HP Prime C++ calculator engine **natively** for x86/x64/ARM64 (linking Qt + Besta host C++ wrappers directly), rather than interpreting `armfir.elf` `svc 0x10xxx` gates! Therefore:
   - `HPPrime.exe` / `libHPPrimeCalculator.so` **cannot** give `0x10xxx` Besta kernel gate numbers directly (those come from `SDKLIB.DLL` — which **is** present right now in `refs/primeshim/runtime/prime_data/A/WINDOW/SYSTEM/SDKLIB.DLL` and `armfir-2025-15270.elf`!).
   - What `HPPrime.exe` / `libHPPrimeCalculator.so` *can* provide as `Derived` evidence are **application-level struct layouts, constants, INI defaults, keycode matrices, event payload layouts, and LCD/Besta wrapper semantics** where symbols or RTTI/debug strings survive.

### 2.2 Concrete End-to-End `Derived` Extraction & Cross-Check Using Shipped Binaries Already in the Workspace
Even without `dist/HP_Prime_Virtual_Calculator_x64_2026_09_09.exe` mounted in the sandbox, we have **two** official shipped HP/Besta binaries in the workspace right now (`armfir-2025-15270.elf` and `SDKLIB.DLL`) that can promote `Invented` services to `Derived` by cross-checking caller expectations in `armfir-2025-15270.elf`!

**Worked Proof-of-Concept on `Invented` Service `0x100c1 SDKLIB_GetMasterIDInfo`**:
- Currently in `crates/prime-core/src/svc.rs:2643`, `GET_MASTER_ID_INFO` is marked `Invented`, citing `refs/primeshim/src/system_shim.c:792` and `refs/primeu2/PrimU/svc_devices.cpp:74` (which disagree on the return value: `PrimeShim` returns `0`, `PrimeU2` returns `outVp`).
- Disassembling the sole caller of `SDKLIB_GetMasterIDInfo` (`0x307fc5b8`) inside `armfir-2025-15270.elf` (`0x306097dc..0x30609860`) gives **first-party `Derived` ground truth**:
  - `armfir-2025-15270.elf` allocates `0xac` (`172`) bytes on the stack, calls `SDKLIB_GetMasterIDInfo(sp)`, **ignores `r0`**, reads the ASCII serial string at `sp + 0x3a`, explicitly `strcmp`s it against `"7382000058004"` (rejecting that factory placeholder), and reads the `u16` flags at `+0x6e` / `+0x70` and `u16` language ID at `+0x4a`!
- Similarly, for **`Invented` `0x100a9 SDKLIB_GetLanguageType`** and **`0x10027/0x10028 Get/SetLCDContrast`**, caller disassembly in `armfir-2025-15270.elf` plus the REA deep-provider workflow on `libHPPrimeCalculator.so` / `HPPrime.exe` (extracting the InnoSetup/NSIS/MSI payload from `HP_Prime_Virtual_Calculator_x64_2026_09_09.exe` via `7z` / `innoextract` on the owner's machine and committing compact JSON symbol/constant tables under `analysis/vc-installer/`) turns `Invented` guesses into hash-anchored `Derived` citations.

### 2.3 Recommended `Derived` Workflow for P3–P7
1. **Tier 1 (Available offline in every checkout today)**: Disassemble caller & callee sites in `firmware/armfir-2025-15270.elf` (`sha256 33d4c0f9…`) and `workspace/A/WINDOW/SYSTEM/SDKLIB.DLL` (`PE32 ARM` export table mapping every `SDKLIB_*` name to its exact `svc 0x10xxx` ordinal!). Any struct size, field offset, or return-value check proven directly from `armfir-2025-15270.elf` + `SDKLIB.DLL` already satisfies `Derived` (binary-anchored with SHA-256 + VA).
2. **Tier 2 (Owner-side REA pass on `dist/` installers)**: Unpack `HPPrime.exe` from `HP_Prime_Virtual_Calculator_x64_2026_09_09.exe` and `libHPPrimeCalculator.so` from `com.hp.primecalculator.free.2.1.apk`, run REA `open_binary` + export/string/function extraction for the Besta compatibility shim symbols (`GetEvent`, `PutEvent`, `SetSystemVariable`, `GetActiveLCD`, keycode translation table), and commit the resulting small JSON evidence files into `analysis/vc-installer/` and `analysis/apk/`.

---

## 3. Item #7 — Complete Reference & VFS Audit of All 14 `Unimplemented` Services Reached in `10⁸` Steps

### 3.1 Summary of All 14 `Unimplemented` Services (`with_vfs_100M`)
Across `100,000,000` timed steps with the `prime_data` workspace VFS attached, `48` distinct services are called (`280,033` total `svc` invocations): `22 Ported`, `12 Invented`, and **14 `Unimplemented`**. Using our instrumentation probe (`unimpl_args_probe`), we captured the **exact runtime arguments and caller `lr`** for every one of the 14 services and cross-referenced both `PrimeShim` and `PrimeU2`:

| # | Service # | Name | Calls (`100M`) | First Step / Caller `lr` | Observed Runtime Arguments in Boot | `PrimeShim` (`file:line`) | `PrimeU2` (`file:line`) | VFS Mutation? | Phase |
|---:|---|---|---:|---|---|---|---|---|---|
| 1 | `0x1004c` | `SDKLIB_SetSystemVariable` | `2` | `76,079` (`0x30605634`) | `(85, 2, 1)`, `(87, 2, 1)` | `system_shim.c:891` (handles `var=6` backlight & `var=89` free RAM; returns `0` for `85,87`) | `svc_system.cpp:130-264` (`(var, type, val)` -> stores `var85_val`/`var87_val` in `0x44`-byte sysvar struct, returns previous `u32`, `type==0xffff` queries) | None | P6 (or P3 for `var=6` brightness) |
| 2 | `0x1002f` | `SDKLIB_SetAutoPowerOff` | `1` | `76,093` (`0x306051f8`) | `(mode=0, timeout=0)` | `syscall_stubs.c:53` (weak stub → `0`) | `svc_system.cpp:410-423` (`mode=0` disable, `1` enable, `2` set `timeout`+enable; returns previous enabled `0/1`) | None | P6 |
| 3 | `0x1008d` | `SDKLIB_GetActiveLCD` | `3` | `81,664` (`0x306056e0`) | `()` (`×3`: `0x306056e0`, `0x306056cc`, `0x306056b8`) | `syscall_stubs.c:147` (`runtime_patcher.c` hooks LCD struct) | `svc_system.cpp:125-127` & `LCD.cpp` (returns guest `VirtPtr` to active `0x114 + 320*240*2` LCD struct, magic `0x14` at `+0x100`, pixels at `+0x114`) | None | **P3 (Critical!)** |
| 4 | `0x10111` | `SDKLIB__GetPrivateProfileString` | `1` | `113,099` (`0x3068b534`) | `("ENV", "PBITS", "", out=0x30d5e08c, sz=100, "C:\\SYSTEM\\MYSET.INI")` | `filesystem.c:166-238` (6 args: `r0..r3`, `[sp+8]=size`, `[sp+12]=file`; parses `[section] key=val`, copies to `out`, returns char count) | `svc_filesystem.cpp:354-445` *(Note: PrimeU2 has a bug reading `size`/`file` without `outBuf` in `r3`! Follow `PrimeShim`'s 6-arg AAPCS signature, verified by our live dump `r3=0x30d5e08c, [sp+8]=100, [sp+12]="C:\\SYSTEM\\MYSET.INI"`!)* | Read-only VFS | P6 |
| 5 | `0x10112` | `SDKLIB__WritePrivateProfileString` | `3` | `113,235` (`0x3068b5a8`) | `("ENV", "PBITS", "3"→"4"→"0", "C:\\SYSTEM\\MYSET.INI")` | `filesystem.c:240-395` (updates/creates `[section] key=val` in INI file; returns `1` on success, `0` on error) | `svc_system.cpp:2486-2585` (same: updates/creates section/key, returns `1`/`0`) | **Yes (INI write-back in RAM VFS)** | P6 |
| 6 | `0x1026f` | `SDKLIB___wfopen` | `190` | `114,539` (`0x3068d3c8`) | `("C:\\DATA\\calc.hpsettings", "rb+")`, `"wb+"` on `.hpapp` & `L0..L9.hplist` | `filesystem.c:1102-1121` (`(UTF16 *path, UTF16 *mode)` → opaque non-zero stream handle or `0` on missing file for `"rb+"`) | `svc_filesystem.cpp:25-31` (`VFileSystem::openW` → non-zero handle or `0`) | **Yes (`"wb+"`/`"rb+"` + companion `_fread`/`_fwrite`/`_fclose`/`__fseek`)** | **P6 (High — see §3.2!)** |
| 7 | `0x10279` | `SDKLIB__wchdir` | `3` | `118,952` (`0x306a6540`) | `"C:\\UPDATE"`, `"C:\\"`, `"C:\\DATA"` | `filesystem.c:999-1005` (`0` on success, `-1` if dir missing; updates per-drive/current dir) | `svc_filesystem.cpp:170-176` *(Note: PrimeU2 returns `1`/`0`, whereas standard Besta/DOS `_wchdir` in `PrimeShim` `:906` returns `0` success / `-1` error! Check caller at `0x306a6540`)* | Per-boot cwd state only | P6 |
| 8 | `0x100da` | `SDKLIB__findclose` | `32` | `128,456` (`0x30699ba8`) | `ctx = 0x345fef0c` (`idx = 1..32`) | `filesystem.c:1047-1064` (frees find slot at `ctx+0`, zeroes `0x28`-byte `ctx`, returns `0` or `-1` if null) | `svc_filesystem.cpp:803-808` & `:745-766` (closes handle, zeroes pointers in `ctx`, returns `0`) | None (frees `FIND_HANDLE_CAP` slot!) | **P6 (Urgent — prevents 64-handle cap exhaustion!)** |
| 9 | `0x10274` | `SDKLIB___wremove` | `73` | `140,143` (`0x3069c0c8`) | `"C:\\DATA\\&ADVANCED GRAPHING.hpappdir\\&ADVANCED GRAPHING.HPAPP"`, `calc.hpvars`, etc. | `filesystem.c:1036-1044` *(Caution: `PrimeShim` returns C `bool` `1`/`0`, whereas `PrimeU2` `svc_filesystem.cpp:205-225` returns `0` on success / `-1` on error; check caller!)* | `svc_filesystem.cpp:205-225` (`0` on success, `0xffffffff` on error) | **Yes (delete file in RAM VFS)** | P6 |
| 10 | `0x10278` | `SDKLIB__wrmdir` | `31` | `140,174` (`0x3069c0f4`) | `"C:\\DATA\\&ADVANCED GRAPHING.hpappdir"` (×31 app dirs) | `filesystem.c:1015-1021` (`0` on empty dir removed, `-1` on error/non-empty) | `svc_filesystem.cpp:153-160` (`1`/`0` vs `_armdir` `:227` `0`/`-1`) | **Yes (remove empty dir in RAM VFS)** | P6 |
| 11 | `0x102ac` | `SDKLIB_DeviceIoControl` | `4` | `934,567` (`0x3060b318`) | `BACK` `req=0x109` (`out=4B`), `FACTORY` `req=0x100, 0x102 (out=1250B), 0x101` *(all got `handle=0` because `CreateFile` didn't recognize `\\?\BACK` / `\\?\FACTORY`!)* | `system_shim.c:1022-1038` (`ARCH` returns `[out]=0`, `BAT` `4×3.0f`, `BACK`/`FACTORY` compat stub returns `1`) | `svc_devices.cpp:630-1175` (`BACK` `0x109` → `[out]=3` max brightness, ret `1`; `FACTORY` `0x100` mount, `0x102` zero-fill `1250B` FRP, `0x101` unmount, ret `1`) | None (requires `CreateFile` `\\?\*` device table!) | P6 |
| 12 | `0x102ad` | `SDKLIB_CloseHandle` | `1` | `1,058,616` (`0x3068ce80`) | `handle` from `CreateFile("\\\\?\\FACTORY")` | `system_shim.c:1040-1043` (`device_close` → `0` or `-1`; wait: Win32 `CloseHandle` returns `1` = `TRUE` in `PrimeU2`!) | `svc_devices.cpp:1177-1197` (closes device/file handle, returns `1` on valid handle, `0` on invalid) | None | P6 |
| 13 | `0x100cd` | `SDKLIB__fflushall` | `2` | `40,339,441` (`0x306ae21c`) | `()` (called right before idle `SysPowerOff`) | `syscall_stubs.c:211` (weak stub → `0`) | `svc_filesystem.cpp:80-83` (`flushAll()` → count of flushed streams / `0`) | No-op for in-RAM VFS | P6 |
| 14 | `0x10032` | `SDKLIB_SysPowerOff` | `2` | `40,339,551` (`0x306ca66c`) | `()` (idle auto-power-off after ~31s virtual idle) | `system_shim.c:821-825` (no-op on PC host, returns `0`) | `svc_system.cpp:425-445` (sets `lcd_on = false`, resets idle counter, returns `0`; `-1` if `LockSystem` active) | None | P6 |

### 3.2 Three Major Side-Discoveries from the Runtime Argument Trace

1. **Why the firmware tried to `_wremove` and `_wrmdir` all 31 `.hpappdir` directories during boot (`steps 132,831 .. 466,271`)!**:
   - Look at the exact call sequence for `&ADVANCED GRAPHING.hpappdir`:
     1. `__wfopen("C:\\DATA\\&ADVANCED GRAPHING.hpappdir\\&ADVANCED GRAPHING.hpappprgm", "rb+")` → returns `0` (`Unimplemented`!)
     2. `__wfopen("C:\\DATA\\&ADVANCED GRAPHING.hpappdir\\&ADVANCED GRAPHING.hpapp", "rb+")` → returns `0` (`Unimplemented`!)
     3. `__wfopen("...\\&ADVANCED GRAPHING.hpapp", "wb+")` → returns `0` (`Unimplemented`!)
     4. Because opening/rebuilding the `.hpapp` file failed (`NULL`), the firmware treated the `.hpappdir` directory as corrupt and attempted to purge and recreate it (`__wremove` + `_findclose` + `_wrmdir`)!
   - **Takeaway for P6**: Implementing `__wfopen` (`0x1026f`) **together with its `FILE*` stream family** (`_fclose` `0x100c7`, `_fread` `0x100c8`, `_fwrite` `0x100c9`, `__fseek` `0x100ca`, `__ftell` `0x100cc`, `_feof` `0x100cf` — which were only unreached because `__wfopen` returned `0`!) over an in-memory copy-on-write overlay in `Vfs` will let the firmware load all preinstalled apps and `calc.hpsettings` cleanly instead of trying to delete them, **and** will preserve `Vfs::fingerprint()` determinism for `Feed` validation by keeping mutations in a per-boot RAM overlay (optionally exportable to IndexedDB/`localStorage` on web).

2. **`_findclose` (`0x100da`) is an immediate handle-leak time-bomb**:
   - `svc.rs` caps `st.find_handles` at `FIND_HANDLE_CAP = 64`. A single boot already allocates **32** find handles (`idx = 1..32`) and calls `_findclose` 32 times! Without `_findclose` releasing slots, the **second** directory scan in an interactive session hits `FIND_HANDLE_CAP = 64` and silently fails every `_wfindfirst` with `-1`!

3. **`CreateFile` (`0x102a7`) is only ever called on `\\?\` kernel devices during boot, NOT regular files**:
   - All 3 `CreateFile` calls in `100M` steps were `CreateFile("\\\\?\\ARCH")`, `CreateFile("\\\\?\\BACK")`, and `CreateFile("\\\\?\\FACTORY")`! Because `svc.rs`'s `CREATE_FILE` currently looks them up in `WORKSPACE` as regular files, all 3 returned `0`, causing the 4 subsequent `DeviceIoControl` calls (`BACK` max-backlight query `0x109` and `FACTORY` FRP read `0x100/0x102/0x101`) to pass `handle = 0`! Adding a tiny deterministic `\\?\ARCH`, `\\?\BACK`, `\\?\BAT`, `\\?\FACTORY`, `\\?\USB` handle table in `svc.rs` resolves `CreateFile` + `DeviceIoControl` + `CloseHandle` completely without host I/O.

---

## 4. Item #8 — WebAssembly `10⁸`-Step Benchmark vs Native

### 4.1 Experimental Setup
Built `prime-wasm` (`wasm32-unknown-unknown`, `--release` with `lto = true`, `codegen-units = 1`, `opt-level = 3`, `224 KiB` `.wasm`) on the exact P2 timed-boot tree (`origin/feature/p2-time-delivery` @ `5bd8248`, `DEFAULT_STEPS_PER_TICK = 80`, strict mode `lenient = false`), seeded the full `prime_data` VFS into linear memory, and timed `prime_run` under V8 (`Node v22.22.3`, plain `WebAssembly.instantiate`, untimed load, timed execution):

| Configuration | Target | Steps | Stop | Final `pc` | Reached Services | MMIO R / W | Wall Time | Sustained MIPS | Slowdown vs Native |
|---|---|---:|---|---|---:|---|---:|---:|---:|
| Native (`x86_64`, `rustc 1.100.1 -O3`) | `no_vfs_10M` | `10,000,000` | `Budget` | `0x306116a4` | `41` | `50,047 / 3` | **`0.404 s`** | **`24.78 MIPS`** | `1.00×` |
| Wasm (`wasm32`, Node/V8 Liftoff+TurboFan) | `no_vfs_10M` | `10,000,000` | `Budget` | `0x306116a4` | `41` | `50,047 / 3` | **`0.579 s`** | **`17.27 MIPS`** (cold tier-up) | `1.43×` |
| Native (`x86_64`, `rustc 1.100.1 -O3`) | `with_vfs_10M` | `10,000,000` | `Budget` | `0x306116a4` | `44` | `52,314 / 3` | **`0.415 s`** | **`24.10 MIPS`** | `1.00×` |
| Wasm (`wasm32`, warm JIT) | `with_vfs_10M` | `10,000,000` | `Budget` | `0x306116a4` | `44` | `52,314 / 3` | **`0.475 s`** | **`21.04 MIPS`** | **`1.14×`** |
| Native (`x86_64`, `rustc 1.100.1 -O3`) | `with_vfs_100M` | `100,000,000` | `Budget` | `0x306895f4` | `48` | `585,504 / 9` | **`4.029 s` – `4.148 s`** | **`24.11 – 24.82 MIPS`** | `1.00×` |
| Wasm (`wasm32`, single `100M` call) | `with_vfs_100M` | `100,000,000` | `Budget` | `0x306895f4` | `48` | `585,504 / 9` | **`4.985 s`** | **`20.06 MIPS`** | **`1.22×`** |
| Wasm (`wasm32`, `500 × 200k` browser chunks) | `with_vfs_100M` | `100,000,000` | `Budget` | `0x306895f4` | `48` | `585,504 / 9` | **`4.796 s`** | **`20.85 MIPS`** | **`1.18×`** |

*(Bit-for-bit determinism verified: both Native and Wasm `with_vfs_100M` retired the exact same `100,000,000` instructions, hit the exact same `48` services, performed the exact same `585,504` MMIO reads and `9` MMIO writes, and stopped on the exact same instruction `pc = 0x306895f4`!)*

### 4.2 Verdict on Interpreter Architecture & Browser Frame Budget
1. **No JIT / threaded-dispatch rewrite is needed before P7**:
   - `10⁸` strict timed instructions execute in **`4.03 s` natively (`24.8 MIPS`)** and **`4.80 s` in WebAssembly (`20.9 MIPS`, only `1.18×` slower than native x86_64!)** — **3×–6× faster** than the `15–30 s` comfort ceiling in `research-agenda.md` and **187× faster** than the 15-minute warning threshold.
   - Even chunked into `200,000`-instruction browser slices (which reconstructs `svc::census()` 500 times across the boundary), each `200k` slice takes **`9.59 ms`**, comfortably fitting inside a `16.67 ms` 60 Hz frame alongside the **`~0.15 ms`** RGB565→RGBA framebuffer blit.
2. **One tiny optimization note for `prime_run` in `crates/prime-wasm/src/lib.rs`**:
   - Currently `prime_run` rebuilds `state().hle = prime_core::svc::census()` (`742`-entry vector allocation) unconditionally after every slice (`crates/prime-wasm/src/lib.rs:296`), even if the UI hasn't queried `prime_hle_*`. Making `state().hle` lazy (rebuilt only inside `prime_hle_rows()` when dirty) shaves gratuitous per-frame allocation overhead during 60 fps interactive play.

---

## 5. Consolidated P3–P7 Roadmap & Action Checklist (All 8 Agenda Items Closed)

| Agenda Item | Key Finding | Concrete Action for Implementation Phases |
|---|---|---|
| **#1 (`OSCreateThread` stacks)** | All 4 static thread sites pass `stack_size = 0, defer = 0` via `12`-byte wrapper + trampoline `0x306a2cfc`. Thread spinlock/teardown uses ARMv5 **`SWP` (`0xe1002091`)**, which currently faults in `cpu.rs`. | **Pre-P5**: Add `SWP`/`SWPB` to `Cpu::arm_execute`; allocate emulator-owned per-thread stacks (e.g. `32 KiB`, 8-byte aligned) in P5 scheduler; defer preemption of parent until tick boundary so `[wrapper+0] = handle` is stored first. |
| **#2 (Post-wait graph)** | Main thread at `0x30679a00` is **already** in the live idle UI loop! Event `0x341c20f0` (`[queue + 0x124]`) is signaled **only** by Worker Thread #1 (`0x30607094`) polling `SDKLIB_GetEvent` (`0x1003f`). | **P3** can ship and display the boot/home screen **before** P5 (`GetActiveLCD` is called `×3` at step `81,664`). **P4 (Input) + P5 (Threads)** must land together so Worker #1 runs `GetEvent` → `OSSetEvent`. |
| **#3 (`HPPrime_OS.img`)** | Unencrypted 86-part G2 (i.MX6ULL Cortex-A7 bare-metal) update archive; dies in 47 steps due to `CPSR.T = 1` on ARM vector `0xe59ff018` (`blx` into Thumb code in ARM state) + `+0x18` header offset. | Keep `armfir-2025-15270.elf` as the sole Besta HLE target; update `firmware/README.md` & `.img` loader (`foff 0x18`, len `0x7d035f`, `entry = 0x80002000` ARM) if `.img` loader accuracy is desired. |
| **#4 (Bus fault policy)** | `0` unmapped addresses touched across `10⁸` steps once Timer4 (`0x51000000..0x51000044`) is mapped. | Add opt-in strict `Bus` guard faulting `< 0x1000` (NULL) and `ram_end .. 0x40000000` (RAM overrun), and assert `report.unmapped.is_empty()` in CI. |
| **#5 (RAM window)** | Firmware never touches raw addresses above `.bss` (`0x30d640f8`); `52 MiB` sits unused below `svc` arena (`0x341c0000`). | Keep `0x30600000 + 64 MiB`; raise `svc.rs` `ARENA_BYTES` from `4 MiB` to `16–32 MiB` (and/or add free-list reuse) before long interactive sessions. |
| **#6 (`HPPrime.exe` `Derived`)** | `analysis/vc-installer/` currently holds root PE inventory only; `HPPrime.exe` is native x86/x64 (no `svc` numbers), while `armfir.elf` + `SDKLIB.DLL` already prove `0x10xxx` ABIs offline. | Use `armfir.elf` caller disassembly + `SDKLIB.DLL` exports for offline `Derived` proofs today (demonstrated on `GetMasterIDInfo`); unpack `HPPrime.exe`/`libHPPrimeCalculator.so` on owner host for widget/keycode tables when needed. |
| **#7 (14 `Unimplemented` services)** | `GetActiveLCD` (P3), `_findclose` (handle leak!), `__wfopen`+streams+`_wremove`+`_wrmdir`+INI (VFS CoW overlay), `\\?\` `CreateFile`/`DeviceIoControl`/`CloseHandle`, and power/sysvar stubs. | Implement `GetActiveLCD` in **P3**; implement `_findclose`, `FILE*` streams over an in-RAM VFS CoW overlay, INI, and `\\?\` virtual devices in **P6**. |
| **#8 (`10⁸`-step speed)** | Native: **`4.03 s` (`24.8 MIPS`)**; Wasm (Node/V8): **`4.80 s` (`20.9 MIPS`)** (`9.6 ms` per `200k` slice), bit-identical to native. | Keep the pure-Rust interpreter as-is; optionally make `prime_wasm`'s `svc::census()` rebuild lazy on `prime_hle_rows()`. |
