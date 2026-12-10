# Reference implementations

Two projects are cloned here because they are the evidence for the firmware ABI
this emulator reimplements. They are **not** part of the build, they are ignored by
git, and they are pinned by commit so anyone can restore them:

```sh
git clone https://github.com/Natsuki-Min/PrimeShim refs/primeshim
git -C refs/primeshim checkout c4e8f33

git clone https://github.com/telecomadm1145/PrimeU2 refs/primeu2
git -C refs/primeu2 checkout d20acad
```

| checkout | pinned | what it is, and why it is here |
| --- | --- | --- |
| `refs/primeshim` | `c4e8f33` | compatibility shim that runs the real firmware natively under QEMU user mode. `tools/interruptmap.txt` is the service-number map used throughout `prime-core`, and `src/{filesystem,system_shim,timer,peripheral,device}.c` plus `src/platform/lcd_*.c` are the reference behaviour for the HLE layer. |
| `refs/primeu2` | `d20acad` | a second HP Prime emulator with far-reaching HLE coverage (drivers, KRNLLIB, GDI fonts). Used as an oracle: replay the same service sequence and compare returns. Its semantics are unverified. |

Both are read-only inputs. Never edit them to make this emulator pass — record the
difference instead.
