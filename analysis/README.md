# Shipped-artifact analysis

Evidence gathered with REA against the two official implementations of this
calculator. Everything here is derived from a binary, so it carries dates and
hashes, not opinions.

| path | subject |
| --- | --- |
| `vc-installer/` | `HP_Prime_Virtual_Calculator_x64_2026_09_09.exe`, sha256 `8653a27d…` — REA `inspect_artifact` summary, its evidence bundle, and the recorder's stderr |
| `apk/` | `com.hp.primecalculator.free.2.1.apk`, sha256 `79bf3955…` — extracted `classes.dex` and the two `libHPPrimeCalculator.so` (arm64 + arm32) |

The extracted APK members are ignored by git (56 MB of shared objects). They are
derived from the APK, which is itself ignored and listed in
`firmware/SHA256SUMS`, so the chain stays checkable.

To regenerate: extract the APK with any zip tool, then re-run the REA operations
recorded in `vc-installer/vc-installer.evidence.json`.
