//! Versioned, deterministic replay feed.
//!
//! A run is only reproducible if *every* input is recorded: the image, the
//! workspace image on Disk `A:`/`C:`, the timer ratio, the key events with their
//! tick stamps, the step budget, and the machine identity the reference reads
//! from its host — RTC epoch, master-ID serial, per-drive free space and the
//! current path (spec §8.8). This module owns that record: one text form that a
//! human can diff, one parser that refuses anything it does not fully
//! understand, and the pinned constants a default boot starts from.
//!
//! # Determinism rules this file keeps
//!
//! * **No host time.** There is no wall-clock import here (the grep guard in
//!   `tests/feed.rs::the_feed_never_reads_the_host_clock` refuses one by name):
//!   the clock the guest sees is `rtc_epoch_secs` plus *executed instructions*,
//!   so the same feed gives the same answers on every host, in the CLI and in
//!   wasm.
//! * **No host I/O.** Nothing in this module reads a file; the workspace
//!   fingerprint is a pinned constant ([`WORKSPACE_FNV`]) and the caller that
//!   does have the bytes (the CLI) hands them in.
//! * **No digest.** [`image_fingerprint`] is FNV-1a 64 — an *identity* of the
//!   bytes, cheap and stable, not a cryptographic commitment. The same function
//!   hashes the workspace (see [`Fnv64::workspace_entry`]), which is what makes
//!   `Vfs::fingerprint()` and [`Feed::workspace_fnv`] comparable: one
//!   implementation, one byte layout, in [`Fnv64`] and nowhere else.
//!
//! # Text form (version 1)
//!
//! Line-oriented `key value` text, version first, one line per field, and one
//! line per key event. Numbers are decimal; `free_space` carries the two drives
//! (`A:`, `C:`) in that order; the decoder rejects an unknown key, a field it
//! cannot parse, a missing field, a field that appears twice, a version it does
//! not know, and the one unperformable value (`ticks_per_step 0`) — a
//! truncated, duplicated, foreign or impossible feed must fail by name rather
//! than replay against the wrong disk, image or ratio (review focus 5).
//!
//! ```text
//! feed_version 1
//! image_fnv <u64>
//! workspace_fnv <u64>
//! ticks_per_step <u32>              (instructions per tick: the timer ratio)
//! steps <u64>
//! rtc_epoch_secs <u32>
//! serial <u32>
//! free_space <a> <c>
//! current_path A:\
//! key <ticks> <code> <down>          (one line per event; `down` is 0 or 1)
//! ```
//!
//! Blank lines are ignored (a feed survives a Windows editor), and the field
//! lines after the version may come in any order — the encoder writes one fixed
//! order so two runs of the same machine produce byte-identical text.

/// Format version. Bump when a field is added, removed or re-typed: a recorded
/// feed is only meaningful against the encoder that wrote it (spec §8.8).
pub const FEED_VERSION: u32 = 1;

/// FNV-1a 64 offset basis (the published FNV constants).
const FNV_OFFSET_BASIS: u64 = 0xcbf2_9ce4_8422_2325;
/// FNV-1a 64 prime.
const FNV_PRIME: u64 = 0x0000_0100_0000_01b3;

/// Record kind byte for a directory, folded into a workspace fingerprint.
const KIND_DIR: u8 = 1;
/// Record kind byte for a file, folded into a workspace fingerprint.
const KIND_FILE: u8 = 2;

/// Firmware build date, noon UTC: `2025-01-31T12:00:00Z` in epoch seconds.
///
/// `svc`'s `GetSysTime` today answers 2025-01-31 12:00:00 plus one millisecond
/// per 1000 executed instructions plus `OSSleep` time; this constant is that
/// starting instant, so a feed pins the same clock the service layer already
/// uses instead of introducing a second one.
pub const RTC_EPOCH_SECS: u32 = 1_738_324_800;

