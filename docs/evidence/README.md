# Run evidence

Raw output kept because a report claims a number and this is where the number
comes from. Both files were produced by the CLI on `firmware/armfir-2025-15270.elf`.

| file | what it holds |
| --- | --- |
| `analysis-trace.txt` | `addr word` pairs of the executed path at the `blx r2` wall — the trace the wall panel's "why did pc leave the image" argument was built on |
| `new_thumb32.txt` | the `thumb32_execute` draft that became the Thumb-2 decoder in `crates/prime-core/src/cpu.rs`. Kept as the record of the encoding decisions, not as code. |

Neither file is imported by anything. Add a date and the command that produced any
new dump here rather than in a crate root.
