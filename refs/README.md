# Reference implementations

Two projects are here because they are the evidence for the firmware ABI this
emulator reimplements. They are **not** part of the build. They are git submodules,
pinned by commit:

```sh
git submodule update --init
```

| checkout | pinned | what it is, and why it is here |
| --- | --- | --- |
| `refs/primeshim` | `c4e8f33` | compatibility shim that runs the real firmware natively under QEMU user mode. `tools/interruptmap.txt` is the service-number map used throughout `prime-core`, and `src/{filesystem,system_shim,timer,peripheral,device}.c` plus `src/platform/lcd_*.c` are the reference behaviour for the HLE layer. |
| `refs/primeu2` | `d20acad` | a second HP Prime emulator with far-reaching HLE coverage (drivers, KRNLLIB, GDI fonts). Used as an oracle: replay the same service sequence and compare returns. Its semantics are unverified. |

Both are read-only inputs. Never edit them to make this emulator pass — record the
difference instead.