/// The master-ID serial `SDKLIB_GetMasterIDInfo` (0x100c1) reports.
///
/// The service arm writes this value into the identity block as its decimal
/// string — the shape the references define, where the block carries the
/// serial as a 16-character *string* (`refs/primeshim/src/system_shim.c:777`
/// and `refs/primeu2/PrimU/svc_devices.cpp:85`) and both references hardcode
/// a fabricated one, so no reference integer exists to copy. 0 keeps a
/// feed-driven boot byte-identical to a default boot, and a non-zero serial
/// is a feed edit rather than a code change.
pub const SERIAL: u32 = 0;

/// Measured byte size of each drive's committed contents in `workspace/`, in
/// drive order (`A:`, `C:`).
///
/// Measured 2026-12-06 over the copied tree: `A:` is 8,926,720 bytes in 2 files
/// (`A:\dummy.DAT` 8,896,512 + `A:\WINDOW\SYSTEM\SDKLIB.DLL` 30,208) and `C:` is
/// 33,578 bytes in 43 files. These are the plan's "real byte sizes": the value
/// the guest sees is a deterministic property of the committed workspace, never
/// `statvfs` of the host (`refs/primeshim/src/system_shim.c:862` reports the
/// host's free bytes; PrimeU2 reports `0xffff_ffff`,
/// `refs/primeu2/PrimU/svc_system.cpp:1987`). Neither is reproducible, so both
/// are replaced by this measurement.
pub const FREE_SPACE: [u32; 2] = [8_926_720, 33_578];

/// The path `GetCurrentPathA` (0x10119) answers, i.e. the guest's working
/// directory at boot. `svc` already answers exactly this string.
pub const CURRENT_PATH: &str = "A:\\";

/// FNV-1a 64 over the committed `workspace/` tree, computed with the layout
/// [`Fnv64::workspace_entry`] documents (measured 2026-12-06: 45 files, 25
/// directories; `0x5867_7f50_b625_348e`).
///
/// `tests/vfs.rs::the_pinned_workspace_hash_is_the_one_the_tree_hashes_to`
/// holds this constant and `Vfs::fingerprint()` together, so a changed tree (or
/// a changed layout) fails there rather than silently refusing every recorded
/// feed.
pub const WORKSPACE_FNV: u64 = 6_370_200_182_568_858_766;

/// Paths a feed may pin as the guest's current directory.
///
/// The field is `&'static str` because the service layer hands the guest a
/// pointer to a string it owns for the whole boot; decoding therefore interns
/// against this table instead of leaking a `String` per parse. A feed that names
/// another directory is a feed this build does not understand, and says so.
const PATHS: [&str; 2] = ["A:\\", "C:\\"];

/// One recorded key event: what the page's matrix saw, and when.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct KeyEvent {
    /// Instruction (tick) stamp at which the event is delivered.
    pub ticks: u64,
    /// UI key code (`refs/primeshim/include/ui.h`).
    pub code: u8,
    /// True for press, false for release.
    pub down: bool,
}

/// Why a feed was refused. Every variant names *which* property failed, because
/// the failure mode this replaces is "replayed against the wrong disk contents
/// and looked plausible".
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FeedError {
    /// No `feed_version` line, or a version this build does not write.
    /// `found` is 0 when the line was absent or unparsable.
    MissingVersion { found: u32 },
    /// A line this version does not define, a value that does not parse, or —
    /// with `line: 0` — a required field that was absent from the text.
    BadField { line: usize },
    /// A non-version field this version allows exactly once appeared again on
    /// `line` (a second `feed_version` is [`FeedError::BadField`]: it is not a
    /// field line at all, it is two records concatenated).
    ///
    /// Last-wins would replay a value the encoder never wrote — two ratios in
    /// one record is a hand edit half-applied, not a longer record (P2 Task 5).
    DuplicateField { line: usize },
    /// `ticks_per_step 0` on `line`: a tick needs at least one instruction.
    ///
    /// The timer block refuses a zero ratio (`timer::TimerBlock`'s
    /// `set_steps_per_tick` asserts `n >= 1`), so a record that takes the
    /// reciprocal to nothing describes a run this build cannot perform. Refused
    /// here, at the parse boundary, so every caller — the CLI, wasm, a test —
    /// gets a named error instead of a panic (or, in wasm, an abort) when it
    /// applies the record.
    ZeroRatio { line: usize },
    /// The feed was recorded against a different workspace image.
    WorkspaceMismatch { feed: u64, loaded: u64 },
}

impl std::fmt::Display for FeedError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            FeedError::MissingVersion { found } => write!(
                f,
                "no usable feed_version line (found {found}); this build writes feed_version {FEED_VERSION}"
            ),
            FeedError::BadField { line: 0 } => {
                write!(f, "a required field is missing from the feed")
            }
            FeedError::BadField { line } => {
                write!(f, "feed line {line} is not a field feed_version {FEED_VERSION} defines")
            }
            FeedError::DuplicateField { line } => write!(
                f,
                "feed line {line} repeats a field feed_version {FEED_VERSION} allows exactly once"
            ),
            FeedError::ZeroRatio { line } => write!(
                f,
                "feed line {line} records ticks_per_step 0: a tick needs at least one instruction"
            ),
            FeedError::WorkspaceMismatch { feed, loaded } => write!(
                f,
                "feed was recorded against workspace 0x{feed:016x}, but the loaded tree is 0x{loaded:016x}"
            ),
        }
    }
}

/// The one FNV-1a 64 implementation in this crate.
///
/// Both identities in the feed come from here: [`image_fingerprint`] hashes the
/// firmware image, and `vfs::Vfs::fingerprint()` hashes the workspace through
/// [`Fnv64::workspace_entry`]. Two implementations would drift, and a feed
/// recorded by one would be refused by the other.
#[derive(Debug, Clone, Copy)]
pub struct Fnv64 {
    state: u64,
}

impl Default for Fnv64 {
    fn default() -> Self {
        Fnv64::new()
    }
}

impl Fnv64 {
    /// Start a new hash at the FNV-1a 64 offset basis.
    pub const fn new() -> Fnv64 {
        Fnv64 { state: FNV_OFFSET_BASIS }
    }

    /// Fold `bytes` into the hash.
    pub fn write(&mut self, bytes: &[u8]) {
        for &byte in bytes {
            self.state ^= byte as u64;
            self.state = self.state.wrapping_mul(FNV_PRIME);
        }
    }

    /// The hash of everything written so far.
    pub const fn finish(&self) -> u64 {
        self.state
    }

    /// Fold one workspace entry into the hash, in the one layout both sides use.
    ///
    /// A workspace is identified by its *names and contents*, not by an inode
    /// walk, so the records are folded in ascending path order (byte-wise, so the
    /// order does not depend on a locale) and each record is:
    ///
    /// ```text
    ///   path bytes   normalised DOS form: `\` separators, ASCII upper case, no
    ///                leading or trailing separator, "" for the tree root
    ///   0x00         terminator, so "A" and "A\\x00..." cannot collide
    ///   kind         0x01 directory, 0x02 file
    ///   size         files only: the length as 8 little-endian bytes
    ///   contents     files only: the raw bytes
    /// ```
    ///
    /// Empty directories take part: creating or losing one changes the tree the
    /// guest enumerates, so it must change the fingerprint.
    pub fn workspace_entry(&mut self, path: &str, is_dir: bool, bytes: &[u8]) {
        self.write(path.as_bytes());
        self.write(&[0]);
        self.write(&[if is_dir { KIND_DIR } else { KIND_FILE }]);
        if !is_dir {
            self.write(&(bytes.len() as u64).to_le_bytes());
            self.write(bytes);
        }
    }
}

/// FNV-1a 64 of `bytes` — the image's identity, not a digest.
pub fn image_fingerprint(bytes: &[u8]) -> u64 {
    let mut hash = Fnv64::new();
    hash.write(bytes);
    hash.finish()
}

/// One recorded run: everything that is *input*, nothing that is output.
///
/// Equality is field-wise, including the pinned `current_path`, so a feed that
/// decodes to the same record is the same run (the round-trip test asserts
/// exactly that).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Feed {
    /// [`image_fingerprint`] of the image that was booted; 0 = "any image".
    pub image_fnv: u64,
    /// Fingerprint of the Disk `A:`/`C:` tree that was loaded; see
    /// [`WORKSPACE_FNV`].
    pub workspace_fnv: u64,
    /// Instructions per tick, i.e. the timer ratio (spec §8.8): the value the
    /// run's timer block is set to before the first instruction. 0 is not a
    /// ratio (`timer::TimerBlock::set_steps_per_tick` asserts `n >= 1`), so
    /// [`Feed::decode`] refuses a record that carries it
    /// ([`FeedError::ZeroRatio`]) rather than letting it panic at apply time.
    pub ticks_per_step: u32,
    /// Instruction budget the run was measured with.
    pub steps: u64,
    /// Key events in delivery order, each with its tick stamp.
    pub keys: Vec<KeyEvent>,
    /// RTC epoch the guest's clock starts at (epoch seconds, UTC).
    pub rtc_epoch_secs: u32,
    /// Master-ID serial the guest reads back.
    pub serial: u32,
    /// Free space per drive, `[A:, C:]`.
    pub free_space: [u32; 2],
    /// The guest's working directory; one of [`PATHS`].
    pub current_path: &'static str,
}

impl Feed {
    /// The record a plain, unflagged boot uses.
    ///
    /// Pinned constants only — nothing here touches the disk or the clock, so a
    /// default run is reproducible from the binary alone. Every value is either
    /// the firmware build itself, a measurement of the committed workspace, or a
    /// service answer this build already gives; a caller that has the bytes (the
    /// CLI) overwrites `image_fnv` and `steps` with what it actually used.
    pub fn default_for_boot() -> Feed {
        Feed {
            // The caller knows its image; 0 means "not pinned to one image".
            image_fnv: 0,
            workspace_fnv: WORKSPACE_FNV,
            // The timer block's pinned ratio, one definition for both: 80
            // executed instructions per tick makes the MMIO counter and
            // `GetSysTime` the same clock (10⁶ steps per virtual second). The
            // field keeps its version-1 name and meaning — instructions per
            // tick — so a feed recorded with 1 still replays at 1, honestly.
            ticks_per_step: crate::timer::DEFAULT_STEPS_PER_TICK,
            // `prime-run`'s default budget, so an unedited feed describes the
            // run the harness performs.
            steps: 2_000_000,
            keys: Vec::new(),
            rtc_epoch_secs: RTC_EPOCH_SECS,
            serial: SERIAL,
            free_space: FREE_SPACE,
            current_path: CURRENT_PATH,
        }
    }

    /// Render the record as version-1 text (see the module docs for the layout).
    ///
    /// The order is fixed, so two feeds that describe the same run encode to
    /// byte-identical text and a diff of two recordings shows only what changed.
    pub fn encode(&self) -> String {
        let mut out = String::new();
        out.push_str(&format!("feed_version {FEED_VERSION}\n"));
        out.push_str(&format!("image_fnv {}\n", self.image_fnv));
        out.push_str(&format!("workspace_fnv {}\n", self.workspace_fnv));
        out.push_str(&format!("ticks_per_step {}\n", self.ticks_per_step));
        out.push_str(&format!("steps {}\n", self.steps));
        out.push_str(&format!("rtc_epoch_secs {}\n", self.rtc_epoch_secs));
        out.push_str(&format!("serial {}\n", self.serial));
        out.push_str(&format!("free_space {} {}\n", self.free_space[0], self.free_space[1]));
        out.push_str(&format!("current_path {}\n", self.current_path));
        for key in &self.keys {
            out.push_str(&format!(
                "key {} {} {}\n",
                key.ticks,
                key.code,
                if key.down { 1 } else { 0 }
            ));
        }
        out
    }

    /// Parse version-1 text.
    ///
    /// Strict on purpose: unknown keys, unparsable values, a missing field and
    /// an unknown version are all errors, because the alternative is replaying a
    /// half-understood recording and believing the result.
    pub fn decode(text: &str) -> Result<Feed, FeedError> {
        // Bit per required field, in the order of `REQUIRED` below.
        const REQUIRED: usize = 8;
        const ALL: u16 = (1 << REQUIRED) - 1;

        let mut feed = Feed {
            image_fnv: 0,
            workspace_fnv: 0,
            ticks_per_step: 0,
            steps: 0,
            keys: Vec::new(),
            rtc_epoch_secs: 0,
            serial: 0,
            free_space: [0; 2],
            current_path: PATHS[0],
        };
        let mut seen: u16 = 0;
        let mut first_content = true;

        for (index, raw) in text.lines().enumerate() {
            // 1-based, and it counts every line of the text, so an editor's
            // line number and ours agree.
            let line = index + 1;
            let line_text = raw.trim_end_matches('\r');
            if line_text.trim().is_empty() {
                continue;
            }
            let (key, rest) = match line_text.split_once(char::is_whitespace) {
                Some((key, rest)) => (key, rest.trim_start()),
                None => return Err(FeedError::BadField { line }),
            };

            if key == "feed_version" {
                if !first_content {
                    return Err(FeedError::BadField { line });
                }
                let found = rest.trim().parse::<u32>().unwrap_or(0);
                if found != FEED_VERSION {
                    return Err(FeedError::MissingVersion { found });
                }
            } else if first_content {
                // The version line is first by construction; anything else in
                // that position means the text is not a feed we wrote.
                return Err(FeedError::MissingVersion { found: 0 });
            } else {
                match key {
                    "image_fnv" => {
                        seen_once(&mut seen, 1 << 0, line)?;
                        feed.image_fnv = number::<u64>(rest, line)?;
                    }
                    "workspace_fnv" => {
                        seen_once(&mut seen, 1 << 1, line)?;
                        feed.workspace_fnv = number::<u64>(rest, line)?;
                    }
                    "ticks_per_step" => {
                        seen_once(&mut seen, 1 << 2, line)?;
                        let ratio = number::<u32>(rest, line)?;
                        // A zero ratio is the one value of a well-formed field
                        // this build cannot perform: the timer's
                        // `set_steps_per_tick` asserts `n >= 1`. Refuse it here
                        // so the failure is a named `feed refused:` (exit 2)
                        // rather than a panic at apply time.
                        if ratio == 0 {
                            return Err(FeedError::ZeroRatio { line });
                        }
                        feed.ticks_per_step = ratio;
                    }
                    "steps" => {
                        seen_once(&mut seen, 1 << 3, line)?;
                        feed.steps = number::<u64>(rest, line)?;
                    }
                    "rtc_epoch_secs" => {
                        seen_once(&mut seen, 1 << 4, line)?;
                        feed.rtc_epoch_secs = number::<u32>(rest, line)?;
                    }
                    "serial" => {
                        seen_once(&mut seen, 1 << 5, line)?;
                        feed.serial = number::<u32>(rest, line)?;
                    }
                    "free_space" => {
                        seen_once(&mut seen, 1 << 6, line)?;
                        let mut values = rest.split_whitespace();
                        let a = values.next().ok_or(FeedError::BadField { line })?;
                        let c = values.next().ok_or(FeedError::BadField { line })?;
                        if values.next().is_some() {
                            return Err(FeedError::BadField { line });
                        }
                        feed.free_space = [
                            a.parse::<u32>().map_err(|_| FeedError::BadField { line })?,
                            c.parse::<u32>().map_err(|_| FeedError::BadField { line })?,
                        ];
                    }
                    "current_path" => {
                        seen_once(&mut seen, 1 << 7, line)?;
                        feed.current_path = match PATHS.iter().find(|p| **p == rest) {
                            Some(path) => path,
                            // A path we do not own cannot be handed to the guest
                            // as a `&'static str`; refusing is cheaper than
                            // leaking a fresh string per parse.
                            None => return Err(FeedError::BadField { line }),
                        };
                    }
                    "key" => {
                        let mut values = rest.split_whitespace();
                        let ticks = values.next().ok_or(FeedError::BadField { line })?;
                        let code = values.next().ok_or(FeedError::BadField { line })?;
                        let down = values.next().ok_or(FeedError::BadField { line })?;
                        if values.next().is_some() {
                            return Err(FeedError::BadField { line });
                        }
                        feed.keys.push(KeyEvent {
                            ticks: ticks.parse::<u64>().map_err(|_| FeedError::BadField { line })?,
                            code: code.parse::<u8>().map_err(|_| FeedError::BadField { line })?,
                            down: match down {
                                "0" => false,
                                "1" => true,
                                _ => return Err(FeedError::BadField { line }),
                            },
                        });
                    }
                    _ => return Err(FeedError::BadField { line }),
                }
            }
            first_content = false;
        }

        if first_content {
            // Nothing but blank lines: no version line at all.
            return Err(FeedError::MissingVersion { found: 0 });
        }
        if seen != ALL {
            // `line: 0` is the "a required field is absent" case: the encoder
            // always writes all of them, so a gap means the text was truncated
            // or hand-edited.
            return Err(FeedError::BadField { line: 0 });
        }
        Ok(feed)
    }

    /// [`Feed::decode`], plus the check that the feed describes the tree that is
    /// actually loaded (review focus 5).
    pub fn decode_checked(text: &str, workspace_fnv: u64) -> Result<Feed, FeedError> {
        let feed = Feed::decode(text)?;
        if feed.workspace_fnv != workspace_fnv {
            return Err(FeedError::WorkspaceMismatch {
                feed: feed.workspace_fnv,
                loaded: workspace_fnv,
            });
        }
        Ok(feed)
    }

    /// Push the identity fields into the service layer's state.
    ///
    /// Task 8's body: the clock's start instant, the master-ID serial, the
    /// working directory and the timer ratio go in through
    /// `svc::set_settings`, so a feed-driven boot answers with exactly what
    /// the record pins — and an unflagged boot answers the same, because
    /// `svc::Settings::default()` is this record's constants. The drive-state
    /// half of the identity (free space, `_wmkdir`) is served live from the
    /// attached workspace (`svc::attach_workspace`): the feed records the
    /// measurement, the tree serves it, and for the committed tree the two are
    /// the same bytes.
    pub fn apply_to_svc(&self) {
        crate::svc::set_settings(crate::svc::Settings {
            rtc_epoch_secs: self.rtc_epoch_secs,
            serial: self.serial,
            current_path: self.current_path,
            ticks_per_step: self.ticks_per_step,
        });
    }
}

/// Parse one decimal field, naming the line when it is not a number.
fn number<T: std::str::FromStr>(text: &str, line: usize) -> Result<T, FeedError> {
    text.trim().parse::<T>().map_err(|_| FeedError::BadField { line })
}

/// Mark required field `bit` as seen, or refuse the line as a duplicate.
///
/// One line per field is the format's rule, not an encoder habit: a decoder
/// that takes the last line replays half of a hand-edited record — two
/// `ticks_per_step` values, one of them silently adopted — which is the exact
/// failure mode this parser exists to prevent. `key` lines are a list, not a
/// field, so pressing a key twice is still a valid record.
fn seen_once(seen: &mut u16, bit: u16, line: usize) -> Result<(), FeedError> {
    if *seen & bit != 0 {
        return Err(FeedError::DuplicateField { line });
    }
    *seen |= bit;
    Ok(())
}
